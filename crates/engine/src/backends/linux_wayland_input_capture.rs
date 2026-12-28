//! Input recording on native Wayland through the xdg-desktop-portal
//! InputCapture interface + libei event transport (ENG-10
//! Wayland-native slice 3).
//!
//! A Wayland compositor gives clients no XInput2/LL-hook equivalent;
//! the sanctioned capture path is the InputCapture portal: create a
//! session, `Start` it (consent dialog; version 2 of the interface),
//! `ConnectToEIS` for the libei event stream, read the screen zones
//! with `GetZones`, install pointer barriers on the zone edges with
//! `SetPointerBarriers`, and `Enable` the session. Events then
//! arrive over the EIS connection (read here with the pure-Rust
//! `reis` libei implementation) and are mapped onto the same
//! [`LinuxRecordedEvent`] stream the X11 recorder feeds the UI.
//!
//! The portal model is *not* the X11/Windows recording model, and
//! this module is explicit about the differences instead of faking
//! parity:
//!
//! * Capture is barrier-triggered. There is no way to activate it
//!   immediately: after `Enable`, nothing is captured until the
//!   pointer is pushed across a barrier (here: any screen edge).
//!   The compositor then emits `Activated` and diverts physical
//!   input to us — the desktop and target applications stop
//!   receiving it while capture is active. Recorded pointer
//!   positions are therefore synthetic: seeded from the `Activated`
//!   cursor position and accumulated from relative libei motion,
//!   clamped to the union of the zones. A macro recorded this way
//!   captures the *gesture*, not a live interaction with the target
//!   app; that is an inherent limit of the portal, documented in
//!   the session diagnostic and README.
//! * Consent is asynchronous and can be denied. Unlike hotkeys
//!   (queued optimistically), recording start waits for the
//!   portal's verdict: [`PortalInputCapture::start`] returns `Err`
//!   on denial/failure so the UI rolls the recording session back
//!   instead of showing a record strip over a dead capture.
//!   `persist_mode = 2` + a restore token (0600, like the
//!   RemoteDesktop one) makes consent a one-time dialog where the
//!   portal supports it (interface version 2; version 1 sessions
//!   are immediately started and cannot persist).
//! * Revocation is respected. If the compositor closes the session
//!   or emits `Disabled`, that is logged, reflected in
//!   [`PortalInputCapture::status`], and nothing re-enables or
//!   re-pops a consent dialog behind the user's back; recording
//!   must be restarted explicitly.
//!
//! `watch_any_input` deliberately does *not* use this path: a
//! barrier-triggered capture that diverts desktop input is the
//! wrong semantics for "wait until the user touches something", so
//! the watch stays X11-only and reports unsupported on
//! Wayland-native, as before.

use std::collections::HashMap;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use zbus::blocking::{Connection, MessageIterator};
use zbus::zvariant::{OwnedFd, OwnedObjectPath, OwnedValue, Value};
use zbus::MatchRule;

use super::linux::{CapturePairing, LinuxRecordedEvent};
use super::linux_wayland::{
    handle_token, load_restore_token, portal_request, save_restore_token, PortalResult,
    PORTAL_DEST, PORTAL_PATH,
};
use super::linux_wayland_hotkeys::{APP_ID, REGISTRY_IFACE};
use crate::primitives::MouseEventCodes;

const INPUT_CAPTURE_IFACE: &str = "org.freedesktop.portal.InputCapture";
const SESSION_IFACE: &str = "org.freedesktop.portal.Session";
const PROPERTIES_IFACE: &str = "org.freedesktop.DBus.Properties";

/// `SupportedCapabilities` / `capabilities` bits.
const CAP_KEYBOARD: u32 = 1;
const CAP_POINTER: u32 = 2;
/// `persist_mode`: 2 = permissions persist until revoked.
const PERSIST_PERSISTENT: u32 = 2;

/// Consent (`Start`) timeout: generous, like the other portal
/// consent flows; a hung portal must still not wedge recording
/// start forever.
const CONSENT_TIMEOUT: Duration = Duration::from_secs(300);
/// Non-consent portal request timeout.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// How long establishment waits for the EIS handshake to complete
/// after `Enable`. The compositor's EIS implementation answers the
/// handshake promptly on connect; silence means a broken transport,
/// and reporting recording as started would be a lie.
const EIS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

/// Lifecycle state of a portal input-capture session, as reported
/// by [`PortalInputCapture::status`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PortalCaptureState {
    /// No session (never started, or stopped).
    #[default]
    Idle,
    /// Session creation / consent in flight.
    Establishing,
    /// `Enable`d: barriers armed, waiting for the pointer to
    /// cross a screen edge. No input is captured yet.
    Enabled,
    /// `Activated`: the compositor is diverting physical input to
    /// us and events are flowing.
    Active,
    /// The compositor emitted `Disabled`: capture will not resume
    /// unless recording is restarted (we do not re-enable behind
    /// the user's back).
    Disabled,
    /// The compositor closed the session (revoked).
    Revoked,
    /// Establishment or the EIS transport failed; see
    /// `last_error`.
    Failed,
}

/// Snapshot of the capture session for honest status reporting.
#[derive(Clone, Debug, Default)]
pub struct PortalCaptureStatus {
    pub state: PortalCaptureState,
    /// Capability bits the portal granted (`CAP_KEYBOARD` /
    /// `CAP_POINTER`); 0 until a session is started.
    pub capabilities: u32,
    pub last_error: Option<String>,
}

type Handler = Arc<dyn Fn(LinuxRecordedEvent, i64) + Send + Sync>;

enum Msg {
    Stop,
    Activated {
        session: String,
        activation_id: Option<u32>,
        cursor_position: Option<(f64, f64)>,
    },
    Deactivated {
        session: String,
    },
    Disabled {
        session: String,
    },
    ZonesChanged {
        session: String,
    },
    SessionClosed {
        path: String,
    },
    /// The EIS reader thread ended (EOF or transport error).
    EisEnded(Option<String>),
}

/// Handle to a portal input-capture session running on its manager
/// thread. Dropping it stops the session (best-effort `Release` +
/// `Disable` + `Session.Close`).
pub struct PortalInputCapture {
    tx: mpsc::Sender<Msg>,
    stop_flag: Arc<AtomicBool>,
    /// Clone of the EIS stream, filled in once `ConnectToEIS`
    /// returns, so `stop` can wake a reader/handshake blocked on
    /// it even while the manager thread is still establishing.
    eis_shutdown: Arc<Mutex<Option<UnixStream>>>,
    status: Arc<Mutex<PortalCaptureStatus>>,
    done_rx: mpsc::Receiver<()>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl PortalInputCapture {
    /// Establish a capture session and arm the barriers, blocking
    /// until the portal's consent verdict is known. `Err` carries
    /// the denial/failure reason; nothing is captured in that case
    /// and no session is left behind.
    /// `accepting` is the recording session gate (recording &&
    /// !paused), also checked by the caller's handler wrapper:
    /// the mapper needs it so a press dropped while paused does
    /// not pair with its release after resume.
    pub fn start(
        handler: Handler,
        accepting: Option<Arc<AtomicBool>>,
        token_path: Option<PathBuf>,
    ) -> PortalResult<Self> {
        Self::start_inner(handler, accepting, None, token_path, CONSENT_TIMEOUT)
    }

    fn start_inner(
        handler: Handler,
        accepting: Option<Arc<AtomicBool>>,
        address: Option<String>,
        token_path: Option<PathBuf>,
        consent_timeout: Duration,
    ) -> PortalResult<Self> {
        let (tx, rx) = mpsc::channel::<Msg>();
        let (verdict_tx, verdict_rx) = mpsc::channel::<PortalResult<()>>();
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let eis_shutdown = Arc::new(Mutex::new(None));
        let status = Arc::new(Mutex::new(PortalCaptureStatus {
            state: PortalCaptureState::Establishing,
            ..Default::default()
        }));
        let manager = Manager {
            rx,
            tx: tx.clone(),
            address,
            token_path,
            handler,
            stop_flag: stop_flag.clone(),
            eis_shutdown: eis_shutdown.clone(),
            status: status.clone(),
            conn: None,
            session: None,
            activation_id: None,
            mapper: Arc::new(Mutex::new(EiMapper::with_accepting(accepting))),
            eis_join: None,
        };
        let join = std::thread::Builder::new()
            .name("LinuxPortalInputCapture".into())
            .spawn(move || {
                manager.run(verdict_tx);
                let _ = done_tx.send(());
            })
            .map_err(|e| format!("cannot spawn input-capture thread: {e}"))?;
        let mut this = Self {
            tx,
            stop_flag,
            eis_shutdown,
            status,
            done_rx,
            join: Some(join),
        };
        // The manager's own consent timeout bounds this wait; the
        // extra margin covers the requests around `Start`.
        match verdict_rx.recv_timeout(consent_timeout + REQUEST_TIMEOUT * 4) {
            Ok(Ok(())) => Ok(this),
            Ok(Err(e)) => {
                this.stop();
                Err(e)
            }
            Err(_) => {
                // Gave up waiting: flag + Stop make the manager
                // tear down whatever it eventually establishes
                // instead of arming a capture nobody owns.
                this.stop();
                Err("portal input capture timed out waiting for consent".to_owned())
            }
        }
    }

    pub fn status(&self) -> PortalCaptureStatus {
        self.status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Release any active capture, disable, and close the session.
    /// Bounded: if the manager is still stuck in a consent dialog
    /// the user is ignoring, the thread is detached and tears the
    /// session down when the dialog resolves or times out — the
    /// caller (record stop) must not hang on it.
    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        let _ = self.tx.send(Msg::Stop);
        if let Some(stream) = self
            .eis_shutdown
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
        if self.done_rx.recv_timeout(Duration::from_secs(2)).is_ok() {
            if let Some(join) = self.join.take() {
                let _ = join.join();
            }
        } else if let Some(join) = self.join.take() {
            std::mem::forget(join);
        }
    }
}

impl Drop for PortalInputCapture {
    fn drop(&mut self) {
        if self.join.is_some() {
            self.stop();
        }
    }
}

struct Manager {
    rx: mpsc::Receiver<Msg>,
    tx: mpsc::Sender<Msg>,
    address: Option<String>,
    token_path: Option<PathBuf>,
    handler: Handler,
    stop_flag: Arc<AtomicBool>,
    eis_shutdown: Arc<Mutex<Option<UnixStream>>>,
    status: Arc<Mutex<PortalCaptureStatus>>,
    conn: Option<Connection>,
    session: Option<OwnedObjectPath>,
    activation_id: Option<u32>,
    mapper: Arc<Mutex<EiMapper>>,
    eis_join: Option<std::thread::JoinHandle<()>>,
}

impl Manager {
    fn run(mut self, verdict_tx: mpsc::Sender<PortalResult<()>>) {
        match self.establish() {
            Ok(()) => {
                // Capture armed again: the disabled/revoked/
                // stream-ended/barriers latches re-arm, so a
                // later loss warns afresh.
                for key in [
                    "portal-input-capture-disabled",
                    "portal-input-capture-revoked",
                    "portal-input-capture-stream-ended",
                    "portal-input-capture-barriers",
                    "portal-input-capture-start",
                ] {
                    super::linux::forget_pending_warning_key(key);
                }
                let _ = verdict_tx.send(Ok(()));
                self.set_state(PortalCaptureState::Enabled);
                crate::err_line!(
                    "openrecorder: Wayland input capture armed via the InputCapture \
                     portal — push the pointer against any screen edge to start \
                     capturing; while capture is active the desktop stops receiving \
                     input (portal limitation), release it with Esc or by stopping \
                     the recording"
                );
            }
            Err(e) => {
                self.teardown();
                self.set_failed(e.clone());
                let _ = verdict_tx.send(Err(e));
                return;
            }
        }
        while let Ok(msg) = self.rx.recv() {
            match msg {
                Msg::Stop => break,
                Msg::Activated {
                    session,
                    activation_id,
                    cursor_position,
                } => {
                    if !self.is_session(&session) {
                        continue;
                    }
                    self.activation_id = activation_id;
                    {
                        let mut mapper = self.mapper.lock().unwrap_or_else(|e| e.into_inner());
                        match cursor_position {
                            Some((x, y)) => mapper.seed_cursor(x, y),
                            // No seed: the previous activation's
                            // last point is stale (the desktop
                            // cursor moved freely meanwhile) —
                            // mouse input drops until absolute
                            // motion or a seeded re-activation.
                            None => mapper.clear_cursor(),
                        }
                    }
                    self.set_state(PortalCaptureState::Active);
                }
                Msg::Deactivated { session } => {
                    if self.is_session(&session)
                        && self.status().state == PortalCaptureState::Active
                    {
                        self.activation_id = None;
                        self.mapper
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .clear_cursor();
                        self.set_state(PortalCaptureState::Enabled);
                    }
                }
                Msg::Disabled { session } => {
                    if self.is_session(&session) {
                        self.activation_id = None;
                        self.mapper
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .clear_cursor();
                        self.set_state(PortalCaptureState::Disabled);
                        super::linux::warn_pending_once(
                            "portal-input-capture-disabled",
                            "openrecorder: warning: the desktop disabled Wayland \
                             input capture — recording will capture nothing further; \
                             stop and restart recording to ask again",
                        );
                    }
                }
                Msg::ZonesChanged { session } => {
                    if self.is_session(&session)
                        && matches!(
                            self.status().state,
                            PortalCaptureState::Enabled | PortalCaptureState::Active
                        )
                    {
                        // Zones changed (monitor unplugged...): the
                        // old barriers are invalid. Re-read zones,
                        // re-install barriers (which suspends the
                        // session) and re-Enable.
                        match self.install_barriers().and_then(|()| self.enable()) {
                            Ok(()) => {
                                super::linux::forget_pending_warning_key(
                                    "portal-input-capture-barriers",
                                );
                            }
                            Err(e) => {
                                self.set_failed(e.clone());
                                super::linux::warn_pending_once(
                                    "portal-input-capture-barriers",
                                    &format!(
                                        "openrecorder: warning: Wayland input capture could \
                                         not re-establish barriers after a zone change ({e}) \
                                         — recording will capture nothing further"
                                    ),
                                );
                            }
                        }
                    }
                }
                Msg::SessionClosed { path } => {
                    if self.is_session(&path) {
                        self.session = None;
                        self.activation_id = None;
                        self.set_state(PortalCaptureState::Revoked);
                        super::linux::warn_pending_once(
                            "portal-input-capture-revoked",
                            "openrecorder: warning: the desktop closed the Wayland \
                             input-capture session (revoked) — recording will capture \
                             nothing further; stop and restart recording to ask again",
                        );
                        break;
                    }
                }
                Msg::EisEnded(error) => {
                    if !self.stop_flag.load(Ordering::SeqCst) {
                        let reason = error.unwrap_or_else(|| "EIS stream closed".to_owned());
                        self.set_failed(reason.clone());
                        super::linux::warn_pending_once(
                            "portal-input-capture-stream-ended",
                            &format!(
                                "openrecorder: warning: Wayland input capture event \
                                 stream ended ({reason}) — recording will capture \
                                 nothing further"
                            ),
                        );
                    }
                    break;
                }
            }
        }
        self.teardown();
        if self.status().state != PortalCaptureState::Revoked
            && self.status().state != PortalCaptureState::Failed
        {
            self.set_state(PortalCaptureState::Idle);
        }
    }

