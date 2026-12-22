//! Global hotkeys on native Wayland through the xdg-desktop-portal
//! GlobalShortcuts interface (ENG-10 Wayland-native slice 2).
//!
//! A Wayland compositor gives clients no `XGrabKey` equivalent; the
//! sanctioned path is the portal: the app creates a session, binds a
//! set of shortcuts with a user-readable description and a
//! *preferred* trigger, the compositor may show a consent/configure
//! dialog and may bind a different trigger than preferred, and
//! `Activated` signals arrive on the session bus. Trigger syntax is
//! the XDG shortcuts specification: modifiers `CTRL`/`ALT`/`SHIFT`/
//! `LOGO` plus an xkb keysym name, joined by `+` (e.g.
//! `CTRL+ALT+F9`, `SHIFT+a`).
//!
//! The portal model clashes with the synchronous
//! `PlatformHost::try_register_hotkey` contract in two ways, and this
//! module is explicit about both instead of faking the X11
//! semantics:
//!
//! * Binding is asynchronous and can involve a consent dialog, so
//!   registration cannot report the compositor's verdict
//!   synchronously. [`PortalHotkeyClient::register`] returns `true`
//!   when the chord is representable, not already registered, and
//!   queued for binding — the same optimistic contract the X11
//!   backend already uses for registration from inside a hotkey
//!   callback. The actual outcome is never silent: bound shortcuts
//!   are logged with the trigger the compositor really bound
//!   (`trigger_description`), refusals/denials/failures warn on
//!   stderr, and [`PortalHotkeyClient::status`] exposes the bound
//!   set plus the last error. Unrepresentable chords and duplicates
//!   still fail synchronously, like `RegisterHotKey`.
//! * `BindShortcuts` may be called only once per session, while the
//!   app registers/unregisters chords dynamically (main hotkeys,
//!   modal suspend/resume, recording/playback chords, launcher
//!   entries). The manager thread therefore owns a desired set and
//!   reconciles it by closing the old session and binding the whole
//!   set in a fresh one, debounced so registration bursts (startup,
//!   suspend+resume) collapse into a single bind. Unregistration
//!   gates dispatch immediately, before the portal-side rebind
//!   lands, so a chord unregistered for a modal dialog cannot fire
//!   into it during the debounce window. There is no restore token
//!   for GlobalShortcuts; persistence is the compositor's business
//!   (GNOME/KDE remember approvals per app), helped by a best-effort
//!   `org.freedesktop.host.portal.Registry.Register` app-id claim on
//!   portals that support it.
//!
//! If the compositor closes the session (user revokes the
//! shortcuts), that is respected: a warning is logged and nothing
//! rebinds — re-popping a consent dialog against a revocation would
//! be hostile — until the next registration change. A portal with
//! no GlobalShortcuts implementation (wlroots compositors ship
//! none) fails the bind with the D-Bus error in the warning; the
//! app keeps running without global hotkeys, never crashing and
//! never pretending they work.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use zbus::blocking::{Connection, MessageIterator};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};
use zbus::MatchRule;

use super::linux_wayland::{handle_token, portal_request, PortalResult, PORTAL_DEST, PORTAL_PATH};
use crate::primitives::{canonical_hotkey_vk, HotkeyModifiers};

const GLOBAL_SHORTCUTS_IFACE: &str = "org.freedesktop.portal.GlobalShortcuts";
const SESSION_IFACE: &str = "org.freedesktop.portal.Session";
pub(crate) const REGISTRY_IFACE: &str = "org.freedesktop.host.portal.Registry";
/// Desktop-file basename (without `.desktop`) claimed via
/// `Registry.Register` so compositors can persist portal
/// approvals for this app across sessions.
pub(crate) const APP_ID: &str = "OpenMacroRecorder";

/// Quiet period after the last registration change before the
/// desired set is (re)bound, so bursts collapse into one
/// `BindShortcuts`. Capped by [`REBIND_MAX_WAIT`] under a steady
/// stream of changes.
const REBIND_DEBOUNCE: Duration = Duration::from_millis(200);
const REBIND_MAX_WAIT: Duration = Duration::from_secs(2);

/// Snapshot of what the portal actually bound, for honest status
/// reporting: `(shortcut id, trigger description)` pairs as the
/// compositor described them, plus the last bind failure.
#[derive(Clone, Debug, Default)]
pub struct PortalHotkeyStatus {
    pub bound: Vec<(String, String)>,
    pub last_error: Option<String>,
}

enum Msg {
    Register {
        vk: i32,
        mods: HotkeyModifiers,
        callback: Box<dyn FnMut() + Send>,
    },
    Unregister {
        vk: i32,
        mods: HotkeyModifiers,
    },
    UnregisterAll,
    // Signal messages carry the connection generation that
    // received them: after a failed bind the manager reconnects,
    // and the old connection's listener threads (kept alive by
    // their iterators) must not forward duplicates.
    Activated {
        generation: u64,
        session: String,
        id: String,
    },
    /// Forwarded only so the press-only semantics are explicit
    /// (and testable); carries no payload the manager needs.
    Deactivated,
    ShortcutsChanged {
        generation: u64,
        session: String,
        shortcuts: Vec<(String, String)>,
    },
    SessionClosed {
        generation: u64,
        path: String,
    },
}

/// Handle to the portal hotkey manager thread. Cheap to call from
/// any thread, including from inside a hotkey callback (operations
/// are queued; nothing blocks on the portal).
pub struct PortalHotkeyClient {
    tx: mpsc::Sender<Msg>,
    /// Mirror of the desired set for synchronous duplicate
    /// detection; the manager thread owns the callbacks.
    desired: Mutex<HashSet<(i32, i32)>>,
    // Read via `status()`; no production caller yet (the verdict
    // is also logged), kept as the queryable-state surface.
    #[allow(dead_code)]
    status: Arc<Mutex<PortalHotkeyStatus>>,
}

impl PortalHotkeyClient {
    /// Spawn the manager thread. No bus connection or consent dialog
    /// happens here — that waits for the first non-empty desired
    /// set. `None` only if the thread cannot be spawned.
    pub fn spawn() -> Option<Self> {
        Self::spawn_inner(None, REBIND_DEBOUNCE)
    }

    fn spawn_inner(address: Option<String>, debounce: Duration) -> Option<Self> {
        let (tx, rx) = mpsc::channel::<Msg>();
        let status = Arc::new(Mutex::new(PortalHotkeyStatus::default()));
        let manager = Manager {
            rx,
            tx: tx.clone(),
            address,
            debounce,
            status: status.clone(),
            conn: None,
            conn_generation: 0,
            desired: BTreeMap::new(),
            bound: None,
            attempted: None,
        };
        let join = std::thread::Builder::new()
            .name("LinuxPortalHotkeys".into())
            .spawn(move || manager.run())
            .ok()?;
        // Detached like the X11 hotkey pump: lives for the host's
        // lifetime; the session dies with the bus connection when
        // the process exits.
        std::mem::forget(join);
        Some(Self {
            tx,
            desired: Mutex::new(HashSet::new()),
            status,
        })
    }

    /// Queue a chord for portal binding. `false` synchronously for
    /// a duplicate or a chord with no xkb keysym name (mirroring
    /// `RegisterHotKey` failure); `true` means accepted and queued
    /// — the compositor's verdict arrives asynchronously and is
    /// logged / reflected in [`Self::status`], never swallowed.
    pub fn register(
        &self,
        vk: i32,
        mods: HotkeyModifiers,
        callback: Box<dyn FnMut() + Send>,
    ) -> bool {
        // Stray stored modifier bits arm identically to the
        // canonical chord on every backend; bookkeeping must
        // use that form or duplicates slip past the check.
        let mods = mods.canonical();
        if chord_trigger(vk, mods).is_none() {
            warn_unrepresentable_once(vk, mods);
            return false;
        }
        {
            let mut desired = self.desired.lock().unwrap_or_else(|e| e.into_inner());
            // Alias VK spellings name the same trigger key: key the
            // desired set by the effective chord so the second
            // spelling fails as a duplicate instead of binding twice.
            if !desired.insert((canonical_hotkey_vk(vk), mods.0)) {
                return false; // already ours — RegisterHotKey fails the same way
            }
        }
        if self.tx.send(Msg::Register { vk, mods, callback }).is_err() {
            self.desired
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&(canonical_hotkey_vk(vk), mods.0));
            return false;
        }
        true
    }

    pub fn unregister(&self, vk: i32, mods: HotkeyModifiers) {
        let mods = mods.canonical();
        let removed = self
            .desired
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&(canonical_hotkey_vk(vk), mods.0));
        if removed {
            let _ = self.tx.send(Msg::Unregister { vk, mods });
        }
    }

    pub fn unregister_all(&self) {
        self.desired
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        let _ = self.tx.send(Msg::UnregisterAll);
    }

    #[allow(dead_code)]
    pub fn status(&self) -> PortalHotkeyStatus {
        self.status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

struct Entry {
    vk: i32,
    mods: HotkeyModifiers,
    trigger: String,
    description: String,
    callback: Box<dyn FnMut() + Send>,
}

struct BoundSession {
    path: String,
    /// Ids the portal actually bound (a subset of what was asked
    /// for when the user/compositor refused some).
    ids: HashSet<String>,
}

struct Manager {
    rx: mpsc::Receiver<Msg>,
    /// Clone for the signal-listener threads.
    tx: mpsc::Sender<Msg>,
    /// Session-bus address override (fake-portal test); `None` =
    /// the real session bus.
    address: Option<String>,
    debounce: Duration,
    status: Arc<Mutex<PortalHotkeyStatus>>,
    conn: Option<Connection>,
    conn_generation: u64,
    /// Desired set by shortcut id; `BTreeMap` keeps the
    /// `BindShortcuts` payload order deterministic.
    desired: BTreeMap<String, Entry>,
    bound: Option<BoundSession>,
    /// Id set of the last bind attempt that produced a session.
    /// While the desired set equals it, reconciling is a no-op —
    /// including ids the portal refused, which stay refused until
    /// the set changes instead of re-popping a dialog per op.
    attempted: Option<HashSet<String>>,
}

fn shortcut_id(vk: i32, mods: HotkeyModifiers) -> String {
    // Effective chord identity: an alias spelling unregisters (and
    // dedupes against) the registration made under either spelling.
    format!("vk{}_mods{}", canonical_hotkey_vk(vk), mods.0)
}

impl Manager {
    fn run(mut self) {
        let mut dirty_since: Option<Instant> = None;
        loop {
            let msg = match dirty_since {
                None => match self.rx.recv() {
                    Ok(msg) => Some(msg),
                    Err(_) => return, // client dropped; session dies with the connection
                },
                Some(since) => {
                    let wait = self
                        .debounce
                        .min(REBIND_MAX_WAIT.saturating_sub(since.elapsed()));
                    match self.rx.recv_timeout(wait) {
                        Ok(msg) => Some(msg),
                        Err(mpsc::RecvTimeoutError::Timeout) => None,
                        Err(mpsc::RecvTimeoutError::Disconnected) => return,
                    }
                }
            };
            match msg {
                Some(msg) => {
                    if self.handle(msg) && dirty_since.is_none() {
                        dirty_since = Some(Instant::now());
                    }
                }
                None => {
                    dirty_since = None;
                    self.reconcile();
                }
            }
        }
    }

    /// Returns `true` when the desired set changed and a rebind is
    /// due after the debounce.
    fn handle(&mut self, msg: Msg) -> bool {
        match msg {
            Msg::Register { vk, mods, callback } => {
                let Some(trigger) = chord_trigger(vk, mods) else {
                    return false; // filtered synchronously in register()
                };
                let description = chord_description(vk, mods);
                self.desired.insert(
                    shortcut_id(vk, mods),
                    Entry {
                        vk,
                        mods,
                        trigger,
                        description,
                        callback,
                    },
                );
                true
            }
            Msg::Unregister { vk, mods } => self.desired.remove(&shortcut_id(vk, mods)).is_some(),
            Msg::UnregisterAll => {
                let changed = !self.desired.is_empty();
                self.desired.clear();
                changed
            }
            Msg::Activated {
                generation,
                session,
                id,
            } => {
                if generation != self.conn_generation {
                    return false;
                }
                // Dispatch only for the live session, an id the
                // portal actually bound, and a chord still desired
                // (unregistration gates immediately, ahead of the
                // debounced portal-side rebind).
                let live = self
                    .bound
                    .as_ref()
                    .is_some_and(|b| b.path == session && b.ids.contains(&id));
                if live {
                    if let Some(entry) = self.desired.get_mut(&id) {
                        let cb = &mut entry.callback;
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cb()));
                    }
                }
                false
            }
            Msg::Deactivated => {
                // Press-only semantics, like WM_HOTKEY / XGrabKey
                // KeyPress; key release is not an action trigger.
                false
            }
            Msg::ShortcutsChanged {
                generation,
                session,
                shortcuts,
            } => {
                if generation != self.conn_generation {
                    return false;
                }
                if self.bound.as_ref().is_some_and(|b| b.path == session) {
                    for (id, trigger) in &shortcuts {
                        crate::err_line!(
                            "openrecorder: {}",
                            crate::host::bounded_warning_line(&format!(
                                "global hotkey {id} now bound as \"{trigger}\" \
                                 (changed in the desktop's shortcut settings)"
                            ))
                        );
                    }
                    self.set_status_bound(shortcuts);
                }
                false
            }
            Msg::SessionClosed { generation, path } => {
                if generation != self.conn_generation {
                    return false;
                }
                if self.bound.as_ref().is_some_and(|b| b.path == path) {
                    // The compositor/user closed our session. Our
                    // own Close during reconcile lands here too,
                    // but by then `bound` has moved on, so a match
                    // means an external revocation: respect it and
                    // stay unbound until the next registration
                    // change instead of re-popping consent.
                    self.bound = None;
                    self.attempted = None;
                    self.set_status(Vec::new(), None);
                    super::linux::warn_pending_once(
                        "portal-hotkeys-session-closed",
                        "openrecorder: warning: the desktop closed the global-shortcut \
                         session — hotkeys are inactive until the next hotkey change; \
                         check the desktop's shortcut settings if this was not intended",
                    );
                }
                false
            }
        }
    }

    fn set_status(&self, bound: Vec<(String, String)>, last_error: Option<String>) {
        let mut status = self.status.lock().unwrap_or_else(|e| e.into_inner());
        status.bound = bound;
        status.last_error = last_error;
    }

    fn set_status_bound(&self, bound: Vec<(String, String)>) {
        self.status.lock().unwrap_or_else(|e| e.into_inner()).bound = bound;
    }

    /// Bring the portal session in line with the desired set:
    /// close the old session, bind the whole set in a fresh one
    /// (`BindShortcuts` is once-per-session). Failures warn with
    /// the portal's own error and leave the desired set intact, so
    /// the next registration change retries.
    fn reconcile(&mut self) {
        let desired_ids: HashSet<String> = self.desired.keys().cloned().collect();
        if self.bound.is_some() && self.attempted.as_ref() == Some(&desired_ids) {
            return;
        }
        if desired_ids.is_empty() {
            self.close_bound_session();
            self.attempted = None;
            self.set_status(Vec::new(), None);
            return;
        }
        // A fresh session per set change: close the old one first
        // so its chords are released before the new bind asks for
        // (possibly) the same triggers.
        self.close_bound_session();
        match self.bind() {
            Ok((path, bound)) => {
                self.attempted = Some(desired_ids);
                self.bound = Some(BoundSession {
                    path,
                    ids: bound.iter().map(|(id, _)| id.clone()).collect(),
                });
                self.set_status(bound, None);
            }
            Err(e) => {
                self.attempted = None;
                // Drop the connection so the next attempt starts
                // clean (portal restarted, bus hiccup). The signal
                // listener threads of the old connection linger
                // until it closes, but their messages carry stale
                // session paths and are filtered out in `handle`.
                self.conn = None;
                self.set_status(Vec::new(), Some(e.clone()));
                crate::err_line!(
                    "openrecorder: warning: {}",
                    crate::host::bounded_warning_line(&format!(
                        "Wayland global hotkeys unavailable ({e}) — hotkeys will \
                         not fire in this session; enable XWayland or use an X11 \
                         session, or check that the desktop provides the \
                         GlobalShortcuts portal"
                    ))
                );
            }
        }
    }

    fn close_bound_session(&mut self) {
        if let Some(bound) = self.bound.take() {
            if let Some(conn) = &self.conn {
                let _ = conn.call_method(
                    Some(PORTAL_DEST),
                    bound.path.as_str(),
                    Some(SESSION_IFACE),
                    "Close",
                    &(),
                );
            }
        }
    }

    fn connection(&mut self) -> PortalResult<&Connection> {
        if self.conn.is_none() {
            let conn = match &self.address {
                Some(address) => zbus::blocking::connection::Builder::address(address.as_str())
                    .and_then(|b| b.build())
                    .map_err(|e| format!("session bus unavailable: {e}"))?,
                None => {
                    Connection::session().map_err(|e| format!("session bus unavailable: {e}"))?
                }
            };
            // Best-effort app-id claim (portal >= 1.19) so the
            // compositor can persist shortcut approvals for this
            // app; older portals error and identify us their own
            // way. Must precede other portal requests on this
            // connection, hence here at connect time.
            let options: HashMap<&str, Value<'_>> = HashMap::new();
            let _ = conn.call_method(
                Some(PORTAL_DEST),
                PORTAL_PATH,
                Some(REGISTRY_IFACE),
                "Register",
                &(APP_ID, options),
            );
            self.conn_generation += 1;
            spawn_signal_listeners(&conn, self.tx.clone(), self.conn_generation);
            self.conn = Some(conn);
        }
        Ok(self.conn.as_ref().unwrap())
    }

    /// Create a session and bind the whole desired set. Returns
    /// the session path and the `(id, trigger_description)` pairs
    /// the portal actually bound.
    fn bind(&mut self) -> PortalResult<(String, Vec<(String, String)>)> {
        let conn = self.connection()?.clone();
        let shortcuts: Vec<(String, HashMap<&str, Value<'_>>)> = self
            .desired
            .iter()
            .map(|(id, entry)| {
                let mut info: HashMap<&str, Value<'_>> = HashMap::new();
                info.insert("description", Value::from(entry.description.as_str()));
                info.insert("preferred_trigger", Value::from(entry.trigger.as_str()));
                (id.clone(), info)
            })
            .collect();

        let token = handle_token("hotkeys_create");
        let session_token = handle_token("hotkeys_session");
        let mut options: HashMap<&str, Value<'_>> = HashMap::new();
        options.insert("handle_token", Value::from(token.as_str()));
        options.insert("session_handle_token", Value::from(session_token.as_str()));
        let results = portal_request(
            &conn,
            &token,
            GLOBAL_SHORTCUTS_IFACE,
            "CreateSession",
            &(options,),
            Duration::from_secs(30),
        )?;
        // `session_handle` is documented as erroneously typed `s`;
        // accept an object path too for portals that fixed it.
        let session = results
            .get("session_handle")
            .and_then(|v| {
                String::try_from(v.clone()).ok().or_else(|| {
                    OwnedObjectPath::try_from(v.clone())
                        .ok()
                        .map(|p| p.to_string())
                })
            })
            .ok_or("portal CreateSession response carried no session_handle")?;
        let session_path = OwnedObjectPath::try_from(session.as_str())
            .map_err(|e| format!("portal returned an invalid session_handle: {e}"))?;

        // BindShortcuts: the consent/configure dialog. Generous
        // timeout like RemoteDesktop Start — the user may need to
        // read it; a hung portal still must not wedge hotkeys
        // forever.
        let token = handle_token("hotkeys_bind");
        let mut options: HashMap<&str, Value<'_>> = HashMap::new();
        options.insert("handle_token", Value::from(token.as_str()));
        let results = portal_request(
            &conn,
            &token,
            GLOBAL_SHORTCUTS_IFACE,
            "BindShortcuts",
            &(session_path, shortcuts, "", options),
            Duration::from_secs(300),
        )?;

        let bound = parse_bound_shortcuts(&results);
        let bound_ids: HashSet<&str> = bound.iter().map(|(id, _)| id.as_str()).collect();
        let mut any_bound = false;
        let mut any_unbound = false;
        for entry in self.desired.values() {
            let id = shortcut_id(entry.vk, entry.mods);
            if bound_ids.contains(id.as_str()) {
                any_bound = true;
                let trigger = bound
                    .iter()
                    .find(|(bid, _)| *bid == id)
                    .map(|(_, t)| t.as_str())
                    .unwrap_or("");
                crate::err_line!(
                    "openrecorder: {}",
                    crate::host::bounded_warning_line(&format!(
                        "global hotkey {} bound via the desktop portal as \"{trigger}\"",
                        entry.description
                    ))
                );
            } else {
                any_unbound = true;
                super::linux::warn_pending_once(
                    "portal-hotkey-not-bound",
                    &format!(
                        "openrecorder: warning: the desktop did not bind global hotkey {} \
                         (preferred trigger {}) — it will not fire; assign it in the \
                         desktop's shortcut settings or choose a different chord",
                        entry.description, entry.trigger
                    ),
                );
            }
        }
        // Recovery re-arms: a bound session forgets the
        // session-closed latch, and every desired chord bound
        // forgets the not-bound latch, so a later revocation /
        // refusal warns again instead of staying silent for the
        // process's lifetime.
        if any_bound {
            super::linux::forget_pending_warning_key("portal-hotkeys-session-closed");
        }
        if any_bound && !any_unbound {
            super::linux::forget_pending_warning_key("portal-hotkey-not-bound");
        }
        Ok((session, bound))
    }
}