    fn status(&self) -> PortalCaptureStatus {
        self.status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn set_state(&self, state: PortalCaptureState) {
        self.status.lock().unwrap_or_else(|e| e.into_inner()).state = state;
    }

    fn set_failed(&self, error: String) {
        let mut status = self.status.lock().unwrap_or_else(|e| e.into_inner());
        status.state = PortalCaptureState::Failed;
        status.last_error = Some(error);
    }

    fn is_session(&self, path: &str) -> bool {
        self.session.as_ref().is_some_and(|s| s.as_str() == path)
    }

    fn check_stop(&self) -> PortalResult<()> {
        if self.stop_flag.load(Ordering::SeqCst) {
            Err("input capture stopped before it was established".to_owned())
        } else {
            Ok(())
        }
    }

    fn connection(&mut self) -> PortalResult<Connection> {
        if self.conn.is_none() {
            let conn = match &self.address {
                Some(address) => zbus::blocking::connection::Builder::address(address.as_str())
                    .and_then(|b| b.build())
                    .map_err(|e| format!("session bus unavailable: {e}"))?,
                None => {
                    Connection::session().map_err(|e| format!("session bus unavailable: {e}"))?
                }
            };
            // Best-effort app-id claim so the compositor can
            // persist the capture approval for this app; must
            // precede other portal requests on this connection.
            let options: HashMap<&str, Value<'_>> = HashMap::new();
            let _ = conn.call_method(
                Some(PORTAL_DEST),
                PORTAL_PATH,
                Some(REGISTRY_IFACE),
                "Register",
                &(APP_ID, options),
            );
            spawn_signal_listeners(&conn, self.tx.clone());
            self.conn = Some(conn);
        }
        Ok(self.conn.as_ref().unwrap().clone())
    }

    /// Read a `u32` property of the InputCapture interface.
    fn property_u32(conn: &Connection, name: &str) -> PortalResult<u32> {
        let reply = conn
            .call_method(
                Some(PORTAL_DEST),
                PORTAL_PATH,
                Some(PROPERTIES_IFACE),
                "Get",
                &(INPUT_CAPTURE_IFACE, name),
            )
            .map_err(|e| {
                format!(
                    "InputCapture portal unavailable (reading {name}: {e}) — the \
                     desktop may not implement it (wlroots compositors ship none)"
                )
            })?;
        let value: OwnedValue = reply
            .body()
            .deserialize()
            .map_err(|e| format!("InputCapture {name} reply: {e}"))?;
        u32::try_from(value).map_err(|e| format!("InputCapture {name} is not a u32: {e}"))
    }

    fn establish(&mut self) -> PortalResult<()> {
        let conn = self.connection()?;
        let version = Self::property_u32(&conn, "version")?;
        let supported = Self::property_u32(&conn, "SupportedCapabilities")?;
        let requested = supported & (CAP_KEYBOARD | CAP_POINTER);
        if requested == 0 {
            return Err(format!(
                "InputCapture portal supports neither keyboard nor pointer \
                 (SupportedCapabilities={supported})"
            ));
        }

        let capabilities = if version >= 2 {
            self.create_session_v2(&conn, requested)?
        } else {
            self.create_session_v1(&conn, requested)?
        };
        self.check_stop()?;
        if capabilities & (CAP_KEYBOARD | CAP_POINTER) == 0 {
            return Err("portal granted neither keyboard nor pointer capture".to_owned());
        }
        if capabilities & CAP_KEYBOARD != 0 {
            super::linux::forget_pending_warning_key("portal-input-capture-pointer-only");
        }
        if capabilities & CAP_POINTER != 0 {
            super::linux::forget_pending_warning_key("portal-input-capture-keyboard-only");
        }
        if capabilities & CAP_KEYBOARD == 0 {
            super::linux::warn_pending_once(
                "portal-input-capture-pointer-only",
                "openrecorder: warning: the desktop granted pointer-only Wayland \
                 input capture — keystrokes will not be recorded",
            );
        }
        if capabilities & CAP_POINTER == 0 {
            super::linux::warn_pending_once(
                "portal-input-capture-keyboard-only",
                "openrecorder: warning: the desktop granted keyboard-only Wayland \
                 input capture — mouse events will not be recorded",
            );
        }
        self.status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .capabilities = capabilities;

        // EIS transport must be connected before Enable.
        let handshake_rx = self.connect_eis(&conn)?;
        self.check_stop()?;
        self.install_barriers()?;
        self.check_stop()?;
        self.enable()?;
        // Honest start: the event transport must actually answer.
        match handshake_rx.recv_timeout(EIS_HANDSHAKE_TIMEOUT) {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(format!("EIS handshake failed: {e}")),
            Err(_) => return Err("EIS handshake timed out".to_owned()),
        }
        self.check_stop()
    }

    /// Interface v2: `CreateSession2` (direct reply) then `Start`
    /// (consent dialog, restore token). Returns granted
    /// capabilities.
    fn create_session_v2(&mut self, conn: &Connection, requested: u32) -> PortalResult<u32> {
        let session_token = handle_token("capture_session");
        let mut options: HashMap<&str, Value<'_>> = HashMap::new();
        options.insert("session_handle_token", Value::from(session_token.as_str()));
        let reply = conn
            .call_method(
                Some(PORTAL_DEST),
                PORTAL_PATH,
                Some(INPUT_CAPTURE_IFACE),
                "CreateSession2",
                &(options,),
            )
            .map_err(|e| format!("portal CreateSession2 call: {e}"))?;
        let results: HashMap<String, OwnedValue> = reply
            .body()
            .deserialize()
            .map_err(|e| format!("portal CreateSession2 reply: {e}"))?;
        let session: OwnedObjectPath = results
            .get("session_handle")
            .and_then(|v| OwnedObjectPath::try_from(v.clone()).ok())
            .ok_or("portal CreateSession2 response carried no session_handle")?;
        self.session = Some(session.clone());
        self.check_stop()?;

        let token = handle_token("capture_start");
        let mut options: HashMap<&str, Value<'_>> = HashMap::new();
        options.insert("handle_token", Value::from(token.as_str()));
        options.insert("capabilities", Value::from(requested));
        options.insert("persist_mode", Value::from(PERSIST_PERSISTENT));
        let restore = self.token_path.as_deref().and_then(load_restore_token);
        if let Some(restore) = &restore {
            options.insert("restore_token", Value::from(restore.as_str()));
        }
        let results = portal_request(
            conn,
            &token,
            INPUT_CAPTURE_IFACE,
            "Start",
            &(session, "", options),
            CONSENT_TIMEOUT,
        )?;
        self.finish_start(results)
    }

    fn finish_start(&mut self, results: HashMap<String, OwnedValue>) -> PortalResult<u32> {
        // Persist the (possibly rotated) restore token, 0600: it
        // is a standing grant to capture input without a dialog.
        if let (Some(path), Some(token)) = (
            &self.token_path,
            results
                .get("restore_token")
                .and_then(|v| String::try_from(v.clone()).ok()),
        ) {
            save_restore_token(path, &token);
        }
        Ok(results
            .get("capabilities")
            .and_then(|v| u32::try_from(v.clone()).ok())
            .unwrap_or(0))
    }

    /// Interface v1: deprecated `CreateSession` — the session is
    /// immediately started (consent happens here) and cannot
    /// persist. Returns granted capabilities.
    fn create_session_v1(&mut self, conn: &Connection, requested: u32) -> PortalResult<u32> {
        let token = handle_token("capture_create");
        let session_token = handle_token("capture_session");
        let mut options: HashMap<&str, Value<'_>> = HashMap::new();
        options.insert("handle_token", Value::from(token.as_str()));
        options.insert("session_handle_token", Value::from(session_token.as_str()));
        options.insert("capabilities", Value::from(requested));
        let results = portal_request(
            conn,
            &token,
            INPUT_CAPTURE_IFACE,
            "CreateSession",
            &("", options),
            CONSENT_TIMEOUT,
        )?;
        let session: OwnedObjectPath = results
            .get("session_handle")
            .and_then(|v| OwnedObjectPath::try_from(v.clone()).ok())
            .ok_or("portal CreateSession response carried no session_handle")?;
        self.session = Some(session);
        Ok(results
            .get("capabilities")
            .and_then(|v| u32::try_from(v.clone()).ok())
            .unwrap_or(0))
    }

    /// `ConnectToEIS` + spawn the libei reader thread. Returns the
    /// channel the reader reports its handshake verdict on.
    fn connect_eis(&mut self, conn: &Connection) -> PortalResult<mpsc::Receiver<PortalResult<()>>> {
        let session = self.session.clone().ok_or("no capture session")?;
        let options: HashMap<&str, Value<'_>> = HashMap::new();
        let reply = conn
            .call_method(
                Some(PORTAL_DEST),
                PORTAL_PATH,
                Some(INPUT_CAPTURE_IFACE),
                "ConnectToEIS",
                &(session, options),
            )
            .map_err(|e| format!("portal ConnectToEIS call: {e}"))?;
        let fd: OwnedFd = reply
            .body()
            .deserialize()
            .map_err(|e| format!("portal ConnectToEIS reply: {e}"))?;
        let stream = UnixStream::from(std::os::fd::OwnedFd::from(fd));
        if let Ok(clone) = stream.try_clone() {
            *self.eis_shutdown.lock().unwrap_or_else(|e| e.into_inner()) = Some(clone);
        }
        let (handshake_tx, handshake_rx) = mpsc::channel::<PortalResult<()>>();
        let handler = self.handler.clone();
        let mapper = self.mapper.clone();
        let tx = self.tx.clone();
        let join = std::thread::Builder::new()
            .name("LinuxPortalEisReader".into())
            .spawn(move || eis_reader(stream, handler, mapper, handshake_tx, tx))
            .map_err(|e| format!("cannot spawn EIS reader thread: {e}"))?;
        self.eis_join = Some(join);
        Ok(handshake_rx)
    }

    /// `GetZones` + `SetPointerBarriers` on every zone edge.
    fn install_barriers(&mut self) -> PortalResult<()> {
        let conn = self.connection()?;
        let session = self.session.clone().ok_or("no capture session")?;
        let token = handle_token("capture_zones");
        let mut options: HashMap<&str, Value<'_>> = HashMap::new();
        options.insert("handle_token", Value::from(token.as_str()));
        let results = portal_request(
            &conn,
            &token,
            INPUT_CAPTURE_IFACE,
            "GetZones",
            &(session.clone(), options),
            REQUEST_TIMEOUT,
        )?;
        let zones: Vec<(u32, u32, i32, i32)> = results
            .get("zones")
            .and_then(|v| Vec::<(u32, u32, i32, i32)>::try_from(v.clone()).ok())
            .unwrap_or_default();
        let zone_set: u32 = results
            .get("zone_set")
            .and_then(|v| u32::try_from(v.clone()).ok())
            .ok_or("portal GetZones response carried no zone_set")?;
        let zones: Vec<Zone> = zones
            .into_iter()
            .map(|(width, height, x, y)| Zone {
                x,
                y,
                width: width as i32,
                height: height as i32,
            })
            .filter(|z| z.width > 0 && z.height > 0)
            .collect();
        if zones.is_empty() {
            return Err(
                "portal reported no input zones — no pointer barrier can trigger \
                 capture"
                    .to_owned(),
            );
        }
        self.mapper
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_zones(zones.clone());

        let barriers = edge_barriers(&zones);
        let payload: Vec<HashMap<&str, Value<'_>>> = barriers
            .iter()
            .map(|b| {
                let mut info: HashMap<&str, Value<'_>> = HashMap::new();
                info.insert("barrier_id", Value::from(b.id));
                info.insert("position", Value::from(b.position));
                info
            })
            .collect();
        let token = handle_token("capture_barriers");
        let mut options: HashMap<&str, Value<'_>> = HashMap::new();
        options.insert("handle_token", Value::from(token.as_str()));
        let results = portal_request(
            &conn,
            &token,
            INPUT_CAPTURE_IFACE,
            "SetPointerBarriers",
            &(session, options, payload, zone_set),
            REQUEST_TIMEOUT,
        )?;
        let failed: Vec<u32> = results
            .get("failed_barriers")
            .and_then(|v| Vec::<u32>::try_from(v.clone()).ok())
            .unwrap_or_default();
        if failed.len() >= barriers.len() {
            return Err("the desktop refused every pointer barrier".to_owned());
        }
        if failed.is_empty() {
            super::linux::forget_pending_warning_key("portal-input-capture-barriers-refused");
        }
        if !failed.is_empty() {
            super::linux::warn_pending_once(
                "portal-input-capture-barriers-refused",
                &format!(
                    "openrecorder: warning: the desktop refused {} of {} input-capture \
                     pointer barriers — capture triggers on the remaining screen edges",
                    failed.len(),
                    barriers.len()
                ),
            );
        }
        Ok(())
    }

    fn enable(&mut self) -> PortalResult<()> {
        self.session_call("Enable", HashMap::new())
    }

    fn session_call(
        &mut self,
        method: &str,
        options: HashMap<&str, Value<'_>>,
    ) -> PortalResult<()> {
        let conn = self.connection()?;
        let session = self.session.clone().ok_or("no capture session")?;
        conn.call_method(
            Some(PORTAL_DEST),
            PORTAL_PATH,
            Some(INPUT_CAPTURE_IFACE),
            method,
            &(session, options),
        )
        .map(|_| ())
        .map_err(|e| format!("portal {method}: {e}"))
    }

    /// Best-effort release/disable/close + EIS reader shutdown.
    /// Every step is attempted even if an earlier one fails; the
    /// session dies with the bus connection at process exit at the
    /// latest.
    fn teardown(&mut self) {
        if let Some(session) = self.session.take() {
            if let Some(conn) = &self.conn {
                if self.status().state == PortalCaptureState::Active {
                    let mut options: HashMap<&str, Value<'_>> = HashMap::new();
                    if let Some(id) = self.activation_id {
                        options.insert("activation_id", Value::from(id));
                    }
                    if let Some((x, y)) = self
                        .mapper
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .cursor()
                    {
                        options.insert("cursor_position", Value::from((x, y)));
                    }
                    let _ = conn.call_method(
                        Some(PORTAL_DEST),
                        PORTAL_PATH,
                        Some(INPUT_CAPTURE_IFACE),
                        "Release",
                        &(session.clone(), options),
                    );
                }
                let options: HashMap<&str, Value<'_>> = HashMap::new();
                let _ = conn.call_method(
                    Some(PORTAL_DEST),
                    PORTAL_PATH,
                    Some(INPUT_CAPTURE_IFACE),
                    "Disable",
                    &(session.clone(), options),
                );
                let _ = conn.call_method(
                    Some(PORTAL_DEST),
                    session.as_str(),
                    Some(SESSION_IFACE),
                    "Close",
                    &(),
                );
            }
        }
        self.activation_id = None;
        if let Some(stream) = self
            .eis_shutdown
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
        if let Some(join) = self.eis_join.take() {
            let _ = join.join();
        }
    }
}

/// Forward InputCapture + Session.Closed signals into the manager
/// channel for the life of the connection.
fn spawn_signal_listeners(conn: &Connection, tx: mpsc::Sender<Msg>) {
    if let Ok(rule) = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface(INPUT_CAPTURE_IFACE)
        .and_then(|b| b.path(PORTAL_PATH))
        .map(|b| b.build())
    {
        if let Ok(iter) = MessageIterator::for_match_rule(rule, conn, Some(16)) {
            let tx = tx.clone();
            std::thread::spawn(move || {
                for msg in iter {
                    let Ok(msg) = msg else { break };
                    let Some(member) = msg.header().member().map(|m| m.to_string()) else {
                        continue;
                    };
                    let parsed = msg
                        .body()
                        .deserialize::<(OwnedObjectPath, HashMap<String, OwnedValue>)>()
                        .ok();
                    let Some((session, options)) = parsed else {
                        continue;
                    };
                    let session = session.to_string();
                    let forwarded = match member.as_str() {
                        "Activated" => Some(Msg::Activated {
                            session,
                            activation_id: options
                                .get("activation_id")
                                .and_then(|v| u32::try_from(v.clone()).ok()),
                            cursor_position: options
                                .get("cursor_position")
                                .and_then(|v| <(f64, f64)>::try_from(v.clone()).ok()),
                        }),
                        "Deactivated" => Some(Msg::Deactivated { session }),
                        "Disabled" => Some(Msg::Disabled { session }),
                        "ZonesChanged" => Some(Msg::ZonesChanged { session }),
                        _ => None,
                    };
                    if let Some(forwarded) = forwarded {
                        if tx.send(forwarded).is_err() {
                            break;
                        }
                    }
                }
            });
        }
    }
    if let Ok(rule) = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface(SESSION_IFACE)
        .and_then(|b| b.member("Closed"))
        .and_then(|b| b.path_namespace("/org/freedesktop/portal/desktop/session"))
        .map(|b| b.build())
    {
        if let Ok(iter) = MessageIterator::for_match_rule(rule, conn, Some(16)) {
            std::thread::spawn(move || {
                for msg in iter {
                    let Ok(msg) = msg else { break };
                    if let Some(path) = msg.header().path().map(|p| p.to_string()) {
                        if tx.send(Msg::SessionClosed { path }).is_err() {
                            break;
                        }
                    }
                }
            });
        }
    }
}

/// One screen zone from `GetZones` (`a(uuii)`: width, height,
/// x/y offset).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Zone {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

struct Barrier {
    id: u32,
    position: (i32, i32, i32, i32),
}

/// Pointer barriers on all four edges of every zone, following the
/// spec's coordinate examples: top `(x, y)-(x+w-1, y)`, bottom
/// `(x, y+h)-(x+w-1, y+h)`, left `(x, y)-(x, y+h-1)`, right
/// `(x+w, y)-(x+w, y+h-1)`. Interior edges of a multi-monitor
/// layout are refused by the compositor (barriers must sit on the
/// outside boundary of the zone union) and reported back in
/// `failed_barriers`; the outer edges still trigger.
fn edge_barriers(zones: &[Zone]) -> Vec<Barrier> {
    let mut barriers = Vec::new();
    let mut id = 0u32;
    for z in zones {
        // Saturating: zone geometry is portal-supplied, and an
        // origin near i32::MAX must not overflow-panic the
        // capture setup (the compositor refuses such barriers
        // and reports them in `failed_barriers`).
        let right = z.x.saturating_add(z.width);
        let bottom = z.y.saturating_add(z.height);
        for position in [
            (z.x, z.y, right.saturating_sub(1), z.y),
            (z.x, bottom, right.saturating_sub(1), bottom),
            (z.x, z.y, z.x, bottom.saturating_sub(1)),
            (right, z.y, right, bottom.saturating_sub(1)),
        ] {
            id += 1;
            barriers.push(Barrier { id, position });
        }
    }
    barriers
}

/// The libei reader thread: handshake as a receiver, bind the
/// seat capabilities we record, then map events onto
/// [`LinuxRecordedEvent`]s for the handler. Reports the handshake
/// verdict once, and `Msg::EisEnded` when the stream ends.
fn eis_reader(
    stream: UnixStream,
    handler: Handler,
    mapper: Arc<Mutex<EiMapper>>,
    handshake_tx: mpsc::Sender<PortalResult<()>>,
    tx: mpsc::Sender<Msg>,
) {
    use reis::event::{DeviceCapability, EiEvent};
    let context = match reis::ei::Context::new(stream) {
        Ok(context) => context,
        Err(e) => {
            let _ = handshake_tx.send(Err(format!("EIS context: {e}")));
            return;
        }
    };
    let (_connection, events) = match context.handshake_blocking(
        "OpenMacroRecorder",
        reis::ei::handshake::ContextType::Receiver,
    ) {
        Ok(pair) => pair,
        Err(e) => {
            let _ = handshake_tx.send(Err(e.to_string()));
            return;
        }
    };
    let _ = handshake_tx.send(Ok(()));
    let mut end_error = None;
    for event in events {
        let event = match event {
            Ok(event) => event,
            Err(e) => {
                end_error = Some(e.to_string());
                break;
            }
        };
        let input = match &event {
            EiEvent::SeatAdded(evt) => {
                evt.seat.bind_capabilities(
                    DeviceCapability::Pointer
                        | DeviceCapability::PointerAbsolute
                        | DeviceCapability::Keyboard
                        | DeviceCapability::Scroll
                        | DeviceCapability::Button,
                );
                let _ = context.flush();
                continue;
            }
            EiEvent::KeyboardKey(evt) => EiInput::Key {
                evdev: evt.key,
                down: evt.state == reis::ei::keyboard::KeyState::Press,
            },
            EiEvent::PointerMotion(evt) => EiInput::RelMotion {
                dx: evt.dx,
                dy: evt.dy,
            },
            EiEvent::PointerMotionAbsolute(evt) => EiInput::AbsMotion {
                x: evt.dx_absolute,
                y: evt.dy_absolute,
            },
            EiEvent::Button(evt) => EiInput::Button {
                button: evt.button,
                down: evt.state == reis::ei::button::ButtonState::Press,
            },
            EiEvent::ScrollDiscrete(evt) => EiInput::ScrollDiscrete {
                dx: evt.discrete_dx,
                dy: evt.discrete_dy,
            },
            EiEvent::ScrollDelta(evt) => EiInput::ScrollDelta {
                dx: evt.dx,
                dy: evt.dy,
            },
            _ => continue,
        };
        // Stamp at reader receipt, before the mapper lock and the
        // handler's own locking, so recorded DELAYs do not absorb
        // dispatch lag.
        let event_ms = crate::host::monotonic_tick_ms();
        let recorded = mapper.lock().unwrap_or_else(|e| e.into_inner()).map(input);
        for ev in recorded {
            // Contain handler panics: this thread must survive a
            // bad consumer, like the X11 capture loop.
            let _ =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handler(ev, event_ms)));
        }
    }
    let _ = tx.send(Msg::EisEnded(end_error));
}