/// Parse the `shortcuts` result of `BindShortcuts` /
/// `ShortcutsChanged`: `a(sa{sv})` with `trigger_description`.
fn parse_bound_shortcuts(results: &HashMap<String, OwnedValue>) -> Vec<(String, String)> {
    let Some(value) = results.get("shortcuts") else {
        return Vec::new();
    };
    parse_shortcut_list(value)
}

fn parse_shortcut_list(value: &OwnedValue) -> Vec<(String, String)> {
    let Ok(entries) = Vec::<(String, HashMap<String, OwnedValue>)>::try_from(value.clone()) else {
        return Vec::new();
    };
    entries
        .into_iter()
        .map(|(id, info)| {
            let trigger = info
                .get("trigger_description")
                .and_then(|v| String::try_from(v.clone()).ok())
                .unwrap_or_default();
            (id, trigger)
        })
        .collect()
}

/// Forward portal signals into the manager channel. Two listener
/// threads for the life of the connection: GlobalShortcuts signals
/// on the portal object, and `Session.Closed` under the session
/// path namespace (the session path changes per bind).
fn spawn_signal_listeners(conn: &Connection, tx: mpsc::Sender<Msg>, generation: u64) {
    if let Ok(rule) = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface(GLOBAL_SHORTCUTS_IFACE)
        .and_then(|b| b.path(PORTAL_PATH))
        .map(|b| b.build())
    {
        if let Ok(iter) = MessageIterator::for_match_rule(rule, conn, Some(16)) {
            let tx = tx.clone();
            std::thread::spawn(move || {
                for msg in iter {
                    let Ok(msg) = msg else { break };
                    let header = msg.header();
                    let Some(member) = header.member().map(|m| m.to_string()) else {
                        continue;
                    };
                    let forwarded = match member.as_str() {
                        "Activated" | "Deactivated" => msg
                            .body()
                            .deserialize::<(
                                OwnedObjectPath,
                                String,
                                u64,
                                HashMap<String, OwnedValue>,
                            )>()
                            .ok()
                            .map(|(session, id, _, _)| {
                                if member == "Activated" {
                                    Msg::Activated {
                                        generation,
                                        session: session.to_string(),
                                        id,
                                    }
                                } else {
                                    let _ = (session, id);
                                    Msg::Deactivated
                                }
                            }),
                        "ShortcutsChanged" => msg
                            .body()
                            .deserialize::<(OwnedObjectPath, OwnedValue)>()
                            .ok()
                            .map(|(session, shortcuts)| Msg::ShortcutsChanged {
                                generation,
                                session: session.to_string(),
                                shortcuts: parse_shortcut_list(&shortcuts),
                            }),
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
                        if tx.send(Msg::SessionClosed { generation, path }).is_err() {
                            break;
                        }
                    }
                }
            });
        }
    }
}

fn warn_unrepresentable_once(vk: i32, mods: HotkeyModifiers) {
    // Per chord, not one shared Once: the first unrepresentable
    // chord used to swallow every other one for the process.
    super::linux::warn_pending_once(
        "portal-hotkey-unrepresentable",
        &format!(
            "openrecorder: warning: hotkey vk={vk} mods={} has no xkb keysym name and \
             cannot be bound through the GlobalShortcuts portal",
            mods.0
        ),
    );
}

/// Windows VK -> xkb keysym name, aligned with the X11 backend's
/// `vk_to_keysym` coverage. Letters are lowercase (the unshifted
/// keysym; `SHIFT+a` is how the shortcuts spec spells Shift+A).
fn vk_to_xkb_name(vk: i32) -> Option<String> {
    Some(match vk {
        0x41..=0x5A => char::from(b'a' + (vk - 0x41) as u8).to_string(),
        0x30..=0x39 => char::from(b'0' + (vk - 0x30) as u8).to_string(),
        0x20 => "space".into(),
        0xBA => "semicolon".into(),
        0xBB => "equal".into(),
        0xBC => "comma".into(),
        0xBD => "minus".into(),
        0xBE => "period".into(),
        0xBF => "slash".into(),
        0xC0 => "grave".into(),
        0xDB => "bracketleft".into(),
        0xDC => "backslash".into(),
        0xDD => "bracketright".into(),
        0xDE => "apostrophe".into(),
        0x08 => "BackSpace".into(),
        0x09 => "Tab".into(),
        0x0D => "Return".into(),
        0x1B => "Escape".into(),
        0x2E => "Delete".into(),
        0x2D => "Insert".into(),
        0x24 => "Home".into(),
        0x23 => "End".into(),
        0x21 => "Prior".into(),
        0x22 => "Next".into(),
        0x25 => "Left".into(),
        0x26 => "Up".into(),
        0x27 => "Right".into(),
        0x28 => "Down".into(),
        0x29 => "Select".into(),
        0x2A => "Print".into(),
        0x2B => "Execute".into(),
        0x2C => "Print".into(),
        0x2F => "Help".into(),
        0x13 => "Pause".into(),
        0x91 => "Scroll_Lock".into(),
        0x90 => "Num_Lock".into(),
        0x14 => "Caps_Lock".into(),
        0x10 | 0xA0 => "Shift_L".into(),
        0xA1 => "Shift_R".into(),
        0x11 | 0xA2 => "Control_L".into(),
        0xA3 => "Control_R".into(),
        0x12 | 0xA4 => "Alt_L".into(),
        0xA5 => "Alt_R".into(),
        0x5B => "Super_L".into(),
        0x5C => "Super_R".into(),
        0x5D => "Menu".into(),
        0x70..=0x87 => format!("F{}", vk - 0x70 + 1),
        0x60..=0x69 => format!("KP_{}", vk - 0x60),
        0x6A => "KP_Multiply".into(),
        0x6B => "KP_Add".into(),
        0x6D => "KP_Subtract".into(),
        0x6E => "KP_Decimal".into(),
        0x6F => "KP_Divide".into(),
        0x0C => "Clear".into(),
        0x6C => "KP_Separator".into(),
        0xAD => "XF86AudioMute".into(),
        0xAE => "XF86AudioLowerVolume".into(),
        0xAF => "XF86AudioRaiseVolume".into(),
        0xB0 => "XF86AudioNext".into(),
        0xB1 => "XF86AudioPrev".into(),
        0xB2 => "XF86AudioStop".into(),
        0xB3 => "XF86AudioPlay".into(),
        // Browser/launch keys, mirroring `vk_to_keysym`'s XF86
        // keysyms — without these a hotkey bound to one of these
        // keys registers on X11 but silently cannot bind through
        // the portal.
        0xA6 => "XF86Back".into(),
        0xA7 => "XF86Forward".into(),
        0xA8 => "XF86Refresh".into(),
        0xA9 => "XF86Stop".into(),
        0xAA => "XF86Search".into(),
        0xAB => "XF86Favorites".into(),
        0xAC => "XF86HomePage".into(),
        0xB4 => "XF86Mail".into(),
        0xB5 => "XF86AudioMedia".into(),
        0xB6 => "XF86MyComputer".into(),
        0xB7 => "XF86Calculator".into(),
        0xE2 => "less".into(), // VK_OEM_102, extra ISO "<>" key
        // IME mode VKs -> Hangul/Henkan keysym names, as in
        // `vk_to_keysym`.
        0x15 => "Hangul".into(),
        0x17 => "Hangul_Jeonja".into(),
        0x18 => "Hangul_End".into(),
        0x19 => "Hangul_Hanja".into(),
        0x1C => "Henkan_Mode".into(),
        0x1D => "Muhenkan".into(),
        0x1E => "Kanji".into(),
        0x1F => "Zenkaku_Hankaku".into(),
        _ => return None,
    })
}