/// One libei input event, reduced to what recording maps. Split
/// from the `reis` event types so the mapping is unit-testable
/// without a live EIS server.
#[derive(Clone, Copy, Debug, PartialEq)]
enum EiInput {
    Key {
        evdev: u32,
        down: bool,
    },
    RelMotion {
        dx: f32,
        dy: f32,
    },
    AbsMotion {
        x: f32,
        y: f32,
    },
    Button {
        button: u32,
        down: bool,
    },
    /// Discrete scroll in fractions/multiples of 120 per wheel
    /// click; positive dy = down, positive dx = right (libinput
    /// convention).
    ScrollDiscrete {
        dx: i32,
        dy: i32,
    },
    /// Smooth scroll in logical pixels, same sign convention.
    ScrollDelta {
        dx: f32,
        dy: f32,
    },
}

/// Logical pixels of smooth scroll per wheel notch (the
/// libinput/Wayland convention for a wheel detent). Smooth deltas
/// accumulate against this before a notch is recorded, mirroring
/// how X11 turns touchpad scroll into wheel button events.
const SCROLL_DELTA_PER_NOTCH: f32 = 15.0;

/// Stateful libei -> recorded-event mapping: synthetic cursor
/// position (seeded at `Activated`, accumulated from relative
/// motion, clamped to the zone union), smooth- and discrete-scroll
/// accumulation, and press/release pairing.
struct EiMapper {
    zones: Vec<Zone>,
    cursor: Option<(f32, f32)>,
    scroll_acc_x: f32,
    scroll_acc_y: f32,
    /// Discrete-scroll remainders in 120ths of a notch: high-res
    /// wheels report fractions (60 = half a notch), which the
    /// recorder's `delta / 120` would truncate to a zero wheel
    /// command, so they accumulate until a whole notch is reached.
    discrete_acc_x: i64,
    discrete_acc_y: i64,
    /// The unknown-cursor warning has fired for the current
    /// seedless episode; reset when a position is established so
    /// a later episode warns again (the pending-warning stash
    /// alone would re-log after every GUI drain).
    warned_unknown_cursor: bool,
    /// Rounded position of the last emitted mouse event (move,
    /// button or scroll). Motion that rounds to the same point —
    /// sub-pixel relative deltas during a slow drag, repeated
    /// absolute reports — is coalesced away instead of emitting a
    /// move per report: each emitted move records a command plus
    /// its own DELAY, so a slow drag otherwise bloats the macro
    /// with identical moves (the X11 capture dedups the same way
    /// via its `last_pos`). A coalesced report never reaches the
    /// recorder, so its time accumulates into the next recorded
    /// event's DELAY and total timing is preserved.
    last_emitted_pos: Option<(i32, i32)>,
    /// Press/release pairing, shared with the X11 capture: a
    /// release whose press never recorded (held before
    /// activation, pressed while paused or while the cursor was
    /// unknown) drops instead of landing in the macro as a
    /// stray up. Always enabled here — this path only ever
    /// records, never `watch_any_input`.
    pairing: CapturePairing,
    /// Recording session gate, for the pairing `delivered`
    /// verdict (see `PortalInputCapture::start`). `None`
    /// delivers everything.
    accepting: Option<Arc<AtomicBool>>,
}

impl Default for EiMapper {
    fn default() -> Self {
        Self::with_accepting(None)
    }
}

impl EiMapper {
    fn with_accepting(accepting: Option<Arc<AtomicBool>>) -> Self {
        Self {
            zones: Vec::new(),
            cursor: None,
            scroll_acc_x: 0.0,
            scroll_acc_y: 0.0,
            discrete_acc_x: 0,
            discrete_acc_y: 0,
            warned_unknown_cursor: false,
            last_emitted_pos: None,
            pairing: CapturePairing::new(true),
            accepting,
        }
    }

    /// Whether a press emitted now would reach the recording
    /// session (the handler wrapper applies the same gate).
    fn gate_open(&self) -> bool {
        self.accepting
            .as_ref()
            .is_none_or(|f| f.load(Ordering::Acquire))
    }

    fn set_zones(&mut self, zones: Vec<Zone>) {
        self.zones = zones;
    }

    fn seed_cursor(&mut self, x: f64, y: f64) {
        // A NaN seed (buggy portal `cursor_position`) is no seed
        // at all: stored, it would poison the synthetic cursor
        // for the whole activation — every move/button then
        // records at (0, 0) (`NaN.round() as i32 == 0`) and no
        // relative motion can ever recover it. Drop to the
        // unknown-cursor state instead, which warns and waits
        // for absolute motion, like a missing seed.
        if x.is_nan() || y.is_nan() {
            self.clear_cursor();
            return;
        }
        self.cursor = Some(self.clamp(x as f32, y as f32));
        // The position was re-established from outside the motion
        // stream (activation): the next motion must emit even if
        // it rounds to the point last emitted before the seed, or
        // the recorded cursor never learns where it now is.
        self.last_emitted_pos = None;
        if self.warned_unknown_cursor {
            self.warned_unknown_cursor = false;
            // Position established: the next seedless episode
            // warns again (the host gate would otherwise dedup
            // it against the previous episode for its lifetime).
            super::linux::forget_pending_warning_key("portal-input-capture-cursor-unknown");
        }
    }

    /// Forget the synthetic position: deactivation, or a
    /// re-activation whose `Activated` carried no
    /// `cursor_position`. The desktop cursor moves freely while
    /// capture is inactive, so the previous activation's last
    /// point is not an anchor for the next one. Banked scroll
    /// goes with it: whole notches accumulated while the cursor
    /// was unknown, and sub-notch remainders, would otherwise
    /// emit at the next activation's first point, recording
    /// scroll the user made before releasing capture (or a
    /// notch neither activation scrolled on its own).
    fn clear_cursor(&mut self) {
        // Pairing state is previous-activation state too: while
        // capture was released, releases went to the desktop
        // unseen, so a banked delivered flag is stale.
        self.pairing.clear();
        self.cursor = None;
        self.last_emitted_pos = None;
        self.scroll_acc_x = 0.0;
        self.scroll_acc_y = 0.0;
        self.discrete_acc_x = 0;
        self.discrete_acc_y = 0;
    }

    /// Mouse input arrived with no known position (no `Activated`
    /// seed yet, and no absolute motion since): there are no
    /// honest coordinates to record, so the event is dropped —
    /// anchoring at the first zone's origin or (0, 0) recorded
    /// corner clicks playback then reproduced. Warn once per
    /// episode through the GUI warning queue (stderr in headless
    /// runs), like the other portal degradations.
    fn warn_unknown_cursor(&mut self) {
        if !self.warned_unknown_cursor {
            self.warned_unknown_cursor = true;
            super::linux::warn_pending_once(
                "portal-input-capture-cursor-unknown",
                "openrecorder: warning: Wayland input capture did not report \
                 the cursor position — mouse moves, clicks and scroll are \
                 not being recorded until it does",
            );
        }
    }

    fn cursor(&self) -> Option<(f64, f64)> {
        self.cursor.map(|(x, y)| (f64::from(x), f64::from(y)))
    }

    /// Clamp to the union of the zones — the nearest point that is
    /// actually on a screen. Clamping to the zones' bounding box
    /// instead lets the synthetic cursor drift into the dead
    /// rectangle of an offset/L-shaped multi-monitor layout (the
    /// area beside one screen and above/below its neighbour),
    /// where no compositor cursor can be; moves and clicks
    /// recorded there play back onto no screen. Projecting to the
    /// nearest zone point makes the cursor stick to the nearer
    /// screen's edge, like a real cursor sliding along it, and
    /// cross over once the neighbouring screen is nearer.
    fn clamp(&self, x: f32, y: f32) -> (f32, f32) {
        // Bound the report to the i32 coordinate range first: an
        // infinite or merely huge motion report is a direction,
        // and the nearest-zone comparison below must still tell
        // the zones apart. Unbounded, the squared distances all
        // overflowed to infinity, every zone tied, and the first
        // zone listed won — a drag flung right on the second
        // monitor recorded its release on the first monitor's
        // edge. Zone edges are i32, so nothing on a real screen
        // is lost by the bound.
        let x = x.clamp(i32::MIN as f32, i32::MAX as f32);
        let y = y.clamp(i32::MIN as f32, i32::MAX as f32);
        let mut best: Option<(f64, f32, f32)> = None; // (dist², x, y)
        for z in &self.zones {
            if z.width <= 0 || z.height <= 0 {
                continue;
            }
            // Saturating edges: portal-supplied geometry near
            // i32::MAX must not overflow-panic, and a wrapped
            // edge below the origin would make `f32::clamp`
            // panic on min > max.
            let cx = x.clamp(
                z.x as f32,
                z.x.saturating_add(z.width).saturating_sub(1).max(z.x) as f32,
            );
            let cy = y.clamp(
                z.y as f32,
                z.y.saturating_add(z.height).saturating_sub(1).max(z.y) as f32,
            );
            // f64: with both points inside the i32 range the
            // squares reach ~2^64, past f32's exact integers —
            // in f32 neighbouring zones' distances rounded to the
            // same value and the first zone won the tie.
            let dx = f64::from(x) - f64::from(cx);
            let dy = f64::from(y) - f64::from(cy);
            let dist_sq = dx * dx + dy * dy;
            if best.is_none_or(|(d, _, _)| dist_sq < d) {
                best = Some((dist_sq, cx, cy));
            }
        }
        match best {
            Some((_, cx, cy)) => (cx, cy),
            // No usable zone: still bound to the i32 coordinate
            // range so an infinite motion report cannot leave
            // the cursor at infinity, where a later opposite
            // infinity would turn it NaN and poison it.
            None => (
                x.clamp(i32::MIN as f32, i32::MAX as f32),
                y.clamp(i32::MIN as f32, i32::MAX as f32),
            ),
        }
    }