/// Chord -> XDG shortcuts-spec trigger (`CTRL+ALT+F9`). Modifier
/// order is fixed (CTRL, ALT, SHIFT, LOGO) for determinism; unknown
/// modifier bits are dropped, like the X11 mask mapping.
fn chord_trigger(vk: i32, mods: HotkeyModifiers) -> Option<String> {
    let key = vk_to_xkb_name(vk)?;
    let mut parts: Vec<&str> = Vec::new();
    if mods.contains(HotkeyModifiers::CONTROL) {
        parts.push("CTRL");
    }
    if mods.contains(HotkeyModifiers::ALT) {
        parts.push("ALT");
    }
    if mods.contains(HotkeyModifiers::SHIFT) {
        parts.push("SHIFT");
    }
    if mods.contains(HotkeyModifiers::WIN) {
        parts.push("LOGO");
    }
    let mut trigger = parts.join("+");
    if !trigger.is_empty() {
        trigger.push('+');
    }
    trigger.push_str(&key);
    Some(trigger)
}

/// Human-readable chord for the portal dialog's `description`
/// (the trait carries no action name, so the chord itself is the
/// honest description).
fn chord_description(vk: i32, mods: HotkeyModifiers) -> String {
    let key = vk_to_xkb_name(vk).unwrap_or_else(|| format!("vk{vk}"));
    let key = match key.as_str() {
        "space" => "Space".to_owned(),
        "Return" => "Enter".to_owned(),
        "Prior" => "PageUp".to_owned(),
        "Next" => "PageDown".to_owned(),
        single if single.len() == 1 => single.to_ascii_uppercase(),
        other => other.to_owned(),
    };
    let mut parts: Vec<&str> = Vec::new();
    if mods.contains(HotkeyModifiers::CONTROL) {
        parts.push("Ctrl");
    }
    if mods.contains(HotkeyModifiers::ALT) {
        parts.push("Alt");
    }
    if mods.contains(HotkeyModifiers::SHIFT) {
        parts.push("Shift");
    }
    if mods.contains(HotkeyModifiers::WIN) {
        parts.push("Super");
    }
    if parts.is_empty() {
        format!("Global hotkey {key}")
    } else {
        format!("Global hotkey {}+{key}", parts.join("+"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(bits: i32) -> HotkeyModifiers {
        HotkeyModifiers(bits)
    }

    #[test]
    fn trigger_mapping_follows_shortcuts_spec() {
        // CTRL+ALT+F9, SHIFT+a (lowercase unshifted keysym),
        // LOGO+space, bare F9, numpad, punctuation.
        assert_eq!(
            chord_trigger(0x78, m(2 | 1)).as_deref(),
            Some("CTRL+ALT+F9")
        );
        assert_eq!(chord_trigger(0x41, m(4)).as_deref(), Some("SHIFT+a"));
        assert_eq!(chord_trigger(0x20, m(8)).as_deref(), Some("LOGO+space"));
        assert_eq!(chord_trigger(0x78, m(0)).as_deref(), Some("F9"));
        assert_eq!(chord_trigger(0x65, m(2)).as_deref(), Some("CTRL+KP_5"));
        assert_eq!(
            chord_trigger(0xBD, m(2 | 4)).as_deref(),
            Some("CTRL+SHIFT+minus")
        );
        assert_eq!(chord_trigger(0x0D, m(1)).as_deref(), Some("ALT+Return"));
        assert_eq!(chord_trigger(0x87, m(0)).as_deref(), Some("F24"));
        // Browser/launch, OEM102 and IME keys: `vk_to_keysym` (X11
        // grab + portal injection) covers these VKs, so a hotkey
        // bound to one must also be representable as a portal
        // trigger instead of failing registration on Wayland.
        assert_eq!(chord_trigger(0xA6, m(0)).as_deref(), Some("XF86Back"));
        assert_eq!(
            chord_trigger(0xAC, m(2)).as_deref(),
            Some("CTRL+XF86HomePage")
        );
        assert_eq!(chord_trigger(0xB7, m(0)).as_deref(), Some("XF86Calculator"));
        assert_eq!(chord_trigger(0xE2, m(1)).as_deref(), Some("ALT+less"));
        assert_eq!(chord_trigger(0x15, m(0)).as_deref(), Some("Hangul"));
        assert_eq!(chord_trigger(0x1C, m(0)).as_deref(), Some("Henkan_Mode"));
        // Unknown modifier bits drop, like the X11 mask mapping.
        assert_eq!(chord_trigger(0x78, m(2 | 16)).as_deref(), Some("CTRL+F9"));
        // Unrepresentable chords fail synchronously.
        assert_eq!(chord_trigger(0, m(2)), None);
        assert_eq!(chord_trigger(-1, m(2)), None);
        assert_eq!(chord_trigger(0xFF, m(2)), None);
    }

    #[test]
    fn description_is_human_readable() {
        assert_eq!(
            chord_description(0x78, m(2 | 1)),
            "Global hotkey Ctrl+Alt+F9"
        );
        assert_eq!(chord_description(0x41, m(4)), "Global hotkey Shift+A");
        assert_eq!(chord_description(0x78, m(0)), "Global hotkey F9");
    }

    // ---- fake portal over a private bus -------------------------
    //
    // No compositor/portal exists on the CI VM, so the protocol is
    // verified against a stub implementing the documented
    // GlobalShortcuts contract (request paths from handle_token,
    // Response signals, once-per-session BindShortcuts, subset
    // binds, denial, Activated/Deactivated, Session.Close).
    // Real-compositor consent behaviour stays a DOC-20 item.
    use std::sync::atomic::{AtomicUsize, Ordering};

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
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let entries = self.entries();
                if pred(&entries) {
                    return entries;
                }
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for {what}; log: {entries:?}"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }

    #[derive(Clone, Copy, PartialEq)]
    enum FakeMode {
        BindAll,
        /// Bind all but the last shortcut in the payload.
        DropLast,
        /// Response code 1 (user cancelled the dialog).
        Deny,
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

    struct FakeGlobalShortcuts {
        log: FakeLog,
        mode: Arc<Mutex<FakeMode>>,
    }

    #[zbus::interface(name = "org.freedesktop.portal.GlobalShortcuts")]
    impl FakeGlobalShortcuts {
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
            let _ = conn
                .object_server()
                .at(session.as_str(), FakeSession(self.log.clone()))
                .await;
            self.log.push(format!("CreateSession {session}"));
            let mut results: HashMap<String, OwnedValue> = HashMap::new();
            // Documented as erroneously typed `s`.
            results.insert(
                "session_handle".to_owned(),
                OwnedValue::try_from(Value::from(session.as_str())).unwrap(),
            );
            fake_respond(conn, &sender, &path, 0, results).await;
            OwnedObjectPath::try_from(path.as_str()).unwrap()
        }

        async fn bind_shortcuts(
            &self,
            #[zbus(header)] header: zbus::message::Header<'_>,
            #[zbus(connection)] conn: &zbus::Connection,
            session: OwnedObjectPath,
            shortcuts: Vec<(String, HashMap<String, OwnedValue>)>,
            _parent: String,
            options: HashMap<String, OwnedValue>,
        ) -> OwnedObjectPath {
            let (sender, path) = fake_request_path(&header, &options);
            let payload: Vec<String> = shortcuts
                .iter()
                .map(|(id, info)| {
                    let trigger = info
                        .get("preferred_trigger")
                        .and_then(|v| String::try_from(v.clone()).ok())
                        .unwrap_or_else(|| "-".to_owned());
                    format!("{id}={trigger}")
                })
                .collect();
            self.log
                .push(format!("BindShortcuts {session} {}", payload.join(" ")));
            let mode = *self.mode.lock().unwrap();
            if mode == FakeMode::Deny {
                fake_respond(conn, &sender, &path, 1, HashMap::new()).await;
                return OwnedObjectPath::try_from(path.as_str()).unwrap();
            }
            let bound: Vec<(String, HashMap<String, OwnedValue>)> = shortcuts
                .iter()
                .enumerate()
                .filter(|(i, _)| mode != FakeMode::DropLast || *i + 1 < shortcuts.len())
                .map(|(_, (id, info))| {
                    let mut out: HashMap<String, OwnedValue> = HashMap::new();
                    out.insert(
                        "description".to_owned(),
                        info.get("description").cloned().unwrap(),
                    );
                    out.insert(
                        "trigger_description".to_owned(),
                        info.get("preferred_trigger").cloned().unwrap(),
                    );
                    (id.clone(), out)
                })
                .collect();
            let mut results: HashMap<String, OwnedValue> = HashMap::new();
            results.insert(
                "shortcuts".to_owned(),
                OwnedValue::try_from(Value::from(bound)).unwrap(),
            );
            fake_respond(conn, &sender, &path, 0, results).await;
            OwnedObjectPath::try_from(path.as_str()).unwrap()
        }

        /// Test-only: emit Activated/Deactivated as the compositor
        /// would.
        async fn test_emit(
            &self,
            #[zbus(connection)] conn: &zbus::Connection,
            session: String,
            id: String,
            deactivated: bool,
        ) {
            let member = if deactivated {
                "Deactivated"
            } else {
                "Activated"
            };
            let session_path = OwnedObjectPath::try_from(session.as_str()).unwrap();
            let options: HashMap<String, OwnedValue> = HashMap::new();
            let _ = conn
                .emit_signal(
                    None::<&str>,
                    PORTAL_PATH,
                    GLOBAL_SHORTCUTS_IFACE,
                    member,
                    &(session_path, id, 0u64, options),
                )
                .await;
        }
    }

    fn count_binds(entries: &[String]) -> usize {
        entries
            .iter()
            .filter(|e| e.starts_with("BindShortcuts"))
            .count()
    }

    fn last_session(entries: &[String]) -> String {
        entries
            .iter()
            .rev()
            .find_map(|e| e.strip_prefix("CreateSession ").map(str::to_owned))
            .unwrap()
    }

    #[test]
    fn portal_hotkeys_against_fake_portal() {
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
        let mode = Arc::new(Mutex::new(FakeMode::DropLast));
        let server = zbus::blocking::connection::Builder::address(address.as_str())
            .unwrap()
            .name(PORTAL_DEST)
            .unwrap()
            .serve_at(
                PORTAL_PATH,
                FakeGlobalShortcuts {
                    log: log.clone(),
                    mode: mode.clone(),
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
        let emit = |session: &str, id: &str, deactivated: bool| {
            emitter
                .call_method(
                    Some(PORTAL_DEST),
                    PORTAL_PATH,
                    Some(GLOBAL_SHORTCUTS_IFACE),
                    "TestEmit",
                    &(session, id, deactivated),
                )
                .unwrap();
        };

        let client =
            PortalHotkeyClient::spawn_inner(Some(address.clone()), Duration::from_millis(20))
                .unwrap();
        let f9_fires = Arc::new(AtomicUsize::new(0));
        let a_fires = Arc::new(AtomicUsize::new(0));
        let cb = |counter: &Arc<AtomicUsize>| {
            let counter = counter.clone();
            Box::new(move || {
                counter.fetch_add(1, Ordering::SeqCst);
            }) as Box<dyn FnMut() + Send>
        };

        // Phase A: subset bind — Shift+A refused by the "desktop".
        assert!(client.register(0x78, m(2 | 1), cb(&f9_fires))); // Ctrl+Alt+F9
        assert!(client.register(0x41, m(4), cb(&a_fires))); // Shift+A
        assert!(!client.register(0x78, m(2 | 1), cb(&f9_fires))); // duplicate
        assert!(!client.register(0xFF, m(2), cb(&f9_fires))); // unrepresentable
        let entries = log.wait_for("first BindShortcuts", |e| count_binds(e) == 1);
        assert_eq!(entries[0], "RegistryRegister OpenMacroRecorder");
        assert!(
            entries
                .iter()
                .any(|e| e.contains("vk120_mods3=CTRL+ALT+F9 vk65_mods4=SHIFT+a")),
            "{entries:?}"
        );
        // Status reflects the subset actually bound.
        let deadline = Instant::now() + Duration::from_secs(5);
        while client.status().bound.len() != 1 {
            assert!(Instant::now() < deadline, "status: {:?}", client.status());
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(client.status().bound[0].0, "vk120_mods3");
        let session_a = last_session(&entries);
        emit(&session_a, "vk65_mods4", false); // refused id: no dispatch
        emit(&session_a, "vk120_mods3", true); // Deactivated: no dispatch
        emit(
            "/org/freedesktop/portal/desktop/session/nope",
            "vk120_mods3",
            false,
        );
        emit(&session_a, "vk120_mods3", false);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(f9_fires.load(Ordering::SeqCst), 1);
        assert_eq!(a_fires.load(Ordering::SeqCst), 0);

        // Phase B: set change closes the old session and rebinds
        // the whole set in a fresh one; now everything binds.
        *mode.lock().unwrap() = FakeMode::BindAll;
        client.unregister(0x41, m(4));
        let entries = log.wait_for("rebind after unregister", |e| count_binds(e) == 2);
        assert!(
            entries.iter().any(|e| *e == format!("Close {session_a}")),
            "{entries:?}"
        );
        client.register(0x41, m(4), cb(&a_fires));
        let entries = log.wait_for("rebind after re-register", |e| count_binds(e) == 3);
        let session_b = last_session(&entries);
        assert_ne!(session_a, session_b);
        emit(&session_a, "vk120_mods3", false); // stale session: no dispatch
        emit(&session_b, "vk65_mods4", false);
        emit(&session_b, "vk120_mods3", false);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(f9_fires.load(Ordering::SeqCst), 2);
        assert_eq!(a_fires.load(Ordering::SeqCst), 1);

        // Phase C: consent denied — no fake success, error in
        // status, nothing dispatches; next set change retries.
        *mode.lock().unwrap() = FakeMode::Deny;
        client.register(0x79, m(2 | 1), cb(&f9_fires)); // Ctrl+Alt+F10
        log.wait_for("denied BindShortcuts", |e| count_binds(e) == 4);
        let deadline = Instant::now() + Duration::from_secs(5);
        while client.status().last_error.is_none() {
            assert!(Instant::now() < deadline, "status: {:?}", client.status());
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(client.status().bound.is_empty());
        emit(&session_b, "vk120_mods3", false);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(f9_fires.load(Ordering::SeqCst), 2);

        *mode.lock().unwrap() = FakeMode::BindAll;
        client.unregister(0x79, m(2 | 1));
        let entries = log.wait_for("retry after denial", |e| count_binds(e) == 5);
        let session_c = last_session(&entries);
        emit(&session_c, "vk120_mods3", false);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(f9_fires.load(Ordering::SeqCst), 3);

        // Phase D: unregister-all closes the session, no rebind.
        client.unregister_all();
        log.wait_for("final Close", |e| {
            e.iter().any(|x| *x == format!("Close {session_c}"))
        });
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(count_binds(&log.entries()), 5);
        assert!(client.status().bound.is_empty());

        drop(server);
    }
}