    fn cursor_i32(&self) -> Option<(i32, i32)> {
        self.cursor
            .map(|(x, y)| (x.round() as i32, y.round() as i32))
    }

    /// Emit a move for the fractional cursor position, coalescing
    /// reports that round to the last emitted point (see
    /// `last_emitted_pos`). The fractional cursor has already been
    /// updated by the caller, so coalesced sub-pixel motion still
    /// accumulates toward the next emitted point.
    fn emit_move(&mut self, next: (f32, f32)) -> Vec<LinuxRecordedEvent> {
        let pos = (next.0.round() as i32, next.1.round() as i32);
        if self.last_emitted_pos == Some(pos) {
            return Vec::new();
        }
        self.last_emitted_pos = Some(pos);
        vec![LinuxRecordedEvent::MouseMove { x: pos.0, y: pos.1 }]
    }

    fn map(&mut self, input: EiInput) -> Vec<LinuxRecordedEvent> {
        match input {
            EiInput::Key { evdev, down } => match evdev_to_vk(evdev) {
                Some(vk) if down => {
                    self.pairing.key_press(evdev, vk, self.gate_open());
                    vec![LinuxRecordedEvent::Key { vk, down }]
                }
                // Release: emit only when its press recorded
                // (and no same-VK key is still down).
                Some(vk) if self.pairing.key_release(evdev, vk) => {
                    vec![LinuxRecordedEvent::Key { vk, down }]
                }
                _ => Vec::new(),
            },
            EiInput::RelMotion { dx, dy } => {
                // Accumulate from the fractional cursor, NOT the
                // rounded one: sub-pixel deltas (slow drags) would
                // otherwise round away every event and the recorded
                // cursor would never move (or move 1px per event
                // for 0.6px deltas). With no seed the delta has no
                // anchor — drop it rather than inventing one.
                let Some((x, y)) = self.cursor else {
                    self.warn_unknown_cursor();
                    return Vec::new();
                };
                // A NaN delta is dropped per axis, like the
                // smooth-scroll feed: stored, it poisons the
                // synthetic cursor for the rest of the drag —
                // every later move/button records at (0, 0) and
                // no relative motion recovers it. An infinite
                // delta is a direction, not poison: the clamp
                // lands it on the zone edge it points at.
                let dx = if dx.is_nan() { 0.0 } else { dx };
                let dy = if dy.is_nan() { 0.0 } else { dy };
                let next = self.clamp(x + dx, y + dy);
                self.cursor = Some(next);
                self.emit_move(next)
            }
            EiInput::AbsMotion { x, y } => {
                // A NaN report carries no position: keep the
                // known cursor instead of poisoning it (see the
                // relative-motion arm). Infinite reports clamp
                // to the edge they point at.
                if x.is_nan() || y.is_nan() {
                    if self.cursor.is_none() {
                        self.warn_unknown_cursor();
                    }
                    return Vec::new();
                }
                let next = self.clamp(x, y);
                self.cursor = Some(next);
                if self.warned_unknown_cursor {
                    self.warned_unknown_cursor = false;
                    super::linux::forget_pending_warning_key(
                        "portal-input-capture-cursor-unknown",
                    );
                }
                self.emit_move(next)
            }
            EiInput::Button { button, down } => {
                // Pairing is tracked even when the press cannot
                // record (cursor unknown, gate closed), so its
                // later release drops instead of recording as an
                // orphan; a release clears pairing even when it
                // cannot emit. Detail numbering matches the X11
                // capture the pairing logic is shared with.
                let Some(detail) = evdev_button_detail(button) else {
                    return Vec::new();
                };
                let pos = self.cursor_i32();
                if pos.is_none() {
                    self.warn_unknown_cursor();
                }
                let emit = if down {
                    self.pairing
                        .button_press(detail, pos.is_some() && self.gate_open())
                } else {
                    self.pairing.button_release(detail)
                };
                let out: Vec<_> = match (emit, pos) {
                    (true, Some((x, y))) => {
                        evdev_button_event(button, down, x, y).into_iter().collect()
                    }
                    _ => Vec::new(),
                };
                if !out.is_empty() {
                    let (x, y) = pos.unwrap();
                    // The click already records this point; a
                    // following motion report rounding to it is not
                    // a move (mirrors the X11 capture's `last_pos`).
                    self.last_emitted_pos = Some((x, y));
                }
                out
            }
            EiInput::ScrollDiscrete { dx, dy } => {
                // Accumulate fractions of 120 and emit only whole
                // notches (see `discrete_acc_*`); the remainder —
                // including a direction reversal unwinding it —
                // carries into the next step. Whole notches from
                // one step stay in a single event, as before. With
                // no known position the total stays accumulated
                // and emits once a seed lands, instead of
                // recording scroll at an invented point.
                self.discrete_acc_y += i64::from(dy);
                self.discrete_acc_x += i64::from(dx);
                let Some((x, y)) = self.cursor_i32() else {
                    self.warn_unknown_cursor();
                    return Vec::new();
                };
                let notches_y = self.discrete_acc_y / 120;
                self.discrete_acc_y -= notches_y * 120;
                let notches_x = self.discrete_acc_x / 120;
                self.discrete_acc_x -= notches_x * 120;
                let mut out = Vec::new();
                if notches_y != 0 {
                    out.push(LinuxRecordedEvent::Scroll {
                        // Recorded delta is WHEEL_DELTA-signed:
                        // +120 = up; libei dy positive = down.
                        delta: (-notches_y * 120).clamp(-2_147_483_640, 2_147_483_640) as i32,
                        horizontal: false,
                        x,
                        y,
                    });
                }
                if notches_x != 0 {
                    out.push(LinuxRecordedEvent::Scroll {
                        delta: (notches_x * 120).clamp(-2_147_483_640, 2_147_483_640) as i32,
                        horizontal: true,
                        x,
                        y,
                    });
                }
                if !out.is_empty() {
                    self.last_emitted_pos = Some((x, y));
                }
                out
            }
            EiInput::ScrollDelta { dx, dy } => {
                // Same unknown-position rule as discrete scroll:
                // keep accumulating, emit at the seeded point. A
                // non-finite step is dropped per axis instead of
                // poisoning the accumulator: NaN would make every
                // later comparison false (smooth scroll silently
                // never records again) and an infinite total would
                // spin the per-notch loop below forever.
                if dx.is_finite() {
                    self.scroll_acc_x += dx;
                }
                if dy.is_finite() {
                    self.scroll_acc_y += dy;
                }
                let Some((x, y)) = self.cursor_i32() else {
                    self.warn_unknown_cursor();
                    return Vec::new();
                };
                // Whole notches from one step coalesce into a
                // single event, like discrete scroll: a fast fling
                // reporting hundreds of logical pixels otherwise
                // records one command per notch (all at the same
                // timestamp), and an absurd total must not wedge
                // the capture thread emitting events. The
                // sub-notch remainder — including a direction
                // reversal unwinding it — carries into the next
                // step. Recorded delta is WHEEL_DELTA-signed:
                // +120 = up/right; libei dy positive = down,
                // dx positive = right.
                let mut out = Vec::new();
                let notches_y = take_smooth_notches(&mut self.scroll_acc_y);
                if notches_y != 0 {
                    out.push(LinuxRecordedEvent::Scroll {
                        delta: smooth_scroll_delta(-notches_y),
                        horizontal: false,
                        x,
                        y,
                    });
                }
                let notches_x = take_smooth_notches(&mut self.scroll_acc_x);
                if notches_x != 0 {
                    out.push(LinuxRecordedEvent::Scroll {
                        delta: smooth_scroll_delta(notches_x),
                        horizontal: true,
                        x,
                        y,
                    });
                }
                if !out.is_empty() {
                    self.last_emitted_pos = Some((x, y));
                }
                out
            }
        }
    }
}

/// Largest notch count one smooth-scroll step records: the same
/// delta cap the discrete path applies (`17_895_697 * 120` is the
/// largest multiple of 120 inside `i32`), so an absurd total is
/// bounded instead of overflowing the recorded delta.
const MAX_SMOOTH_NOTCHES: i64 = 17_895_697;

/// Drain the whole notches from a smooth-scroll accumulator,
/// leaving the signed sub-notch remainder for the next step. An
/// accumulator that overflowed to infinity (finite steps summing
/// past `f32::MAX`) drains as the capped count and resets, so it
/// cannot wedge or poison later steps; NaN (unreachable through
/// the sanitized feed, kept total here) drains as nothing.
fn take_smooth_notches(acc: &mut f32) -> i64 {
    if !acc.is_finite() {
        let notches = if *acc == f32::INFINITY {
            MAX_SMOOTH_NOTCHES
        } else if *acc == f32::NEG_INFINITY {
            -MAX_SMOOTH_NOTCHES
        } else {
            0
        };
        *acc = 0.0;
        return notches;
    }
    let notches = (*acc / SCROLL_DELTA_PER_NOTCH).trunc();
    *acc %= SCROLL_DELTA_PER_NOTCH;
    // The float-to-int cast saturates; clamp before the caller
    // scales by 120 so the product stays inside `i32`.
    (notches as i64).clamp(-MAX_SMOOTH_NOTCHES, MAX_SMOOTH_NOTCHES)
}

/// Recorded WHEEL_DELTA delta for a signed notch count already
/// bounded by [`MAX_SMOOTH_NOTCHES`].
fn smooth_scroll_delta(notches: i64) -> i32 {
    (notches * 120) as i32
}

/// evdev button code -> X11 button detail, the numbering
/// `CapturePairing` keys on (side/extra are 8/9 there).
fn evdev_button_detail(button: u32) -> Option<u32> {
    Some(match button {
        0x110 => 1, // BTN_LEFT
        0x111 => 3, // BTN_RIGHT
        0x112 => 2, // BTN_MIDDLE
        0x113 => 8, // BTN_SIDE
        0x114 => 9, // BTN_EXTRA
        _ => return None,
    })
}

/// evdev button code -> recorded event shape, mirroring the X11
/// `linux_button_event` choices (side/extra buttons record as the
/// inert `WM_XBUTTON*` codes 523/524).
fn evdev_button_event(button: u32, down: bool, x: i32, y: i32) -> Option<LinuxRecordedEvent> {
    use MouseEventCodes as C;
    let code = match (button, down) {
        (0x110, true) => C::LeftButtonDown, // BTN_LEFT
        (0x110, false) => C::LeftButtonUp,
        (0x111, true) => C::RightButtonDown, // BTN_RIGHT
        (0x111, false) => C::RightButtonUp,
        (0x112, true) => C::MiddleButtonDown, // BTN_MIDDLE
        (0x112, false) => C::MiddleButtonUp,
        (0x113, true) | (0x114, true) => C::Other(523), // BTN_SIDE / BTN_EXTRA
        (0x113, false) | (0x114, false) => C::Other(524),
        _ => return None,
    };
    Some(LinuxRecordedEvent::MouseButton { code, x, y })
}

/// evdev key code (`KEY_*` in `input-event-codes.h`, what libei
/// keyboard events carry) -> Windows VK code, aligned with the
/// X11 backend's `keysym_to_vk` coverage. The physical key is what
/// Windows records, so layout-dependent identity is deliberately
/// not consulted.
fn evdev_to_vk(code: u32) -> Option<i32> {
    Some(match code {
        1 => 0x1B,                               // KEY_ESC
        2..=10 => 0x31 + (code - 2) as i32,      // KEY_1..KEY_9
        11 => 0x30,                              // KEY_0
        12 => 0xBD,                              // KEY_MINUS
        13 => 0xBB,                              // KEY_EQUAL
        14 => 0x08,                              // KEY_BACKSPACE
        15 => 0x09,                              // KEY_TAB
        16 => 0x51,                              // KEY_Q
        17 => 0x57,                              // KEY_W
        18 => 0x45,                              // KEY_E
        19 => 0x52,                              // KEY_R
        20 => 0x54,                              // KEY_T
        21 => 0x59,                              // KEY_Y
        22 => 0x55,                              // KEY_U
        23 => 0x49,                              // KEY_I
        24 => 0x4F,                              // KEY_O
        25 => 0x50,                              // KEY_P
        26 => 0xDB,                              // KEY_LEFTBRACE
        27 => 0xDD,                              // KEY_RIGHTBRACE
        28 => 0x0D,                              // KEY_ENTER
        29 => 0xA2,                              // KEY_LEFTCTRL
        30 => 0x41,                              // KEY_A
        31 => 0x53,                              // KEY_S
        32 => 0x44,                              // KEY_D
        33 => 0x46,                              // KEY_F
        34 => 0x47,                              // KEY_G
        35 => 0x48,                              // KEY_H
        36 => 0x4A,                              // KEY_J
        37 => 0x4B,                              // KEY_K
        38 => 0x4C,                              // KEY_L
        39 => 0xBA,                              // KEY_SEMICOLON
        40 => 0xDE,                              // KEY_APOSTROPHE
        41 => 0xC0,                              // KEY_GRAVE
        42 => 0xA0,                              // KEY_LEFTSHIFT
        43 => 0xDC,                              // KEY_BACKSLASH
        44 => 0x5A,                              // KEY_Z
        45 => 0x58,                              // KEY_X
        46 => 0x43,                              // KEY_C
        47 => 0x56,                              // KEY_V
        48 => 0x42,                              // KEY_B
        49 => 0x4E,                              // KEY_N
        50 => 0x4D,                              // KEY_M
        51 => 0xBC,                              // KEY_COMMA
        52 => 0xBE,                              // KEY_DOT
        53 => 0xBF,                              // KEY_SLASH
        54 => 0xA1,                              // KEY_RIGHTSHIFT
        55 => 0x6A,                              // KEY_KPASTERISK
        56 => 0xA4,                              // KEY_LEFTALT
        57 => 0x20,                              // KEY_SPACE
        58 => 0x14,                              // KEY_CAPSLOCK
        59..=68 => 0x70 + (code - 59) as i32,    // KEY_F1..KEY_F10
        69 => 0x90,                              // KEY_NUMLOCK
        70 => 0x91,                              // KEY_SCROLLLOCK
        71 => 0x67,                              // KEY_KP7
        72 => 0x68,                              // KEY_KP8
        73 => 0x69,                              // KEY_KP9
        74 => 0x6D,                              // KEY_KPMINUS
        75 => 0x64,                              // KEY_KP4
        76 => 0x65,                              // KEY_KP5
        77 => 0x66,                              // KEY_KP6
        78 => 0x6B,                              // KEY_KPPLUS
        79 => 0x61,                              // KEY_KP1
        80 => 0x62,                              // KEY_KP2
        81 => 0x63,                              // KEY_KP3
        82 => 0x60,                              // KEY_KP0
        83 => 0x6E,                              // KEY_KPDOT
        86 => 0xE2,                              // KEY_102ND -> VK_OEM_102
        // IME mode keys (input-event-codes.h), aligned with the X11
        // Hangul/Henkan keysym table.
        85 => 0x1F,  // KEY_ZENKAKUHANKAKU -> VK_IME_MODECHANGE
        90 => 0x15,  // KEY_KATAKANA -> VK_KANA
        91 => 0x15,  // KEY_HIRAGANA -> VK_KANA
        92 => 0x1C,  // KEY_HENKAN -> VK_IME_CONVERT
        93 => 0x15,  // KEY_KATAKANAHIRAGANA -> VK_KANA
        94 => 0x1D,  // KEY_MUHENKAN -> VK_IME_NONCONVERT
        122 => 0x15, // KEY_HANGEUL -> VK_HANGUL
        123 => 0x19, // KEY_HANJA -> VK_HANJA
        87 => 0x7A,                              // KEY_F11
        88 => 0x7B,                              // KEY_F12
        96 => 0x0D,                              // KEY_KPENTER
        97 => 0xA3,                              // KEY_RIGHTCTRL
        98 => 0x6F,                              // KEY_KPSLASH
        99 => 0x2C,                              // KEY_SYSRQ (Print Screen)
        100 => 0xA5,                             // KEY_RIGHTALT
        102 => 0x24,                             // KEY_HOME
        103 => 0x26,                             // KEY_UP
        104 => 0x21,                             // KEY_PAGEUP
        105 => 0x25,                             // KEY_LEFT
        106 => 0x27,                             // KEY_RIGHT
        107 => 0x23,                             // KEY_END
        108 => 0x28,                             // KEY_DOWN
        109 => 0x22,                             // KEY_PAGEDOWN
        110 => 0x2D,                             // KEY_INSERT
        111 => 0x2E,                             // KEY_DELETE
        113 => 0xAD,                             // KEY_MUTE
        114 => 0xAE,                             // KEY_VOLUMEDOWN
        115 => 0xAF,                             // KEY_VOLUMEUP
        117 => 0xBB,                             // KEY_KPEQUAL -> VK_OEM_PLUS (X11 KP_Equal parity)
        119 => 0x13,                             // KEY_PAUSE
        121 => 0x6C,                             // KEY_KPCOMMA -> VK_SEPARATOR
        125 => 0x5B,                             // KEY_LEFTMETA
        126 => 0x5C,                             // KEY_RIGHTMETA
        127 => 0x5D,                             // KEY_COMPOSE (Menu)
        139 => 0x5D,                             // KEY_MENU
        163 => 0xB0,                             // KEY_NEXTSONG
        164 => 0xB3,                             // KEY_PLAYPAUSE
        165 => 0xB1,                             // KEY_PREVIOUSSONG
        166 => 0xB2,                             // KEY_STOPCD
        183..=194 => 0x7C + (code - 183) as i32, // KEY_F13..KEY_F24
        // Browser/launch keys, aligned with the X11 XF86 table.
        128 => 0xA9, // KEY_STOP -> BrowserStop
        140 => 0xB7, // KEY_CALC -> LaunchApplication2
        155 => 0xB4, // KEY_MAIL -> LaunchMail
        156 => 0xAB, // KEY_BOOKMARKS -> BrowserFavorites
        157 => 0xB6, // KEY_COMPUTER -> LaunchApplication1
        158 => 0xA6, // KEY_BACK -> BrowserBack
        159 => 0xA7, // KEY_FORWARD -> BrowserForward
        172 => 0xAC, // KEY_HOMEPAGE -> BrowserHome
        173 => 0xA8, // KEY_REFRESH -> BrowserRefresh
        217 => 0xAA, // KEY_SEARCH -> BrowserSearch
        226 => 0xB5, // KEY_MEDIA -> SelectMedia
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evdev_keys_map_to_vk() {
        assert_eq!(evdev_to_vk(1), Some(0x1B)); // Esc
        assert_eq!(evdev_to_vk(30), Some(0x41)); // A
        assert_eq!(evdev_to_vk(2), Some(0x31)); // 1
        assert_eq!(evdev_to_vk(11), Some(0x30)); // 0
        assert_eq!(evdev_to_vk(57), Some(0x20)); // Space
        assert_eq!(evdev_to_vk(59), Some(0x70)); // F1
        assert_eq!(evdev_to_vk(68), Some(0x79)); // F10
        assert_eq!(evdev_to_vk(87), Some(0x7A)); // F11
        assert_eq!(evdev_to_vk(183), Some(0x7C)); // F13
        assert_eq!(evdev_to_vk(194), Some(0x87)); // F24
        assert_eq!(evdev_to_vk(29), Some(0xA2)); // LeftCtrl
        assert_eq!(evdev_to_vk(97), Some(0xA3)); // RightCtrl
        assert_eq!(evdev_to_vk(125), Some(0x5B)); // LeftMeta
        assert_eq!(evdev_to_vk(71), Some(0x67)); // KP7
        assert_eq!(evdev_to_vk(0), None);
        assert_eq!(evdev_to_vk(0x2C0), None); // BTN_* range is not a key
        assert_eq!(evdev_to_vk(86), Some(0xE2)); // KEY_102ND (86) -> VK_OEM_102
        assert_eq!(evdev_to_vk(94), Some(0x1D)); // KEY_MUHENKAN -> VK_IME_NONCONVERT (not 102ND)
        assert_eq!(evdev_to_vk(85), Some(0x1F)); // KEY_ZENKAKUHANKAKU
        assert_eq!(evdev_to_vk(92), Some(0x1C)); // KEY_HENKAN
        assert_eq!(evdev_to_vk(93), Some(0x15)); // KEY_KATAKANAHIRAGANA
        assert_eq!(evdev_to_vk(122), Some(0x15)); // KEY_HANGEUL
        assert_eq!(evdev_to_vk(123), Some(0x19)); // KEY_HANJA
        assert_eq!(evdev_to_vk(117), Some(0xBB)); // KEY_KPEQUAL -> VK_OEM_PLUS (X11 KP_Equal parity)
                                                 // Browser/launch keys record as their Windows VKs, aligned
                                                 // with the X11 keysym table (input-event-codes.h values).
        assert_eq!(evdev_to_vk(158), Some(0xA6)); // KEY_BACK -> BrowserBack
        assert_eq!(evdev_to_vk(159), Some(0xA7)); // KEY_FORWARD -> BrowserForward
        assert_eq!(evdev_to_vk(173), Some(0xA8)); // KEY_REFRESH -> BrowserRefresh
        assert_eq!(evdev_to_vk(128), Some(0xA9)); // KEY_STOP -> BrowserStop
        assert_eq!(evdev_to_vk(217), Some(0xAA)); // KEY_SEARCH -> BrowserSearch
        assert_eq!(evdev_to_vk(156), Some(0xAB)); // KEY_BOOKMARKS -> BrowserFavorites
        assert_eq!(evdev_to_vk(172), Some(0xAC)); // KEY_HOMEPAGE -> BrowserHome
        assert_eq!(evdev_to_vk(155), Some(0xB4)); // KEY_MAIL -> LaunchMail
        assert_eq!(evdev_to_vk(226), Some(0xB5)); // KEY_MEDIA -> SelectMedia
        assert_eq!(evdev_to_vk(157), Some(0xB6)); // KEY_COMPUTER -> LaunchApplication1
        assert_eq!(evdev_to_vk(140), Some(0xB7)); // KEY_CALC -> LaunchApplication2
    }

    #[test]
    fn edge_barriers_follow_spec_coordinates() {
        let zones = [
            Zone {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
            Zone {
                x: 1920,
                y: 0,
                width: 1920,
                height: 1080,
            },
        ];
        let barriers = edge_barriers(&zones);
        assert_eq!(barriers.len(), 8);
        // Spec examples for the left screen of a dual setup.
        assert_eq!(barriers[0].position, (0, 0, 1919, 0)); // top
        assert_eq!(barriers[1].position, (0, 1080, 1919, 1080)); // bottom
        assert_eq!(barriers[2].position, (0, 0, 0, 1079)); // left
        assert_eq!(barriers[3].position, (1920, 0, 1920, 1079)); // interior
        assert_eq!(barriers[7].position, (3840, 0, 3840, 1079)); // right edge
        assert!(barriers.iter().all(|b| b.id != 0));
        let ids: Vec<u32> = barriers.iter().map(|b| b.id).collect();
        assert_eq!(ids, vec![1, 2, 3, 4, 5, 6, 7, 8]);
    }

    #[test]
    fn mapper_accumulates_and_clamps_cursor() {
        let mut mapper = EiMapper::default();
        mapper.set_zones(vec![Zone {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        }]);
        // Activated seeds just outside the right edge; clamped in.
        mapper.seed_cursor(1950.0, 540.0);
        assert_eq!(mapper.cursor(), Some((1919.0, 540.0)));
        let out = mapper.map(EiInput::RelMotion {
            dx: -100.0,
            dy: 10.0,
        });
        assert_eq!(out, vec![LinuxRecordedEvent::MouseMove { x: 1819, y: 550 }]);
        // Button lands at the synthetic cursor.
        let out = mapper.map(EiInput::Button {
            button: 0x110,
            down: true,
        });
        assert_eq!(
            out,
            vec![LinuxRecordedEvent::MouseButton {
                code: MouseEventCodes::LeftButtonDown,
                x: 1819,
                y: 550
            }]
        );
        // Absolute motion clamps to the zone union too.
        let out = mapper.map(EiInput::AbsMotion { x: -5.0, y: 9999.0 });
        assert_eq!(out, vec![LinuxRecordedEvent::MouseMove { x: 0, y: 1079 }]);
    }

    #[test]
    fn mapper_nan_motion_does_not_poison_cursor() {
        // Non-finite motion from a buggy compositor/libei feed:
        // the smooth-scroll arm already drops it per axis, but
        // motion stored it — one NaN delta/seed/absolute report
        // poisoned the synthetic cursor for the whole drag, so
        // every later move and the button release recorded at
        // (0, 0) instead of where the drag actually ended.
        let mut mapper = EiMapper::default();
        mapper.set_zones(vec![Zone {
            x: -1920,
            y: -1080,
            width: 1920,
            height: 1080,
        }]);
        // NaN seed = no seed: unknown, not a (0, 0) anchor.
        mapper.seed_cursor(f64::NAN, -500.0);
        assert_eq!(mapper.cursor(), None);
        assert!(mapper
            .map(EiInput::Button {
                button: 0x110,
                down: true,
            })
            .is_empty());
        // A real seed on the negative monitor keeps its sign.
        mapper.seed_cursor(-1000.0, -500.0);
        assert_eq!(mapper.cursor(), Some((-1000.0, -500.0)));
        // NaN relative delta drops per axis; the drag continues
        // from the last honest point.
        let out = mapper.map(EiInput::RelMotion {
            dx: f32::NAN,
            dy: 10.0,
        });
        assert_eq!(
            out,
            vec![LinuxRecordedEvent::MouseMove { x: -1000, y: -490 }]
        );
        // NaN absolute report keeps the known cursor.
        assert!(mapper
            .map(EiInput::AbsMotion {
                x: f32::NAN,
                y: -100.0,
            })
            .is_empty());
        assert_eq!(mapper.cursor(), Some((-1000.0, -490.0)));
        // Infinite relative motion is a direction: it lands on
        // the zone edge it points at — not at the origin. The
        // button press above was dropped while the cursor was
        // unknown, so its release is an orphan and drops too; a
        // genuine pair records at the edge point.
        let out = mapper.map(EiInput::RelMotion {
            dx: f32::INFINITY,
            dy: f32::NEG_INFINITY,
        });
        assert_eq!(out, vec![LinuxRecordedEvent::MouseMove { x: -1, y: -1080 }]);
        assert!(mapper
            .map(EiInput::Button {
                button: 0x110,
                down: false,
            })
            .is_empty());
        assert_eq!(
            mapper.map(EiInput::Button {
                button: 0x110,
                down: true,
            }),
            vec![LinuxRecordedEvent::MouseButton {
                code: MouseEventCodes::LeftButtonDown,
                x: -1,
                y: -1080
            }]
        );
        assert_eq!(
            mapper.map(EiInput::Button {
                button: 0x110,
                down: false,
            }),
            vec![LinuxRecordedEvent::MouseButton {
                code: MouseEventCodes::LeftButtonUp,
                x: -1,
                y: -1080
            }]
        );
        // Extreme portal zone geometry must not overflow the
        // edge arithmetic (panic in debug, clamp min > max).
        mapper.set_zones(vec![Zone {
            x: i32::MAX - 10,
            y: i32::MIN,
            width: 1920,
            height: 1080,
        }]);
        mapper.seed_cursor(f64::INFINITY, f64::NEG_INFINITY);
        let (cx, cy) = mapper.cursor().unwrap();
        assert!(cx.is_finite() && cy.is_finite(), "cursor ({cx}, {cy})");
        assert_eq!(cy, f64::from(i32::MIN));
    }

    #[test]
    fn mapper_clamps_cursor_to_zone_union_not_bounding_box() {
        // Offset dual-monitor layout: the second screen starts
        // halfway down the first, so the rectangle above it
        // (x >= 1920, y < 540) is dead space no compositor cursor
        // can occupy. Clamping to the zones' bounding box lets the
        // synthetic cursor drift into that dead rectangle; moves
        // and clicks recorded there play back onto no screen (the
        // compositor clamps the warp to a screen edge, so the
        // click lands somewhere the user never pointed). The clamp
        // must be to the union of the zones: the nearest point
        // that is actually on a screen.
        let mut mapper = EiMapper::default();
        mapper.set_zones(vec![
            Zone {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
            Zone {
                x: 1920,
                y: 540,
                width: 1920,
                height: 1080,
            },
        ]);
        mapper.seed_cursor(1900.0, 200.0);
        // Push right, into the dead rectangle above screen two:
        // the cursor sticks to screen one's right edge instead.
        let out = mapper.map(EiInput::RelMotion { dx: 100.0, dy: 0.0 });
        assert_eq!(out, vec![LinuxRecordedEvent::MouseMove { x: 1919, y: 200 }]);
        // A click there is recorded on screen one, not in dead space.
        let out = mapper.map(EiInput::Button {
            button: 0x110,
            down: true,
        });
        assert_eq!(
            out,
            vec![LinuxRecordedEvent::MouseButton {
                code: MouseEventCodes::LeftButtonDown,
                x: 1919,
                y: 200
            }]
        );
        // Moving down along the edge crosses onto screen two once
        // it is the nearer zone, then moves freely inside it.
        let out = mapper.map(EiInput::RelMotion {
            dx: 100.0,
            dy: 400.0,
        });
        assert_eq!(out, vec![LinuxRecordedEvent::MouseMove { x: 2019, y: 600 }]);
        // Absolute motion into dead space projects to the nearest
        // screen edge (here screen two's top edge is nearer than
        // screen one's right edge), and a seed in dead space lands
        // on the nearest screen the same way.
        let out = mapper.map(EiInput::AbsMotion {
            x: 3000.0,
            y: 100.0,
        });
        assert_eq!(out, vec![LinuxRecordedEvent::MouseMove { x: 3000, y: 540 }]);
        mapper.seed_cursor(3000.0, 500.0);
        assert_eq!(mapper.cursor(), Some((3000.0, 540.0)));
    }

    #[test]
    fn mapper_extreme_motion_lands_on_nearest_zone_edge() {
        // Multi-monitor: an infinite (or merely huge) motion report
        // is a direction — it must land on the edge of the zone it
        // points at, not teleport to whichever zone is listed
        // first. The squared-distance comparison overflowed f32
        // for every zone, so all zones tied at infinity and the
        // first one always won.
        let mut mapper = EiMapper::default();
        mapper.set_zones(vec![
            Zone {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
            Zone {
                x: 1920,
                y: 0,
                width: 1920,
                height: 1080,
            },
        ]);
        mapper.seed_cursor(3000.0, 500.0);
        let out = mapper.map(EiInput::RelMotion {
            dx: f32::INFINITY,
            dy: 0.0,
        });
        assert_eq!(out, vec![LinuxRecordedEvent::MouseMove { x: 3839, y: 500 }]);
        // A huge finite absolute report points the same way.
        let out = mapper.map(EiInput::AbsMotion {
            x: 1.0e20,
            y: 500.0,
        });
        assert_eq!(mapper.cursor(), Some((3839.0, 500.0)));
        assert!(out.is_empty(), "already at that edge: {out:?}");
        // And the opposite direction lands on the first zone's
        // left edge, not the second zone's.
        let out = mapper.map(EiInput::RelMotion {
            dx: f32::NEG_INFINITY,
            dy: 0.0,
        });
        assert_eq!(out, vec![LinuxRecordedEvent::MouseMove { x: 0, y: 500 }]);
        // A seed far below both zones keeps its x on the zone
        // under it instead of snapping to the first zone.
        mapper.seed_cursor(3000.0, 1.0e20);
        assert_eq!(mapper.cursor(), Some((3000.0, 1079.0)));
    }

    #[test]
    fn mapper_fractional_relative_motion_accumulates() {
        // libei relative motion is fractional (slow drags / high-DPI
        // mice emit sub-pixel deltas). The synthetic cursor must keep
        // the fraction between events: rounding it away each event
        // makes a 0.4px/event drag never move, and a 0.6px/event
        // drag move a full pixel per event.
        let mut mapper = EiMapper::default();
        mapper.set_zones(vec![Zone {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        }]);
        mapper.seed_cursor(100.0, 100.0);
        // Reports rounding to the last emitted point coalesce, so
        // track the last EMITTED move across the loop.
        let mut last = None;
        for _ in 0..10 {
            if let Some(ev) = mapper
                .map(EiInput::RelMotion { dx: 0.4, dy: -0.4 })
                .into_iter()
                .next()
            {
                last = Some(ev);
            }
        }
        assert_eq!(last, Some(LinuxRecordedEvent::MouseMove { x: 104, y: 96 }));
        // A button after fractional motion lands at the accumulated
        // position, not the last rounded one.
        assert_eq!(
            mapper.map(EiInput::Button {
                button: 0x110,
                down: true
            }),
            vec![LinuxRecordedEvent::MouseButton {
                code: MouseEventCodes::LeftButtonDown,
                x: 104,
                y: 96
            }]
        );
    }

    #[test]
    fn mapper_coalesces_motion_rounding_to_last_emitted_point() {
        // Sub-pixel relative reports during a slow drag round to
        // the same point several times in a row. Emitting a move
        // per report records an identical move (plus its own
        // DELAY) each time; coalescing them lets the gap accumulate
        // into the next recorded event's DELAY instead. The
        // fractional cursor must still accumulate underneath.
        let mut mapper = EiMapper::default();
        mapper.set_zones(vec![Zone {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        }]);
        mapper.seed_cursor(100.0, 100.0);
        let mut emitted = Vec::new();
        for _ in 0..10 {
            emitted.extend(mapper.map(EiInput::RelMotion { dx: 0.4, dy: -0.4 }));
        }
        assert_eq!(
            emitted,
            vec![
                LinuxRecordedEvent::MouseMove { x: 100, y: 100 },
                LinuxRecordedEvent::MouseMove { x: 101, y: 99 },
                LinuxRecordedEvent::MouseMove { x: 102, y: 98 },
                LinuxRecordedEvent::MouseMove { x: 103, y: 97 },
                LinuxRecordedEvent::MouseMove { x: 104, y: 96 },
            ]
        );
        // Repeated absolute reports of the same point coalesce too,
        // and motion after a click at that point is not a move.
        assert!(mapper
            .map(EiInput::AbsMotion { x: 104.2, y: 95.8 })
            .is_empty());
        assert_eq!(
            mapper.map(EiInput::Button {
                button: 0x110,
                down: true
            }),
            vec![LinuxRecordedEvent::MouseButton {
                code: MouseEventCodes::LeftButtonDown,
                x: 104,
                y: 96
            }]
        );
        assert!(mapper
            .map(EiInput::RelMotion { dx: 0.1, dy: 0.0 })
            .is_empty());
        assert_eq!(
            mapper.map(EiInput::RelMotion { dx: 1.0, dy: 0.0 }),
            vec![LinuxRecordedEvent::MouseMove { x: 105, y: 96 }]
        );
        // A re-seed re-establishes the position from outside the
        // motion stream: the next motion emits even when it rounds
        // to the point emitted before the seed.
        mapper.seed_cursor(105.0, 96.0);
        assert_eq!(
            mapper.map(EiInput::RelMotion { dx: 0.1, dy: 0.0 }),
            vec![LinuxRecordedEvent::MouseMove { x: 105, y: 96 }]
        );
    }

    #[test]
    fn mapper_unknown_cursor_drops_mouse_events_instead_of_anchoring_at_origin() {
        // No `Activated` cursor seed (the portal may omit
        // `cursor_position`): the absolute position is unknown, so
        // relative motion, buttons and scroll have no honest
        // coordinates to record. Anchoring them at the first
        // zone's origin (or (0, 0) with no zones) recorded clicks
        // in the screen corner that playback then reproduced.
        // Drop them — like the X11 recorder when its pointer query
        // fails — until a seed or absolute motion establishes the
        // position; scroll totals accumulated meanwhile are not
        // lost, they emit once the position is known.
        let mut mapper = EiMapper::default();
        mapper.set_zones(vec![Zone {
            x: 1920,
            y: 0,
            width: 1920,
            height: 1080,
        }]);
        assert!(mapper
            .map(EiInput::RelMotion { dx: 50.0, dy: 50.0 })
            .is_empty());
        assert!(mapper
            .map(EiInput::Button {
                button: 0x110,
                down: true
            })
            .is_empty());
        assert!(mapper
            .map(EiInput::Button {
                button: 0x110,
                down: false
            })
            .is_empty());
        assert!(mapper
            .map(EiInput::ScrollDiscrete { dx: 0, dy: 120 })
            .is_empty());
        assert!(mapper
            .map(EiInput::ScrollDelta { dx: 0.0, dy: 30.0 })
            .is_empty());
        assert_eq!(mapper.cursor(), None, "no fabricated anchor");

        // A seed establishes the position; the accumulated scroll
        // (one discrete notch + two smooth notches, all down)
        // emits at the seeded point on the next scroll step.
        mapper.seed_cursor(2000.0, 100.0);
        assert_eq!(
            mapper.map(EiInput::RelMotion {
                dx: 10.0,
                dy: -10.0
            }),
            vec![LinuxRecordedEvent::MouseMove { x: 2010, y: 90 }]
        );
        assert_eq!(
            mapper.map(EiInput::ScrollDiscrete { dx: 0, dy: 0 }),
            vec![LinuxRecordedEvent::Scroll {
                delta: -120,
                horizontal: false,
                x: 2010,
                y: 90
            }]
        );
        // The two accumulated smooth notches coalesce into one
        // event, like a multi-notch discrete step.
        assert_eq!(
            mapper.map(EiInput::ScrollDelta { dx: 0.0, dy: 0.0 }),
            vec![LinuxRecordedEvent::Scroll {
                delta: -240,
                horizontal: false,
                x: 2010,
                y: 90
            }]
        );

        // Clearing (deactivation / a seedless re-activation) drops
        // the stale anchor instead of reusing the previous
        // activation's last point.
        mapper.clear_cursor();
        assert_eq!(mapper.cursor(), None);
        assert!(mapper
            .map(EiInput::Button {
                button: 0x110,
                down: true
            })
            .is_empty());
    }

    #[test]
    fn mapper_scroll_signs_and_accumulation() {
        let mut mapper = EiMapper::default();
        mapper.set_zones(vec![Zone {
            x: 0,
            y: 0,
            width: 800,
            height: 600,
        }]);
        mapper.seed_cursor(10.0, 10.0);
        // Discrete: dy +120 (down) records WHEEL_DELTA -120.
        assert_eq!(
            mapper.map(EiInput::ScrollDiscrete { dx: 0, dy: 120 }),
            vec![LinuxRecordedEvent::Scroll {
                delta: -120,
                horizontal: false,
                x: 10,
                y: 10
            }]
        );
        assert_eq!(
            mapper.map(EiInput::ScrollDiscrete { dx: -120, dy: 0 }),
            vec![LinuxRecordedEvent::Scroll {
                delta: -120,
                horizontal: true,
                x: 10,
                y: 10
            }]
        );
        // Smooth deltas accumulate to a notch at 15 logical px.
        assert!(mapper
            .map(EiInput::ScrollDelta { dx: 0.0, dy: 7.0 })
            .is_empty());
        assert_eq!(
            mapper.map(EiInput::ScrollDelta { dx: 0.0, dy: 9.0 }),
            vec![LinuxRecordedEvent::Scroll {
                delta: -120,
                horizontal: false,
                x: 10,
                y: 10
            }]
        );
        // Remainder carries; reversing direction unwinds it first.
        assert!(mapper
            .map(EiInput::ScrollDelta { dx: 0.0, dy: -1.0 })
            .is_empty());
        assert_eq!(
            mapper.map(EiInput::ScrollDelta { dx: 0.0, dy: -15.0 }),
            vec![LinuxRecordedEvent::Scroll {
                delta: 120,
                horizontal: false,
                x: 10,
                y: 10
            }]
        );
    }

    /// High-resolution wheels report discrete steps as fractions of
    /// 120 (e.g. 60 = half a notch). Passing a fraction through to
    /// the recorder loses it — the recorded wheel delta truncates
    /// `60 / 120` to zero — so fractions must accumulate here, like
    /// smooth deltas already do, and only whole notches are emitted.
    /// Reversing direction unwinds the remainder first; a multi-notch
    /// step keeps its whole notches in one event.
    #[test]
    fn mapper_discrete_scroll_fractions_accumulate_to_notches() {
        let mut mapper = EiMapper::default();
        mapper.set_zones(vec![Zone {
            x: 0,
            y: 0,
            width: 800,
            height: 600,
        }]);
        mapper.seed_cursor(10.0, 10.0);
        let scroll = |delta: i32, horizontal: bool| LinuxRecordedEvent::Scroll {
            delta,
            horizontal,
            x: 10,
            y: 10,
        };
        // Two half-notches down make one recorded notch down.
        assert!(mapper
            .map(EiInput::ScrollDiscrete { dx: 0, dy: 60 })
            .is_empty());
        assert_eq!(
            mapper.map(EiInput::ScrollDiscrete { dx: 0, dy: 60 }),
            vec![scroll(-120, false)]
        );
        // Reversal unwinds the remainder before emitting upward.
        assert!(mapper
            .map(EiInput::ScrollDiscrete { dx: 0, dy: -30 })
            .is_empty());
        assert_eq!(
            mapper.map(EiInput::ScrollDiscrete { dx: 0, dy: -90 }),
            vec![scroll(120, false)]
        );
        // Horizontal fractions accumulate on their own axis.
        assert!(mapper
            .map(EiInput::ScrollDiscrete { dx: 40, dy: 0 })
            .is_empty());
        assert!(mapper
            .map(EiInput::ScrollDiscrete { dx: 40, dy: 0 })
            .is_empty());
        assert_eq!(
            mapper.map(EiInput::ScrollDiscrete { dx: 40, dy: 0 }),
            vec![scroll(120, true)]
        );
        // 2.5 notches in one step: whole notches emit together, the
        // half-notch remainder carries into the next step.
        assert_eq!(
            mapper.map(EiInput::ScrollDiscrete { dx: 0, dy: 300 }),
            vec![scroll(-240, false)]
        );
        assert_eq!(
            mapper.map(EiInput::ScrollDiscrete { dx: 0, dy: 60 }),
            vec![scroll(-120, false)]
        );
    }

    /// Scroll accumulated in one activation must not emit in the
    /// next: whole notches banked while the cursor was unknown,
    /// and sub-notch remainders, are previous-activation state
    /// like the cursor anchor `clear_cursor` already drops.
    /// Otherwise releasing capture (Esc) and re-activating at a
    /// new point records the old scroll there on the first step
    /// of the new activation.
    #[test]
    fn mapper_scroll_accumulation_does_not_cross_deactivation() {
        let mut mapper = EiMapper::default();
        mapper.set_zones(vec![Zone {
            x: 0,
            y: 0,
            width: 800,
            height: 600,
        }]);
        // Unknown cursor: two discrete notches and two smooth
        // notches bank up without emitting.
        assert!(mapper
            .map(EiInput::ScrollDiscrete { dx: 0, dy: 240 })
            .is_empty());
        assert!(mapper
            .map(EiInput::ScrollDelta { dx: 0.0, dy: 30.0 })
            .is_empty());
        // Deactivation, then a seeded re-activation elsewhere:
        // a zero step must not flush the previous activation's
        // scroll at the new point.
        mapper.clear_cursor();
        mapper.seed_cursor(100.0, 100.0);
        assert!(mapper
            .map(EiInput::ScrollDiscrete { dx: 0, dy: 0 })
            .is_empty());
        assert!(mapper
            .map(EiInput::ScrollDelta { dx: 0.0, dy: 0.0 })
            .is_empty());
        // A sub-notch remainder likewise must not combine with
        // the first step after a deactivation.
        assert!(mapper
            .map(EiInput::ScrollDiscrete { dx: 0, dy: 60 })
            .is_empty());
        assert!(mapper
            .map(EiInput::ScrollDelta { dx: 0.0, dy: 7.0 })
            .is_empty());
        mapper.clear_cursor();
        mapper.seed_cursor(100.0, 100.0);
        assert!(mapper
            .map(EiInput::ScrollDiscrete { dx: 0, dy: 60 })
            .is_empty());
        assert!(mapper
            .map(EiInput::ScrollDelta { dx: 0.0, dy: 8.0 })
            .is_empty());
    }

    /// A release whose press never recorded must not record
    /// either: a key/button held while the pointer crossed the
    /// barrier (press before activation), or pressed while the
    /// cursor was still unknown (press dropped), and released
    /// after some other recorded press landed in the macro as a
    /// stray up with no down to pair with — the portal
    /// counterpart of the X11 capture pairing. Same-VK keys and
    /// the side-button pair (both record as 523/524) collapse to
    /// one pair, and pairing state does not bank across a
    /// deactivation (the release may have gone to the desktop
    /// while capture was released).
    #[test]
    fn mapper_drops_releases_without_recorded_press() {
        let mut mapper = EiMapper::default();
        mapper.set_zones(vec![Zone {
            x: 0,
            y: 0,
            width: 800,
            height: 600,
        }]);
        let key = |evdev: u32, down: bool| EiInput::Key { evdev, down };
        let button = |button: u32, down: bool| EiInput::Button { button, down };
        let key_ev = |vk: i32, down: bool| vec![LinuxRecordedEvent::Key { vk, down }];
        let btn_ev = |code: MouseEventCodes| {
            vec![LinuxRecordedEvent::MouseButton {
                code,
                x: 100,
                y: 100,
            }]
        };

        // Pressed while the cursor was unknown (dropped), seed
        // lands, then released: orphan, must not record. A
        // genuine click afterwards still pairs.
        assert!(mapper.map(button(0x110, true)).is_empty());
        mapper.seed_cursor(100.0, 100.0);
        assert!(mapper.map(button(0x110, false)).is_empty());
        assert_eq!(
            mapper.map(button(0x110, true)),
            btn_ev(MouseEventCodes::LeftButtonDown)
        );
        assert_eq!(
            mapper.map(button(0x110, false)),
            btn_ev(MouseEventCodes::LeftButtonUp)
        );

        // Held before activation: only the release is seen.
        assert!(mapper.map(key(30, false)).is_empty()); // A up
        assert!(mapper.map(button(0x111, false)).is_empty()); // right up
        assert_eq!(mapper.map(key(30, true)), key_ev(0x41, true));
        assert_eq!(mapper.map(key(30, false)), key_ev(0x41, false));
        assert!(mapper.map(key(30, false)).is_empty()); // second up

        // Two evdev keys sharing one VK (Enter / KP Enter): the
        // up waits for both releases.
        assert_eq!(mapper.map(key(28, true)), key_ev(0x0D, true));
        assert_eq!(mapper.map(key(96, true)), key_ev(0x0D, true));
        assert!(mapper.map(key(28, false)).is_empty());
        assert_eq!(mapper.map(key(96, false)), key_ev(0x0D, false));

        // Side-button chord: BTN_SIDE + BTN_EXTRA both record as
        // 523/524, so the chord is one down/up pair.
        assert_eq!(
            mapper.map(button(0x113, true)),
            btn_ev(MouseEventCodes::Other(523))
        );
        assert!(mapper.map(button(0x114, true)).is_empty());
        assert!(mapper.map(button(0x113, false)).is_empty());
        assert_eq!(
            mapper.map(button(0x114, false)),
            btn_ev(MouseEventCodes::Other(524))
        );

        // Deactivation banks nothing: Enter pressed, capture
        // released (its release goes to the desktop unseen),
        // re-activation — a KP Enter pair must still emit its
        // up, and the stale Enter release must not record.
        assert_eq!(mapper.map(key(28, true)), key_ev(0x0D, true));
        mapper.clear_cursor();
        mapper.seed_cursor(100.0, 100.0);
        assert_eq!(mapper.map(key(96, true)), key_ev(0x0D, true));
        assert_eq!(mapper.map(key(96, false)), key_ev(0x0D, false));
        assert!(mapper.map(key(28, false)).is_empty());

        // Pressed while paused (the session gate drops the
        // press at delivery), released after resume: orphan.
        // Pressed before the pause and released after resume
        // still pairs, repeat presses during the pause included.
        let gate = Arc::new(AtomicBool::new(false));
        let mut mapper = EiMapper::with_accepting(Some(gate.clone()));
        mapper.set_zones(vec![Zone {
            x: 0,
            y: 0,
            width: 800,
            height: 600,
        }]);
        mapper.seed_cursor(100.0, 100.0);
        let _ = mapper.map(key(30, true)); // A down, gate-dropped
        assert!(mapper.map(button(0x110, true)).is_empty());
        gate.store(true, Ordering::SeqCst); // resume
        assert!(mapper.map(key(30, false)).is_empty());
        assert!(mapper.map(button(0x110, false)).is_empty());
        assert_eq!(mapper.map(key(42, true)), key_ev(0xA0, true)); // Shift
        gate.store(false, Ordering::SeqCst); // pause
        let _ = mapper.map(key(42, true)); // repeat, gate-dropped
        gate.store(true, Ordering::SeqCst); // resume
        assert_eq!(mapper.map(key(42, false)), key_ev(0xA0, false));
    }

    /// Smooth steps coalesce their whole notches into one event
    /// (like discrete steps) instead of one command per notch,
    /// and a non-finite or absurd step can neither wedge the
    /// capture thread in a per-notch loop nor poison the
    /// accumulator for every later step.
    #[test]
    fn mapper_smooth_scroll_coalesces_and_bounds_extreme_steps() {
        let mut mapper = EiMapper::default();
        mapper.set_zones(vec![Zone {
            x: 0,
            y: 0,
            width: 800,
            height: 600,
        }]);
        mapper.seed_cursor(10.0, 10.0);
        let scroll = |delta: i32, horizontal: bool| LinuxRecordedEvent::Scroll {
            delta,
            horizontal,
            x: 10,
            y: 10,
        };
        // Three notches down in one step: one event, delta -360.
        assert_eq!(
            mapper.map(EiInput::ScrollDelta { dx: 0.0, dy: 45.0 }),
            vec![scroll(-360, false)]
        );
        // Horizontal keeps its own sign: dx negative = left.
        assert_eq!(
            mapper.map(EiInput::ScrollDelta { dx: -45.0, dy: 0.0 }),
            vec![scroll(-360, true)]
        );
        // A huge finite step is one bounded event, and its
        // sub-notch remainder (1_000_000 % 15 = 10) still carries.
        assert_eq!(
            mapper.map(EiInput::ScrollDelta {
                dx: 0.0,
                dy: 1_000_000.0
            }),
            vec![scroll(-7_999_920, false)]
        );
        assert_eq!(
            mapper.map(EiInput::ScrollDelta { dx: 0.0, dy: 5.0 }),
            vec![scroll(-120, false)]
        );
        // NaN is dropped per axis; the next real step still
        // records instead of comparing against a poisoned total.
        assert!(mapper
            .map(EiInput::ScrollDelta {
                dx: f32::NAN,
                dy: f32::NAN
            })
            .is_empty());
        assert_eq!(
            mapper.map(EiInput::ScrollDelta { dx: 15.0, dy: -15.0 }),
            vec![scroll(120, false), scroll(120, true)]
        );
        // Infinity is dropped the same way, not looped on.
        assert!(mapper
            .map(EiInput::ScrollDelta {
                dx: f32::INFINITY,
                dy: f32::NEG_INFINITY
            })
            .is_empty());
        assert_eq!(
            mapper.map(EiInput::ScrollDelta { dx: 0.0, dy: 15.0 }),
            vec![scroll(-120, false)]
        );
        // One absurd finite step drains once at the cap.
        assert_eq!(
            mapper.map(EiInput::ScrollDelta {
                dx: 0.0,
                dy: f32::MAX
            }),
            vec![scroll(-2_147_483_640, false)]
        );
        // Finite steps accumulated while the cursor is unknown
        // can sum past f32::MAX to infinity: that drains once at
        // the cap after the seed and resets, so later steps
        // record normally instead of looping or staying poisoned.
        mapper.clear_cursor();
        assert!(mapper
            .map(EiInput::ScrollDelta {
                dx: 0.0,
                dy: f32::MAX
            })
            .is_empty());
        assert!(mapper
            .map(EiInput::ScrollDelta {
                dx: 0.0,
                dy: f32::MAX
            })
            .is_empty());
        mapper.seed_cursor(10.0, 10.0);
        assert_eq!(
            mapper.map(EiInput::ScrollDelta { dx: 0.0, dy: 0.0 }),
            vec![scroll(-2_147_483_640, false)]
        );
        assert_eq!(
            mapper.map(EiInput::ScrollDelta { dx: 0.0, dy: 15.0 }),
            vec![scroll(-120, false)]
        );
    }

    // ---- fake portal + fake EIS over a private bus --------------
    //
    // No compositor/portal exists on the CI VM, so the protocol is
    // verified against a stub implementing the documented
    // InputCapture v2 contract (CreateSession2 direct reply, Start
    // consent via Request::Response, ConnectToEIS fd, GetZones,
    // SetPointerBarriers, Enable/Disable/Release, Activated/
    // Disabled/ZonesChanged, Session.Close) with a real libei
    // server (`reis` eis side) behind the fd, so the EI handshake
    // and event mapping run over the actual wire protocol.
    // Real-compositor consent behaviour stays a DOC-20 item.
    use std::sync::atomic::AtomicUsize;

    #[derive(Clone, Default)]
    struct FakeLog(Arc<Mutex<Vec<String>>>);

    impl FakeLog {
        fn push(&self, entry: String) {
            self.0.lock().unwrap().push(entry);
        }
        fn entries(&self) -> Vec<String> {
            self.0.lock().unwrap().clone()
        }
        fn wait_for(&self, what: &str, pred: impl Fn(&[String]) -> bool) -> Vec<String> {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            loop {
                let entries = self.entries();
                if pred(&entries) {
                    return entries;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "timed out waiting for {what}; log: {entries:?}"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }

    #[derive(Clone, Copy, PartialEq)]
    enum FakeMode {
        Grant,
        Deny,
    }

    enum EisCmd {
        Key(u32, bool),
        Motion(f32, f32),
        Button(u32, bool),
        ScrollDiscrete(i32, i32),
    }

    type EisCmdTx = Arc<Mutex<Option<mpsc::Sender<EisCmd>>>>;

    fn fake_request_path(
        header: &zbus::message::Header<'_>,
        options: &HashMap<String, OwnedValue>,
    ) -> (String, String) {
        let sender = header.sender().map(|s| s.to_string()).unwrap_or_default();
        let token = options
            .get("handle_token")
            .and_then(|v| String::try_from(v.clone()).ok())
            .unwrap_or_else(|| "notoken".to_owned());
        let escaped = sender.trim_start_matches(':').replace('.', "_");
        (
            sender,
            format!("/org/freedesktop/portal/desktop/request/{escaped}/{token}"),
        )
    }

    async fn fake_respond(
        conn: &zbus::Connection,
        sender: &str,
        path: &str,
        code: u32,
        results: HashMap<String, OwnedValue>,
    ) {
        let _ = conn
            .emit_signal(
                Some(sender),
                path,
                "org.freedesktop.portal.Request",
                "Response",
                &(code, results),
            )
            .await;
    }

    struct FakeSession(FakeLog);

    #[zbus::interface(name = "org.freedesktop.portal.Session")]
    impl FakeSession {
        async fn close(
            &self,
            #[zbus(header)] header: zbus::message::Header<'_>,
            #[zbus(connection)] conn: &zbus::Connection,
        ) {
            let path = header.path().map(|p| p.to_string()).unwrap_or_default();
            self.0.push(format!("Close {path}"));
            let _ = conn
                .emit_signal(None::<&str>, path.as_str(), SESSION_IFACE, "Closed", &())
                .await;
        }
    }

    struct FakeRegistry(FakeLog);

    #[zbus::interface(name = "org.freedesktop.host.portal.Registry")]
    impl FakeRegistry {
        fn register(&self, app_id: String, _options: HashMap<String, OwnedValue>) {
            self.0.push(format!("RegistryRegister {app_id}"));
        }
    }

    struct FakeInputCapture {
        log: FakeLog,
        mode: Arc<Mutex<FakeMode>>,
        eis_cmd: EisCmdTx,
        starts: Arc<AtomicUsize>,
    }

    #[zbus::interface(name = "org.freedesktop.portal.InputCapture")]
    impl FakeInputCapture {
        #[zbus(name = "version", property)]
        fn version(&self) -> u32 {
            2
        }

        #[zbus(property)]
        fn supported_capabilities(&self) -> u32 {
            CAP_KEYBOARD | CAP_POINTER
        }

        async fn create_session2(
            &self,
            #[zbus(header)] header: zbus::message::Header<'_>,
            #[zbus(connection)] conn: &zbus::Connection,
            options: HashMap<String, OwnedValue>,
        ) -> HashMap<String, OwnedValue> {
            let sender = header.sender().map(|s| s.to_string()).unwrap_or_default();
            let session_token = options
                .get("session_handle_token")
                .and_then(|v| String::try_from(v.clone()).ok())
                .unwrap_or_else(|| "session".to_owned());
            let session = format!(
                "/org/freedesktop/portal/desktop/session/{}/{session_token}",
                sender.trim_start_matches(':').replace('.', "_")
            );
            let _ = conn
                .object_server()
                .at(session.as_str(), FakeSession(self.log.clone()))
                .await;
            self.log.push(format!("CreateSession2 {session}"));
            let mut results: HashMap<String, OwnedValue> = HashMap::new();
            results.insert(
                "session_handle".to_owned(),
                OwnedValue::try_from(Value::from(
                    OwnedObjectPath::try_from(session.as_str()).unwrap(),
                ))
                .unwrap(),
            );
            results
        }

        async fn start(
            &self,
            #[zbus(header)] header: zbus::message::Header<'_>,
            #[zbus(connection)] conn: &zbus::Connection,
            session: OwnedObjectPath,
            _parent: String,
            options: HashMap<String, OwnedValue>,
        ) -> OwnedObjectPath {
            let (sender, path) = fake_request_path(&header, &options);
            let caps = options
                .get("capabilities")
                .and_then(|v| u32::try_from(v.clone()).ok())
                .unwrap_or(0);
            let persist = options
                .get("persist_mode")
                .and_then(|v| u32::try_from(v.clone()).ok())
                .unwrap_or(0);
            let restore = if options.contains_key("restore_token") {
                "present"
            } else {
                "none"
            };
            self.log.push(format!(
                "Start {session} caps={caps} persist={persist} restore={restore}"
            ));
            if *self.mode.lock().unwrap() == FakeMode::Deny {
                fake_respond(conn, &sender, &path, 1, HashMap::new()).await;
                return OwnedObjectPath::try_from(path.as_str()).unwrap();
            }
            let n = self.starts.fetch_add(1, Ordering::SeqCst) + 1;
            let mut results: HashMap<String, OwnedValue> = HashMap::new();
            results.insert(
                "capabilities".to_owned(),
                OwnedValue::try_from(Value::from(CAP_KEYBOARD | CAP_POINTER)).unwrap(),
            );
            results.insert(
                "restore_token".to_owned(),
                OwnedValue::try_from(Value::from(format!("fake-restore-token-{n}"))).unwrap(),
            );
            fake_respond(conn, &sender, &path, 0, results).await;
            OwnedObjectPath::try_from(path.as_str()).unwrap()
        }

        #[zbus(name = "ConnectToEIS")]
        fn connect_to_eis(
            &self,
            session: OwnedObjectPath,
            _options: HashMap<String, OwnedValue>,
        ) -> OwnedFd {
            self.log.push(format!("ConnectToEIS {session}"));
            let (client, server) = UnixStream::pair().unwrap();
            let (cmd_tx, cmd_rx) = mpsc::channel::<EisCmd>();
            *self.eis_cmd.lock().unwrap() = Some(cmd_tx);
            std::thread::spawn(move || fake_eis_server(server, cmd_rx));
            OwnedFd::from(std::os::fd::OwnedFd::from(client))
        }

        async fn get_zones(
            &self,
            #[zbus(header)] header: zbus::message::Header<'_>,
            #[zbus(connection)] conn: &zbus::Connection,
            session: OwnedObjectPath,
            options: HashMap<String, OwnedValue>,
        ) -> OwnedObjectPath {
            let (sender, path) = fake_request_path(&header, &options);
            self.log.push(format!("GetZones {session}"));
            let mut results: HashMap<String, OwnedValue> = HashMap::new();
            results.insert(
                "zones".to_owned(),
                OwnedValue::try_from(Value::from(vec![(1920u32, 1080u32, 0i32, 0i32)])).unwrap(),
            );
            results.insert(
                "zone_set".to_owned(),
                OwnedValue::try_from(Value::from(7u32)).unwrap(),
            );
            fake_respond(conn, &sender, &path, 0, results).await;
            OwnedObjectPath::try_from(path.as_str()).unwrap()
        }

        async fn set_pointer_barriers(
            &self,
            #[zbus(header)] header: zbus::message::Header<'_>,
            #[zbus(connection)] conn: &zbus::Connection,
            session: OwnedObjectPath,
            options: HashMap<String, OwnedValue>,
            barriers: Vec<HashMap<String, OwnedValue>>,
            zone_set: u32,
        ) -> OwnedObjectPath {
            let (sender, path) = fake_request_path(&header, &options);
            let positions: Vec<String> = barriers
                .iter()
                .map(|b| {
                    let (x1, y1, x2, y2) = b
                        .get("position")
                        .and_then(|v| <(i32, i32, i32, i32)>::try_from(v.clone()).ok())
                        .unwrap_or_default();
                    format!("({x1},{y1},{x2},{y2})")
                })
                .collect();
            self.log.push(format!(
                "SetPointerBarriers {session} zone_set={zone_set} {}",
                positions.join(" ")
            ));
            let mut results: HashMap<String, OwnedValue> = HashMap::new();
            results.insert(
                "failed_barriers".to_owned(),
                OwnedValue::try_from(Value::from(Vec::<u32>::new())).unwrap(),
            );
            fake_respond(conn, &sender, &path, 0, results).await;
            OwnedObjectPath::try_from(path.as_str()).unwrap()
        }

        fn enable(&self, session: OwnedObjectPath, _options: HashMap<String, OwnedValue>) {
            self.log.push(format!("Enable {session}"));
        }

        fn disable(&self, session: OwnedObjectPath, _options: HashMap<String, OwnedValue>) {
            self.log.push(format!("Disable {session}"));
        }

        fn release(&self, session: OwnedObjectPath, options: HashMap<String, OwnedValue>) {
            let activation = options
                .get("activation_id")
                .and_then(|v| u32::try_from(v.clone()).ok());
            self.log
                .push(format!("Release {session} activation={activation:?}"));
        }

        /// Test-only: emit a capture signal as the compositor
        /// would.
        async fn test_emit(
            &self,
            #[zbus(connection)] conn: &zbus::Connection,
            session: String,
            member: String,
        ) {
            let session_path = OwnedObjectPath::try_from(session.as_str()).unwrap();
            let mut options: HashMap<String, OwnedValue> = HashMap::new();
            if member == "Activated" {
                options.insert(
                    "activation_id".to_owned(),
                    OwnedValue::try_from(Value::from(42u32)).unwrap(),
                );
                options.insert(
                    "cursor_position".to_owned(),
                    OwnedValue::try_from(Value::from((1919.0f64, 540.0f64))).unwrap(),
                );
                options.insert(
                    "barrier_id".to_owned(),
                    OwnedValue::try_from(Value::from(4u32)).unwrap(),
                );
            }
            let _ = conn
                .emit_signal(
                    None::<&str>,
                    PORTAL_PATH,
                    INPUT_CAPTURE_IFACE,
                    member.as_str(),
                    &(session_path, options),
                )
                .await;
        }

        /// Test-only: close the session from the compositor side
        /// (revocation).
        async fn test_revoke(&self, #[zbus(connection)] conn: &zbus::Connection, session: String) {
            let _ = conn
                .emit_signal(None::<&str>, session.as_str(), SESSION_IFACE, "Closed", &())
                .await;
        }
    }

    /// Minimal libei server: handshake, one seat, one device with
    /// keyboard/pointer/button/scroll, events on test command.
    fn fake_eis_server(stream: UnixStream, cmd_rx: mpsc::Receiver<EisCmd>) {
        use reis::event::DeviceCapability;
        use std::os::fd::AsRawFd;
        let context = reis::eis::Context::new(stream).unwrap();
        let mut handshaker = reis::handshake::EisHandshaker::new(&context, 1);
        let resp = loop {
            if !poll_readable(context.as_raw_fd()) {
                return;
            }
            if context.read().is_err() {
                return;
            }
            let mut done = None;
            while let Some(result) = context.pending_request() {
                let reis::PendingRequestResult::Request(request) = result else {
                    return;
                };
                match handshaker.handle_request(request) {
                    Ok(Some(resp)) => done = Some(resp),
                    Ok(None) => {}
                    Err(_) => return,
                }
            }
            if let Some(resp) = done {
                break resp;
            }
        };
        let mut converter = reis::request::EisRequestConverter::new(&context, resp, 1);
        let connection = converter.handle().clone();
        let _seat = connection.add_seat(
            Some("default"),
            DeviceCapability::Pointer
                | DeviceCapability::PointerAbsolute
                | DeviceCapability::Keyboard
                | DeviceCapability::Scroll
                | DeviceCapability::Button,
        );
        let _ = connection.flush();
        let mut device: Option<reis::request::Device> = None;
        loop {
            // Drain client requests (seat bind etc.).
            if poll_readable_timeout(context.as_raw_fd(), 10) {
                match context.read() {
                    Ok(_) => {}
                    Err(_) => return,
                }
                while let Some(result) = context.pending_request() {
                    let reis::PendingRequestResult::Request(request) = result else {
                        return;
                    };
                    if converter.handle_request(request).is_err() {
                        return;
                    }
                }
                while let Some(request) = converter.next_request() {
                    if let reis::request::EisRequest::Bind(bind) = request {
                        if device.is_none() {
                            let dev = bind.seat.add_device(
                                Some("fake"),
                                reis::eis::device::DeviceType::Virtual,
                                DeviceCapability::Pointer
                                    | DeviceCapability::PointerAbsolute
                                    | DeviceCapability::Keyboard
                                    | DeviceCapability::Scroll
                                    | DeviceCapability::Button,
                                |_| {},
                            );
                            dev.resumed();
                            dev.start_emulating(1);
                            device = Some(dev);
                        }
                    }
                }
                let _ = connection.flush();
            }
            match cmd_rx.try_recv() {
                Ok(cmd) => {
                    let Some(dev) = &device else { continue };
                    match cmd {
                        EisCmd::Key(code, down) => {
                            if let Some(kb) = dev.interface::<reis::eis::Keyboard>() {
                                kb.key(
                                    code,
                                    if down {
                                        reis::eis::keyboard::KeyState::Press
                                    } else {
                                        reis::eis::keyboard::KeyState::Released
                                    },
                                );
                            }
                        }
                        EisCmd::Motion(dx, dy) => {
                            if let Some(ptr) = dev.interface::<reis::eis::Pointer>() {
                                ptr.motion_relative(dx, dy);
                            }
                        }
                        EisCmd::Button(button, down) => {
                            if let Some(btn) = dev.interface::<reis::eis::Button>() {
                                btn.button(
                                    button,
                                    if down {
                                        reis::eis::button::ButtonState::Press
                                    } else {
                                        reis::eis::button::ButtonState::Released
                                    },
                                );
                            }
                        }
                        EisCmd::ScrollDiscrete(dx, dy) => {
                            if let Some(scroll) = dev.interface::<reis::eis::Scroll>() {
                                scroll.scroll_discrete(dx, dy);
                            }
                        }
                    }
                    dev.frame(1_000_000);
                    let _ = connection.flush();
                }
                Err(mpsc::TryRecvError::Disconnected) => return,
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
    }

    fn poll_readable(fd: i32) -> bool {
        poll_readable_timeout(fd, -1)
    }

    fn poll_readable_timeout(fd: i32, timeout_ms: i32) -> bool {
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        unsafe { libc::poll(&mut pfd, 1, timeout_ms) > 0 }
    }

    fn last_session(entries: &[String]) -> String {
        entries
            .iter()
            .rev()
            .find_map(|e| e.strip_prefix("CreateSession2 ").map(str::to_owned))
            .unwrap()
    }

    fn wait_state(client: &PortalInputCapture, want: PortalCaptureState) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while client.status().state != want {
            assert!(
                std::time::Instant::now() < deadline,
                "state {:?} != {want:?}; status {:?}",
                client.status().state,
                client.status()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn portal_input_capture_against_fake_portal() {
        use std::io::{BufRead, BufReader};
        // Private session bus; skip (not fail) where dbus-daemon is
        // unavailable — the unit tests above still cover mapping.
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
        struct DaemonGuard(std::process::Child);
        impl Drop for DaemonGuard {
            fn drop(&mut self) {
                let _ = self.0.kill();
            }
        }
        let mut lines = BufReader::new(daemon.stdout.take().unwrap()).lines();
        let Some(Ok(address)) = lines.next() else {
            let _ = daemon.kill();
            return;
        };
        let _daemon = DaemonGuard(daemon);

        let log = FakeLog::default();
        let mode = Arc::new(Mutex::new(FakeMode::Grant));
        let eis_cmd: EisCmdTx = Arc::new(Mutex::new(None));
        let server = zbus::blocking::connection::Builder::address(address.as_str())
            .unwrap()
            .name(PORTAL_DEST)
            .unwrap()
            .serve_at(
                PORTAL_PATH,
                FakeInputCapture {
                    log: log.clone(),
                    mode: mode.clone(),
                    eis_cmd: eis_cmd.clone(),
                    starts: Arc::new(AtomicUsize::new(0)),
                },
            )
            .unwrap()
            .serve_at(PORTAL_PATH, FakeRegistry(log.clone()))
            .unwrap()
            .build()
            .unwrap();
        let emitter = zbus::blocking::connection::Builder::address(address.as_str())
            .unwrap()
            .build()
            .unwrap();
        let emit = |session: &str, member: &str| {
            emitter
                .call_method(
                    Some(PORTAL_DEST),
                    PORTAL_PATH,
                    Some(INPUT_CAPTURE_IFACE),
                    "TestEmit",
                    &(session, member),
                )
                .unwrap();
        };

        let token_dir = std::env::temp_dir().join(format!(
            "openrecorder-inputcapture-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&token_dir);
        let token_path = token_dir.join("token");

        let recorded: Arc<Mutex<Vec<LinuxRecordedEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let handler: Handler = {
            let recorded = recorded.clone();
            Arc::new(move |ev, _event_ms| recorded.lock().unwrap().push(ev))
        };

        // Phase A: grant — full v2 lifecycle in spec order.
        let mut client = PortalInputCapture::start_inner(
            handler.clone(),
            None,
            Some(address.clone()),
            Some(token_path.clone()),
            Duration::from_secs(30),
        )
        .unwrap();
        let entries = log.entries();
        assert_eq!(
            entries[0], "RegistryRegister OpenMacroRecorder",
            "{entries:?}"
        );
        let session_a = last_session(&entries);
        let kinds: Vec<&str> = entries
            .iter()
            .map(|e| e.split(' ').next().unwrap())
            .collect();
        assert_eq!(
            kinds,
            vec![
                "RegistryRegister",
                "CreateSession2",
                "Start",
                "ConnectToEIS",
                "GetZones",
                "SetPointerBarriers",
                "Enable"
            ],
            "{entries:?}"
        );
        assert!(
            entries
                .iter()
                .any(|e| e.contains("caps=3 persist=2 restore=none")),
            "{entries:?}"
        );
        assert!(
            entries.iter().any(|e| e.contains(
                "zone_set=7 (0,0,1919,0) (0,1080,1919,1080) (0,0,0,1079) (1920,0,1920,1079)"
            )),
            "{entries:?}"
        );
        // The fake portal logs Enable before the client thread has
        // necessarily flipped its state — wait, don't race it.
        wait_state(&client, PortalCaptureState::Enabled);
        assert_eq!(client.status().capabilities, CAP_KEYBOARD | CAP_POINTER);
        // Restore token persisted 0600.
        assert_eq!(
            std::fs::read_to_string(&token_path).unwrap(),
            "fake-restore-token-1"
        );
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&token_path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        // Activation seeds the synthetic cursor; EIS events map
        // onto the recorded stream.
        emit(&session_a, "Activated");
        wait_state(&client, PortalCaptureState::Active);
        let cmd = eis_cmd.lock().unwrap().clone().unwrap();
        // Wait for the fake device to exist (seat bind round-trip).
        std::thread::sleep(Duration::from_millis(200));
        cmd.send(EisCmd::Key(30, true)).unwrap(); // KEY_A down
        cmd.send(EisCmd::Key(30, false)).unwrap();
        cmd.send(EisCmd::Motion(-100.0, 10.0)).unwrap();
        cmd.send(EisCmd::Button(0x110, true)).unwrap();
        cmd.send(EisCmd::ScrollDiscrete(0, 120)).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while recorded.lock().unwrap().len() < 5 {
            assert!(
                std::time::Instant::now() < deadline,
                "recorded: {:?}",
                recorded.lock().unwrap()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            *recorded.lock().unwrap(),
            vec![
                LinuxRecordedEvent::Key {
                    vk: 0x41,
                    down: true
                },
                LinuxRecordedEvent::Key {
                    vk: 0x41,
                    down: false
                },
                LinuxRecordedEvent::MouseMove { x: 1819, y: 550 },
                LinuxRecordedEvent::MouseButton {
                    code: MouseEventCodes::LeftButtonDown,
                    x: 1819,
                    y: 550
                },
                LinuxRecordedEvent::Scroll {
                    delta: -120,
                    horizontal: false,
                    x: 1819,
                    y: 550
                },
            ]
        );

        // ZonesChanged re-installs barriers and re-enables.
        emit(&session_a, "ZonesChanged");
        log.wait_for("barrier reinstall", |e| {
            e.iter().filter(|x| x.starts_with("Enable")).count() == 2
        });

        // Stop while active: Release(activation) + Disable + Close.
        client.stop();
        let entries = log.wait_for("teardown", |e| {
            e.iter().any(|x| *x == format!("Close {session_a}"))
        });
        assert!(
            entries
                .iter()
                .any(|e| *e == format!("Release {session_a} activation=Some(42)")),
            "{entries:?}"
        );
        assert!(
            entries.iter().any(|e| *e == format!("Disable {session_a}")),
            "{entries:?}"
        );
        assert_eq!(client.status().state, PortalCaptureState::Idle);
        drop(client);

        // Phase B: consent denied — start fails honestly, the
        // half-created session is closed, nothing is enabled.
        *mode.lock().unwrap() = FakeMode::Deny;
        let enables_before = log
            .entries()
            .iter()
            .filter(|e| e.starts_with("Enable"))
            .count();
        let err = PortalInputCapture::start_inner(
            handler.clone(),
            None,
            Some(address.clone()),
            Some(token_path.clone()),
            Duration::from_secs(30),
        )
        .err()
        .unwrap();
        assert!(err.contains("cancelled"), "{err}");
        let entries = log.entries();
        let session_b = last_session(&entries);
        assert!(
            entries.iter().any(|e| *e == format!("Close {session_b}")),
            "{entries:?}"
        );
        assert_eq!(
            entries.iter().filter(|e| e.starts_with("Enable")).count(),
            enables_before
        );

        // Phase C: grant again, presenting the saved restore
        // token; then Disabled, then revocation — neither is
        // answered with a fresh consent pop.
        *mode.lock().unwrap() = FakeMode::Grant;
        let mut client = PortalInputCapture::start_inner(
            handler,
            None,
            Some(address.clone()),
            Some(token_path.clone()),
            Duration::from_secs(30),
        )
        .unwrap();
        let entries = log.entries();
        assert!(
            entries
                .iter()
                .any(|e| e.contains("caps=3 persist=2 restore=present")),
            "{entries:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&token_path).unwrap(),
            "fake-restore-token-2"
        );
        let session_c = last_session(&entries);
        let starts_before = entries.iter().filter(|e| e.starts_with("Start")).count();
        emit(&session_c, "Disabled");
        wait_state(&client, PortalCaptureState::Disabled);
        emitter
            .call_method(
                Some(PORTAL_DEST),
                PORTAL_PATH,
                Some(INPUT_CAPTURE_IFACE),
                "TestRevoke",
                &(session_c.as_str(),),
            )
            .unwrap();
        wait_state(&client, PortalCaptureState::Revoked);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(
            log.entries()
                .iter()
                .filter(|e| e.starts_with("Start"))
                .count(),
            starts_before,
            "revocation must not re-pop consent"
        );
        client.stop();

        let _ = std::fs::remove_dir_all(&token_dir);
        drop(server);
    }
}
