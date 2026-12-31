//! Linux fallback for native prompts when rfd has no working backend
//! (audit F6, 2026-12-13).
//!
//! rfd 0.17 with its default features (`xdg-portal` + `wayland`, no
//! `gtk3`) implements Linux dialogs as:
//!
//! - `MessageDialog`: always a `zenity` subprocess — there is no
//!   portal message dialog. Without `zenity` in `PATH` the call fails
//!   instantly and rfd reports `Cancel`, so a dirty-exit
//!   "Are you sure?" prompt silently resolves as "don't exit", a
//!   playback `MESSAGE BOX` never appears, and `IF MESSAGE` silently
//!   takes the No branch. The app looks hung; nothing is shown.
//! - `FileDialog`: xdg-desktop-portal over the session D-Bus, falling
//!   back to `zenity`. With neither a portal nor `zenity` (minimal
//!   desktops, Xvfb/CI sessions) Open/Save silently do nothing.
//!
//! Enabling rfd's `gtk3` feature instead would hard-link
//! `libgtk-3.so.0` (the app would not start at all where GTK 3 is
//! absent) and require GTK 3 dev files at build time, so the fallback
//! here is a Slint dialog (`FallbackPromptForm`) shown by a helper
//! subprocess of the same binary (`--fallback-prompt`, request on
//! stdin, result on stdout). A subprocess — like `zenity` itself —
//! preserves the synchronous blocking contract every call site relies
//! on (`MessageBox.Show` blocks the UI thread; a nested Slint event
//! loop inside a callback would panic) and keeps owner modality
//! equivalent to the rfd path: the owner is frozen while the prompt
//! is up, exactly as with the zenity/portal dialog.
//!
//! Detection is pre-flight (rfd's failure result is indistinguishable
//! from a user Cancel/No, so post-hoc retry would double-prompt
//! users who really cancelled):
//!
//! - message dialogs: fallback when `zenity` is not in `PATH`;
//! - file dialogs: fallback when `zenity` is not in `PATH` *and* the
//!   portal cannot answer (no session bus address, no
//!   `org.freedesktop.portal.Desktop` D-Bus service file, no portal
//!   backend declaring FileChooser, or the portal does not respond
//!   to a bounded D-Bus probe of the FileChooser `version`
//!   property — an installed-but-broken portal otherwise swallows
//!   Open/Save exactly like a user Cancel).
//!
//! `OPENRECORDER_FALLBACK_PROMPTS=1` forces the fallback on Linux
//! (testing / desktops where zenity exists but is broken). Windows
//! and macOS never take this path — their rfd backends are in-process
//! native dialogs.
//!
//! If the helper itself cannot run (spawn failure, no display), the
//! caller gets `None` and keeps the previous degraded answer
//! (Cancel / no file) — never worse than before. That failure is
//! the last error channel dying, so it must not be silent: the
//! parent captures the helper's stderr, and every failure path
//! (spawn, stdin, wait, exit status, malformed answer) appends a
//! structured record to `fallback-prompt.log` in the config dir
//! (stderr is invisible in the GUI) in addition to the stderr note.
/// The prompt body/path are not logged — mode, title and reason
/// are enough to diagnose without copying macro text to disk.
use std::ffi::OsStr;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

use slint::ComponentHandle;

use crate::FallbackPromptForm;

/// Helper-mode argv flag; must be `argv[1]` (checked before any
/// single-instance lock or settings load in both binaries).
pub const HELPER_FLAG: &str = "--fallback-prompt";

/// Button set for a fallback message prompt.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FallbackButtons {
    Ok,
    YesNo,
    YesNoCancel,
}

/// Answer from a fallback message prompt. Discriminants match the
/// `answered(int)` codes in `misc_fallback_prompt.slint`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FallbackResult {
    Ok = 0,
    Yes = 1,
    No = 2,
    Cancel = 3,
}

impl FallbackResult {
    fn from_code(code: i32) -> Option<Self> {
        match code {
            0 => Some(Self::Ok),
            1 => Some(Self::Yes),
            2 => Some(Self::No),
            3 => Some(Self::Cancel),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Yes => "yes",
            Self::No => "no",
            Self::Cancel => "cancel",
        }
    }

    fn from_str(s: &str) -> Option<Self> {
        match s {
            "ok" => Some(Self::Ok),
            "yes" => Some(Self::Yes),
            "no" => Some(Self::No),
            "cancel" => Some(Self::Cancel),
            _ => None,
        }
    }
}

/// One helper request. `mode` is the Slint form mode
/// (0 OK, 1 Yes/No, 2 Yes/No/Cancel, 3 file path entry).
#[derive(Clone, PartialEq, Eq, Debug)]
struct HelperRequest {
    mode: i32,
    title: String,
    text: String,
    initial_path: String,
    /// Enter/default button is No instead of Yes (Yes/No mode only).
    default_no: bool,
}

// ---------------------------------------------------------------------------
// Wire protocol: `key=escaped-value` lines. Escaping covers `\`, LF,
// CR and every other control character (`\u{...}`) so arbitrary
// prompt text / paths survive one line each and no raw control
// (NUL, ESC, …) reaches the wire or the failure log, which shares
// this escaping (the helper unescapes back to the original text).
// ---------------------------------------------------------------------------

fn escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c if c.is_control() => {
                out.push_str(&format!("\\u{{{:x}}}", c as u32));
            }
            _ => out.push(c),
        }
    }
    out
}

fn unescape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('\\') => out.push('\\'),
                Some('u') => {
                    // `\u{hex}` written by `escape` for controls.
                    // Anything malformed stays literal, like every
                    // other unknown escape below.
                    let mut probe = chars.clone();
                    let parsed = (|| {
                        if probe.next() != Some('{') {
                            return None;
                        }
                        let mut code = 0u32;
                        let mut digits = 0;
                        loop {
                            match probe.next() {
                                Some('}') if digits > 0 => break,
                                Some(d) if digits < 6 => {
                                    code = code.checked_mul(16)?.checked_add(d.to_digit(16)?)?;
                                    digits += 1;
                                }
                                _ => return None,
                            }
                        }
                        char::from_u32(code)
                    })();
                    match parsed {
                        Some(decoded) => {
                            chars = probe;
                            out.push(decoded);
                        }
                        None => out.push_str("\\u"),
                    }
                }
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Display caps for the helper request. Prompt text comes from the
/// macro (MESSAGE BOX / IF MESSAGE bodies are unbounded in the
/// file) or from formatted error details; the helper form is a
/// fixed-size wrapped `Text`, so handing it megabytes only stalls
/// layout in the helper — and if the helper dies under the load the
/// prompt silently resolves as Cancel/No, flipping an IF MESSAGE
/// branch. Cap generously past what the form can show, mark the
/// truncation with an ellipsis instead of clipping silently, and
/// keep the prefix (the question/error head). The initial path is
/// deliberately NOT capped: a silently shortened path could open
/// or save the wrong file.
///
/// The same pass escapes what must not reach the helper's caption
/// or body verbatim: the wire escaping below only protects the
/// pipe and the failure log — the helper unescapes back to the
/// original text before handing it to the form, so a raw control
/// or bidi override embedded in macro/error text would otherwise
/// land in the window title / body `Text`, where it can forge or
/// visually reorder the prompt's own wording. The rendering is
/// the shared one ([`openrecorder_engine::display_text`]):
/// controls, bidi/zero-width format chars, the soft hyphen, tag
/// chars outside a flag sequence and blank placeholders outside
/// their script (Hangul fillers, the braille blank, stray
/// variation selectors) render escaped, so a caption or body
/// cannot look empty or impersonate the plain wording; a body
/// keeps its real newlines, tabs and CRLF pairs, while a title
/// is one line, so its newline/tab render escaped too. A joining
/// ZWNJ/ZWJ and script-context spelling render as written; an
/// isolated joiner escapes like the rest. Escaping and capping
/// share one pass so the cap bounds the escaped form the form
/// actually lays out (escape-then-cap), not just the raw input.
/// The initial path stays verbatim: it is editable text to
/// return, not display text.
const MAX_TITLE_CHARS: usize = 256;
const MAX_BODY_CHARS: usize = 4096;

fn bound_display_text(value: &str, max_chars: usize, multiline: bool) -> String {
    openrecorder_engine::display_text::bounded_display_text(value, max_chars, multiline)
}

fn message_request(
    title: &str,
    text: &str,
    buttons: FallbackButtons,
    default_no: bool,
) -> HelperRequest {
    HelperRequest {
        mode: match buttons {
            FallbackButtons::Ok => 0,
            FallbackButtons::YesNo => 1,
            FallbackButtons::YesNoCancel => 2,
        },
        title: bound_display_text(title, MAX_TITLE_CHARS, false),
        text: bound_display_text(text, MAX_BODY_CHARS, true),
        initial_path: String::new(),
        default_no,
    }
}

fn file_request(title: &str, hint: &str, initial_path: &str) -> HelperRequest {
    HelperRequest {
        mode: 3,
        title: bound_display_text(title, MAX_TITLE_CHARS, false),
        text: bound_display_text(hint, MAX_BODY_CHARS, true),
        initial_path: initial_path.to_string(),
        default_no: false,
    }
}

fn encode_request(req: &HelperRequest) -> String {
    format!(
        "mode={}\ntitle={}\ntext={}\ninitial={}\ndefault_no={}\n",
        req.mode,
        escape(&req.title),
        escape(&req.text),
        escape(&req.initial_path),
        u8::from(req.default_no)
    )
}

fn decode_request(input: &str) -> Option<HelperRequest> {
    let mut req = HelperRequest {
        mode: -1,
        title: String::new(),
        text: String::new(),
        initial_path: String::new(),
        default_no: false,
    };
    for line in input.lines() {
        let (key, value) = line.split_once('=')?;
        match key {
            "mode" => req.mode = value.parse().ok()?,
            "title" => req.title = unescape(value),
            "text" => req.text = unescape(value),
            "initial" => req.initial_path = unescape(value),
            "default_no" => {
                req.default_no = match value {
                    "0" => false,
                    "1" => true,
                    _ => return None,
                }
            }
            _ => return None,
        }
    }
    (0..=3).contains(&req.mode).then_some(req)
}

// ---------------------------------------------------------------------------
// Backend detection (Linux only; cached — PATH/bus don't change under
// a running GUI in any way worth re-probing per prompt).
// ---------------------------------------------------------------------------

fn forced() -> bool {
    std::env::var_os("OPENRECORDER_FALLBACK_PROMPTS").is_some_and(|v| v == "1")
}

fn zenity_in_path() -> bool {
    static FOUND: OnceLock<bool> = OnceLock::new();
    *FOUND.get_or_init(|| zenity_in_path_value(std::env::var_os("PATH").as_deref()))
}

fn zenity_in_path_value(path: Option<&OsStr>) -> bool {
    path.is_some_and(|path| {
        zenity_probe_dirs(path)
            .iter()
            .any(|candidate| is_executable_file(candidate))
    })
}

/// Upper bound on unique `PATH` directories probed for
/// `zenity`. Real values hold a handful of entries (a few dozen
/// with every toolchain manager installed); 256 is generous
/// headroom, matching the autostart `TryExec` probe budget.
const ZENITY_PATH_MAX_DIRS: usize = 256;

/// Upper bound on total `PATH` entries scanned (duplicates
/// included) while collecting the probe dirs, so a duplicate
/// flood cannot stall the scan itself.
const ZENITY_PATH_MAX_ENTRIES: usize = 4096;

/// Candidate `zenity` paths for a `PATH` value, in `PATH`
/// order. Every candidate is stat'ed synchronously on the
/// first prompt, so the unique dirs probed are bounded
/// ([`ZENITY_PATH_MAX_DIRS`]) just like the portal probe dirs,
/// and the total entries scanned are bounded too
/// ([`ZENITY_PATH_MAX_ENTRIES`]) so a duplicate flood cannot
/// stall the scan itself: a huge `PATH` must not stall that
/// prompt probing dir after dir. Duplicate entries — real
/// `PATH` values repeat dirs — never change an `any()`
/// verdict, so they are dropped without consuming the unique
/// budget. Entries past the caps are dropped (the fallback
/// prompt answers if no earlier dir held `zenity`, the same
/// verdict as `zenity` being absent). Relative and empty
/// entries keep their `PATH` meaning (relative to / the
/// current directory), exactly as the `zenity` spawn would
/// resolve them.
fn zenity_probe_dirs(path: &OsStr) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    for dir in std::env::split_paths(path).take(ZENITY_PATH_MAX_ENTRIES) {
        if dirs.len() >= ZENITY_PATH_MAX_DIRS {
            break;
        }
        let candidate = dir.join("zenity");
        if !dirs.contains(&candidate) {
            dirs.push(candidate);
        }
    }
    dirs
}

/// One metadata call per candidate: an executable regular
/// file (symlinks followed, as the spawn would).
#[cfg(unix)]
fn is_executable_file(path: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable_file(path: &std::path::Path) -> bool {
    path.is_file()
}

/// Upper bound on unique `$XDG_DATA_DIRS` directories probed
/// for portal files. Real values hold a handful of entries
/// (system, Flatpak, Snap, a Nix/Guix profile); 64 is generous
/// headroom.
const PORTAL_PROBE_XDG_MAX_DIRS: usize = 64;

/// Directories probed for a portal `suffix` (`dbus-1/services`,
/// `xdg-desktop-portal/portals`): the system data dirs, then
/// `$XDG_DATA_DIRS` entries, then the per-user
/// `~/.local/share/<suffix>`. Only absolute entries are honoured:
/// a relative `XDG_DATA_DIRS` entry is invalid per the XDG spec,
/// and a relative (or empty) `HOME` would root the probe under
/// whatever directory the app was launched from, where a stray
/// service/portal file could flip the detection.
///
/// Every directory returned is probed synchronously on the
/// first file prompt — a stat for the service file, and for
/// the backend scan an enumeration of up to
/// [`PORTAL_BACKEND_DIR_MAX_ENTRIES`] entries — so the number
/// of `$XDG_DATA_DIRS` dirs honoured is bounded
/// ([`PORTAL_PROBE_XDG_MAX_DIRS`]) just like each directory's
/// contents: a huge list must not stall that prompt probing
/// dir after dir. Entries past the cap are dropped (the
/// fallback prompt answers if nothing earlier declared a
/// backend, the same verdict as a backend that cannot be
/// read); duplicate entries — real `XDG_DATA_DIRS` values
/// repeat the hardcoded system dirs — never change an `any()`
/// verdict, so they are dropped without consuming the budget.
/// The per-user dir is always retained, however long the list.
fn portal_probe_dirs(
    suffix: &str,
    xdg_data_dirs: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = vec![
        PathBuf::from("/usr/share").join(suffix),
        PathBuf::from("/usr/local/share").join(suffix),
    ];
    if let Some(xdg) = xdg_data_dirs {
        let mut added = 0;
        for dir in std::env::split_paths(xdg).filter(|d| d.is_absolute()) {
            if added >= PORTAL_PROBE_XDG_MAX_DIRS {
                break;
            }
            let candidate = dir.join(suffix);
            if !dirs.contains(&candidate) {
                dirs.push(candidate);
                added += 1;
            }
        }
    }
    if let Some(home) = home.filter(|h| Path::new(h).is_absolute()) {
        dirs.push(PathBuf::from(home).join(".local/share").join(suffix));
    }
    dirs
}

/// Whether the xdg-desktop-portal file dialog could plausibly
/// answer: a session bus to talk to and a portal service registered
/// on it. The service-file check covers the common "D-Bus session
/// exists but no portal installed" minimal-desktop case. It is only
/// the cheap first gate — [`portal_file_chooser_answers`] verifies
/// the portal actually responds, because an installed-but-broken
/// portal (crashes on activation, no FileChooser backend package)
/// otherwise makes rfd's Open/Save silently do nothing.
fn portal_plausible() -> bool {
    if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none_or(|v| v.is_empty()) {
        return false;
    }
    const SERVICE: &str = "org.freedesktop.portal.Desktop.service";
    let dirs = portal_probe_dirs(
        "dbus-1/services",
        std::env::var_os("XDG_DATA_DIRS").as_deref(),
        std::env::var_os("HOME").as_deref(),
    );
    dirs.iter().any(|d| d.join(SERVICE).is_file())
}

/// Whether some installed portal backend declares the FileChooser
/// interface. xdg-desktop-portal itself implements the interface
/// object even with no backend package installed (no
/// xdg-desktop-portal-gtk/-kde/…), and only fails when a dialog is
/// actually requested — by then rfd reports it exactly like a user
/// Cancel. The `.portal` files are how backends advertise the
/// interfaces they serve, so no declaration means no dialog.
fn portal_backend_declares_file_chooser() -> bool {
    let dirs = portal_probe_dirs(
        "xdg-desktop-portal/portals",
        std::env::var_os("XDG_DATA_DIRS").as_deref(),
        std::env::var_os("HOME").as_deref(),
    );
    portal_backend_declares_file_chooser_in(&dirs)
}

fn portal_backend_declares_file_chooser_in(dirs: &[PathBuf]) -> bool {
    dirs.iter()
        .any(|dir| portal_backend_dir_declares_file_chooser(dir))
}

/// Upper bound on entries examined in one portals directory.
/// Real portals directories hold a handful of backend files (one
/// per installed backend package); 128 is generous headroom.
const PORTAL_BACKEND_DIR_MAX_ENTRIES: usize = 128;

/// Whether one portals directory holds a backend declaring
/// FileChooser. The scan runs synchronously on the first file
/// prompt, so the directory size is bounded just like each file
/// in it ([`read_portal_backend_file`]): a per-user portals dir
/// stuffed with entries must not make that prompt enumerate —
/// and, for `.portal` entries, read — all of them. A directory
/// past the cap is skipped whole, rather than scanned up to the
/// cap, so the verdict never depends on `read_dir` order; it
/// counts as declaring nothing (the fallback prompt answers
/// instead) and later directories are still checked. Error
/// entries count toward the cap, so a directory yielding endless
/// errors is bounded too.
fn portal_backend_dir_declares_file_chooser(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    let mut paths = Vec::new();
    let mut seen = 0;
    // One entry past the cap distinguishes "exactly cap" from
    // "oversized" without enumerating the rest of the directory.
    for entry in entries.take(PORTAL_BACKEND_DIR_MAX_ENTRIES + 1) {
        seen += 1;
        if seen > PORTAL_BACKEND_DIR_MAX_ENTRIES {
            return false;
        }
        if let Ok(entry) = entry {
            paths.push(entry.path());
        }
    }
    paths.iter().any(|path| {
        path.extension().is_some_and(|e| e == "portal")
            && read_portal_backend_file(path)
                .is_some_and(|text| portal_file_declares_file_chooser(&text))
    })
}

/// Upper bound on bytes read from one `.portal` backend file.
/// Real backend files are a few hundred bytes; 256 KiB is
/// generous headroom (the same cap the autostart-entry and
/// theme-file readers use).
const PORTAL_BACKEND_FILE_MAX_BYTES: usize = 256 * 1024;

/// Read one `.portal` backend file, bounded: the scan runs
/// synchronously on the first file prompt, so a huge/corrupt
/// file must not be loaded whole, and a FIFO/device squatting
/// on a `.portal` path (the per-user portals dir is writable)
/// must not block that prompt on open — metadata follows
/// symlinks without opening, so non-regular files are rejected
/// before a blocking open. Oversized, non-regular, non-UTF-8
/// and unreadable files all read as `None`, the existing
/// verdict for a file that cannot be read: that entry is
/// skipped and the scan continues with the next backend. An
/// oversized file is rejected whole rather than parsed from a
/// truncated prefix, so a declaration is never taken from a
/// file that was not read in full.
fn read_portal_backend_file(path: &Path) -> Option<String> {
    if !std::fs::metadata(path).is_ok_and(|m| m.is_file()) {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    // One byte past the cap distinguishes "exactly cap" from
    // "oversized" without reading the rest of a huge file (or
    // one still growing after the metadata check).
    file.take((PORTAL_BACKEND_FILE_MAX_BYTES as u64).saturating_add(1))
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > PORTAL_BACKEND_FILE_MAX_BYTES {
        return None;
    }
    String::from_utf8(bytes).ok()
}

/// Parse one `.portal` file's `Interfaces=` list for FileChooser.
/// Backend files declare the *implementation* interface name
/// (`org.freedesktop.impl.portal.FileChooser`); accept the frontend
/// name too in case a backend lists it.
fn portal_file_declares_file_chooser(text: &str) -> bool {
    text.lines().any(|line| {
        line.trim().strip_prefix("Interfaces=").is_some_and(|list| {
            list.split(';').any(|iface| {
                matches!(
                    iface.trim(),
                    "org.freedesktop.impl.portal.FileChooser"
                        | "org.freedesktop.portal.FileChooser"
                )
            })
        })
    })
}

/// Total budget for one portal probe: connect, SASL auth, the bus
/// `Hello`, and the `version` read together. A healthy local bus
/// answers in milliseconds, so this only bites a broken one.
#[cfg(target_os = "linux")]
const PORTAL_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Probe the portal over D-Bus: read the FileChooser `version`
/// property. This activates the portal service exactly as rfd's
/// first dialog request would; a portal that crashes on activation,
/// hangs, or does not implement FileChooser fails here instead of
/// silently swallowing the user's Open/Save. Cached by the caller —
/// it runs at most once, on the first file prompt, never at
/// startup, but that first prompt is on the UI thread, so the
/// whole probe is deadline-bound (see
/// [`portal_file_chooser_answers_within`]).
#[cfg(target_os = "linux")]
fn portal_file_chooser_answers_at(address: Option<&str>) -> bool {
    portal_file_chooser_answers_within(address, PORTAL_PROBE_TIMEOUT)
}

/// [`portal_file_chooser_answers_at`] under an explicit budget.
///
/// zbus's `method_timeout` alone does not bound this probe: it
/// only covers method calls on an established connection, while
/// connecting, SASL auth and the bus `Hello` all happen inside
/// `build()` — a bus peer that accepts the socket and then never
/// answers (or answers auth and stalls on `Hello`, or trickles a
/// partial line) would freeze the UI thread indefinitely on the
/// first file prompt. Race the whole probe against one deadline
/// instead: on expiry the probe future is dropped, which closes
/// the socket, and the caller takes the fallback prompt exactly
/// as for a portal that answered "no". No worker thread is left
/// behind holding the connection.
#[cfg(target_os = "linux")]
fn portal_file_chooser_answers_within(address: Option<&str>, budget: std::time::Duration) -> bool {
    use std::future::Future;
    use std::task::Poll;

    let address = address.map(ToOwned::to_owned);
    async_io::block_on(async move {
        let mut probe = std::pin::pin!(portal_file_chooser_probe(address.as_deref(), budget));
        let mut timer = std::pin::pin!(async_io::Timer::after(budget));
        std::future::poll_fn(|cx| {
            if let Poll::Ready(answers) = probe.as_mut().poll(cx) {
                return Poll::Ready(Some(answers));
            }
            if timer.as_mut().poll(cx).is_ready() {
                return Poll::Ready(None);
            }
            Poll::Pending
        })
        .await
        .unwrap_or(false)
    })
}

/// The unbounded probe itself; callers must race it against a
/// deadline. `method_timeout` stays as a backstop for the
/// property read, but the deadline race is what bounds connect,
/// auth and `Hello`.
#[cfg(target_os = "linux")]
async fn portal_file_chooser_probe(address: Option<&str>, budget: std::time::Duration) -> bool {
    let builder = match address {
        Some(address) => zbus::connection::Builder::address(address),
        None => zbus::connection::Builder::session(),
    };
    let Ok(builder) = builder else { return false };
    let Ok(conn) = builder.method_timeout(budget).build().await else {
        return false;
    };
    let Ok(reply) = conn
        .call_method(
            Some("org.freedesktop.portal.Desktop"),
            "/org/freedesktop/portal/desktop",
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &("org.freedesktop.portal.FileChooser", "version"),
        )
        .await
    else {
        return false;
    };
    reply
        .body()
        .deserialize::<zbus::zvariant::OwnedValue>()
        .ok()
        .and_then(|value| u32::try_from(value).ok())
        .is_some_and(|version| version >= 1)
}

#[cfg(not(target_os = "linux"))]
fn portal_file_chooser_answers_at(_address: Option<&str>) -> bool {
    false
}

/// Full portal check for file dialogs: service registered, a
/// backend declares FileChooser, and the portal answers on D-Bus.
/// Cached — PATH/bus/portal don't change under a running GUI in any
/// way worth re-probing per prompt. A backend that declares
/// FileChooser but still fails when the dialog opens remains
/// indistinguishable from Cancel (rfd reports both the same);
/// `OPENRECORDER_FALLBACK_PROMPTS=1` covers that desktop.
fn portal_file_chooser_answers() -> bool {
    static ANSWERS: OnceLock<bool> = OnceLock::new();
    *ANSWERS.get_or_init(|| {
        portal_plausible()
            && portal_backend_declares_file_chooser()
            && portal_file_chooser_answers_at(None)
    })
}

/// Message prompts need the fallback when rfd's only Linux message
/// backend (`zenity`) is absent.
pub fn message_fallback_needed() -> bool {
    cfg!(target_os = "linux") && (forced() || !zenity_in_path())
}

/// File prompts need the fallback when neither rfd Linux backend
/// (portal, then zenity) can answer.
pub fn file_fallback_needed() -> bool {
    cfg!(target_os = "linux") && (forced() || (!zenity_in_path() && !portal_file_chooser_answers()))
}

// ---------------------------------------------------------------------------
// Parent side: spawn the helper, block for its answer.
// ---------------------------------------------------------------------------

/// Append one structured failure record to `path`, creating the
/// parent dir. The log is capped: past 256 KiB it restarts fresh
/// instead of growing without bound (a helper that dies on every
/// prompt must not fill the disk). Best-effort — a log failure
/// leaves the stderr note as the only trace, never a panic.
///
/// The path is app-chosen, never user-chosen, so nothing already
/// sitting there may be written through: a symlink or hard link
/// at the log path pointing at a user file must not have that
/// file appended to — or, past the cap, truncated away — and a
/// FIFO/device there must not park this failure path waiting for
/// a reader. Only a regular file at the path itself is appended
/// to; a fresh log is created exclusively and owner-only on Unix,
/// like the JSON stores beside it. A pre-existing regular log
/// that lost its owner write bit (minted `0000`/`0400` by an
/// older build under an extreme umask, or left read-only by a
/// recursive chmod or backup restore) is healed back to `0600`
/// before the append open, or that open would fail and every
/// later record would be silently dropped forever.
fn append_failure_log(path: &std::path::Path, line: &str) {
    if let Some(parent) = path.parent() {
        let _ = crate::config_dir::ensure_app_config_dir(parent);
    }
    let existing = match std::fs::symlink_metadata(path) {
        Ok(md) if md.file_type().is_file() => Some(md),
        // Symlink, directory, FIFO, device: not ours to write.
        Ok(_) => return,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => return,
    };
    #[cfg(unix)]
    if let Some(md) = &existing {
        use std::os::unix::fs::MetadataExt;
        // A hard-linked log would rewrite the file's other name.
        if md.nlink() > 1 {
            return;
        }
    }
    #[cfg(unix)]
    if let Some(md) = &existing {
        heal_unwritable_failure_log(path, md);
    }
    let oversized = existing.as_ref().is_some_and(|m| m.len() > 256 * 1024);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).append(true);
    if existing.is_none() {
        // Exclusive: a node planted after the check above (link,
        // FIFO, another process's file) fails the open instead of
        // being followed or truncated.
        opts.create_new(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let Ok(mut file) = opts.open(path) else {
        return;
    };
    // The opened handle must be the regular file the check saw
    // (or the one just created): a swap between check and open
    // must not redirect the write — or the rotation truncation
    // below, which therefore runs only after this verification,
    // never as an open flag.
    let Ok(opened) = file.metadata() else {
        return;
    };
    if !opened.is_file() {
        return;
    }
    #[cfg(unix)]
    if let Some(md) = &existing {
        use std::os::unix::fs::MetadataExt;
        if opened.dev() != md.dev() || opened.ino() != md.ino() || opened.nlink() > 1 {
            return;
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = opened.permissions().mode() & 0o777;
        if existing.is_none() {
            // This call minted the log (`create_new` above, so
            // no planted node was followed), but the requested
            // `0600` is masked by the process umask: under an
            // extreme umask (`0777`, or `0277` stripping owner
            // write) it landed `0000`/`0400`. This record still
            // lands through the creating fd, yet every later
            // append would fail to reopen it and be silently
            // dropped — and the tightening below never fires,
            // since `0000`/`0400` grant nothing to group/other.
            // Heal only this self-created file back to exactly
            // `0600` through its fd (group/other were never
            // granted, so nothing is widened). Best-effort: a
            // chmod failure must not lose this record too.
            if mode != 0o600 {
                let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
            }
        } else if mode & 0o077 != 0 {
            // A log an older build created group/world-readable
            // is tightened before more records land in it. (An
            // existing log with no owner write bit never reaches
            // this open unhealed — see
            // `heal_unwritable_failure_log`.) Any other existing
            // mode that already lets appends land, such as
            // write-only `0200`, is left untouched.
            let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
        }
    }
    if oversized && file.set_len(0).is_err() {
        return;
    }
    let _ = writeln!(file, "{line}");
}

/// Restore owner read/write on a pre-existing failure log that
/// lost its owner write bit, so [`append_failure_log`]'s append
/// open can succeed at all. Only the exact entry the caller
/// already judged a regular, single-link file is healed, only
/// when the effective user owns it (another user's log in a
/// shared directory is left alone), and only to exactly `0600`:
/// owner read/write is restored and group/other are stripped in
/// the same pass, so nothing is ever loosened — a `0444` log
/// stops being world-readable as it becomes appendable again.
/// A mode that already lets appends land (owner write present,
/// even write-only `0200`) is untouched.
///
/// The chmod goes through an opened fd whose identity is
/// re-checked against the named entry, opened `O_NOFOLLOW` so a
/// swapped-in symlink is refused rather than followed, and
/// `O_NONBLOCK` so a swapped-in FIFO cannot park this failure
/// path. A log with no owner read bit (`0000`) cannot be opened
/// even for that, so that one case chmods the named entry
/// re-checked immediately before; a swapper would need write
/// access to the containing directory, where they could already
/// replace the log outright. Best-effort: a chmod failure leaves
/// the append to fail as it did before, never a panic.
#[cfg(unix)]
fn heal_unwritable_failure_log(path: &std::path::Path, existing: &std::fs::Metadata) {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    // SAFETY: geteuid has no preconditions.
    let euid = unsafe { libc::geteuid() };
    if existing.uid() != euid || existing.permissions().mode() & 0o200 != 0 {
        return;
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    match opts.open(path) {
        Ok(opened) => {
            let Ok(current) = opened.metadata() else {
                return;
            };
            if current.is_file()
                && current.dev() == existing.dev()
                && current.ino() == existing.ino()
                && current.uid() == euid
                && current.nlink() == 1
                && current.permissions().mode() & 0o200 == 0
            {
                let _ = opened.set_permissions(std::fs::Permissions::from_mode(0o600));
            }
        }
        Err(_) => {
            if let Ok(rechecked) = std::fs::symlink_metadata(path) {
                if rechecked.file_type().is_file()
                    && rechecked.dev() == existing.dev()
                    && rechecked.ino() == existing.ino()
                    && rechecked.uid() == euid
                    && rechecked.nlink() == 1
                    && rechecked.permissions().mode() & 0o200 == 0
                {
                    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
                }
            }
        }
    }
}

/// One log record: `ts=<unix-secs> mode=<n> title=<escaped>
/// reason=<escaped>` — single line, same escaping as the wire
/// protocol, so titles/reasons with newlines stay parseable.
fn format_failure_log(ts: u64, req: &HelperRequest, reason: &str) -> String {
    format!(
        "ts={ts} mode={} title={} reason={}",
        req.mode,
        escape(&req.title),
        escape(reason)
    )
}

/// Report a dead helper: stderr note plus the structured log in
/// the config dir (`fallback-prompt.log` next to the settings).
/// This is the report channel for the last error channel — the
/// error box itself routes through this same fallback on Linux
/// without zenity, so it cannot report its own death.
fn log_helper_failure(req: &HelperRequest, reason: &str) {
    openrecorder_engine::err_line!(
        "openrecorder: fallback prompt helper failed (mode={}, title={:?}): {reason}",
        req.mode,
        req.title
    );
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Some(dir) = openrecorder_engine::settings_store::config_dir() {
        append_failure_log(
            &dir.join("fallback-prompt.log"),
            &format_failure_log(ts, req, reason),
        );
    }
}

fn run_helper(req: &HelperRequest) -> Option<String> {
    match run_helper_inner(req) {
        Ok(out) => Some(out),
        Err(reason) => {
            log_helper_failure(req, &reason);
            None
        }
    }
}

/// Kill and reap a helper whose request never landed, so it cannot
/// outlive the failed prompt as a zombie (or, if it is somehow
/// still alive waiting on stdin, as an orphan prompt). Best-effort:
/// both calls failing just means it already exited and was reaped.
fn reap_failed_helper(child: &mut std::process::Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// Retention caps for the helper's captured output. The legitimate
/// answer is two short lines (a result tag and, for the file entry,
/// one escaped path), so 1 MiB of stdout is far beyond any real
/// path; stderr only ever contributes a 500-grapheme log detail,
/// so 64 KiB of head is plenty. Without caps, a backend/library
/// spewing to stderr (or a broken helper) while the prompt waits
/// on the user would be retained unbounded by `wait_with_output`
/// and could OOM the GUI session.
const HELPER_STDOUT_CAP: usize = 1024 * 1024;
const HELPER_STDERR_CAP: usize = 64 * 1024;

/// Output drained from one helper pipe: the retained head (at most
/// the cap) and whether anything arrived past it.
struct DrainedOutput {
    retained: Vec<u8>,
    over_cap: bool,
}

/// Drain `reader` to EOF, retaining only the first `cap` bytes.
/// Draining continues past the cap — discarding — so the helper
/// never blocks on a full pipe just because retention stopped.
fn drain_capped<R: Read>(mut reader: R, cap: usize) -> std::io::Result<DrainedOutput> {
    let mut retained = Vec::new();
    let mut over_cap = false;
    let mut buf = [0u8; 8192];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        let room = cap.saturating_sub(retained.len());
        if n > room {
            over_cap = true;
        }
        retained.extend_from_slice(&buf[..n.min(room)]);
    }
    Ok(DrainedOutput { retained, over_cap })
}

/// Start draining one helper pipe on its own thread. Both pipes
/// drain concurrently with the request write and the wait: a
/// helper spewing stderr before/while reading stdin (or while the
/// prompt is up) must neither fill its pipe and deadlock against
/// the parent's write nor grow the parent's memory.
fn spawn_drain<R: Read + Send + 'static>(
    pipe: Option<R>,
    cap: usize,
) -> std::io::Result<Option<std::thread::JoinHandle<std::io::Result<DrainedOutput>>>> {
    match pipe {
        Some(pipe) => std::thread::Builder::new()
            .name("fallback-prompt-drain".to_string())
            .spawn(move || drain_capped(pipe, cap))
            .map(Some),
        None => Ok(None),
    }
}

fn join_drain(
    handle: Option<std::thread::JoinHandle<std::io::Result<DrainedOutput>>>,
) -> std::io::Result<DrainedOutput> {
    match handle {
        Some(handle) => handle.join().unwrap_or_else(|_| {
            Err(std::io::Error::other(
                "fallback prompt output drain thread panicked",
            ))
        }),
        None => Ok(DrainedOutput {
            retained: Vec::new(),
            over_cap: false,
        }),
    }
}

fn run_helper_inner(req: &HelperRequest) -> Result<String, String> {
    let exe =
        std::env::current_exe().map_err(|e| format!("cannot resolve own executable path: {e}"))?;
    let mut child = Command::new(exe)
        .arg(HELPER_FLAG)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        // Captured so the helper's own reason (cannot create/show
        // the prompt, event-loop failure) lands in the log instead
        // of the parent's invisible stderr.
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot spawn fallback prompt helper: {e}"))?;
    // Drains start before the request write (see `spawn_drain`).
    let stdout_drain = match spawn_drain(child.stdout.take(), HELPER_STDOUT_CAP) {
        Ok(drain) => drain,
        Err(e) => {
            reap_failed_helper(&mut child);
            return Err(format!("cannot drain fallback prompt helper output: {e}"));
        }
    };
    let stderr_drain = match spawn_drain(child.stderr.take(), HELPER_STDERR_CAP) {
        Ok(drain) => drain,
        Err(e) => {
            reap_failed_helper(&mut child);
            let _ = join_drain(stdout_drain);
            return Err(format!("cannot drain fallback prompt helper output: {e}"));
        }
    };
    // A failed request write (helper died before reading, broken
    // pipe) must still reap the child: dropping a `Child` neither
    // kills nor waits it, so the dead helper would linger as a
    // zombie for the rest of the GUI session — one per failed
    // prompt.
    let write_result = match child.stdin.take() {
        Some(mut stdin) => stdin
            .write_all(encode_request(req).as_bytes())
            .map_err(|e| format!("cannot write fallback prompt request: {e}")),
        None => Err("fallback prompt helper stdin unavailable".to_string()),
    };
    if let Err(reason) = write_result {
        reap_failed_helper(&mut child);
        let _ = join_drain(stdout_drain);
        let _ = join_drain(stderr_drain);
        return Err(reason);
    }
    // No timeout: the prompt legitimately waits for the user
    // indefinitely, exactly as the native dialog it replaces.
    let status_result = child.wait();
    let stdout_result = join_drain(stdout_drain);
    let stderr_result = join_drain(stderr_drain);
    let status =
        status_result.map_err(|e| format!("cannot wait for fallback prompt helper: {e}"))?;
    if !status.success() {
        // The retained stderr head still yields the failure detail
        // even when the helper spewed past the cap.
        let stderr = stderr_result
            .map(|drained| String::from_utf8_lossy(&drained.retained).into_owned())
            .unwrap_or_default();
        let detail = stderr.trim();
        return Err(if detail.is_empty() {
            format!("fallback prompt helper exited with {status}")
        } else {
            // Bound the record: the helper's note is one line, but
            // a backend dump must not bloat the log. Grapheme-safe
            // head: a cluster straddling the cap drops whole.
            let detail = openrecorder_app::grapheme_safe_head(detail, 500);
            format!("fallback prompt helper exited with {status}: {detail}")
        });
    }
    let stdout =
        stdout_result.map_err(|e| format!("cannot read fallback prompt helper answer: {e}"))?;
    if stdout.over_cap {
        return Err(format!(
            "fallback prompt helper answer exceeds {HELPER_STDOUT_CAP} bytes"
        ));
    }
    // A stderr read failure on an otherwise successful run is
    // still a helper failure, as it was under `wait_with_output`;
    // spewing past the stderr cap is not — the head was retained
    // and discarded, and the answer stands.
    stderr_result.map_err(|e| format!("cannot read fallback prompt helper stderr: {e}"))?;
    String::from_utf8(stdout.retained)
        .map_err(|e| format!("fallback prompt helper answer is not UTF-8: {e}"))
}

/// Show a fallback message prompt. `None` = helper could not run;
/// the caller keeps its previous degraded answer.
pub fn show_fallback_message(
    title: &str,
    text: &str,
    buttons: FallbackButtons,
    default_no: bool,
) -> Option<FallbackResult> {
    let req = message_request(title, text, buttons, default_no);
    let out = run_helper(&req)?;
    let parsed = out
        .trim()
        .strip_prefix("result=")
        .and_then(FallbackResult::from_str);
    if parsed.is_none() {
        log_helper_failure(&req, "malformed fallback prompt answer");
    }
    parsed
}

/// Show the fallback file-path entry. Outer `None` = helper could
/// not run; inner `None` = user cancelled (or left the path empty).

/// Expand a leading `~` / `~/` in a typed fallback path against
/// `home` (shell convention — the fallback is a path-entry box, and
/// `~/macro.mcr` is what a Linux user naturally types; without this
/// it resolves relative to the process cwd and open silently misses
/// / save fails). `~user` is NOT expanded (no passwd lookup — a
/// literal relative dir keeps working via `./~user/...`), nor is a
/// `~` anywhere but the very start. No/empty/relative `home`
/// leaves the path untouched: expanding against a relative
/// `HOME` would root the typed path under the launch directory
/// instead of the user's home (the same rule the base-dir
/// lookups apply), so the literal `~/...` stays and fails
/// visibly rather than opening/saving a namesake under the cwd.
fn expand_tilde(path: &str, home: Option<&OsStr>) -> PathBuf {
    let Some(home) = home.filter(|h| Path::new(h).is_absolute()) else {
        return PathBuf::from(path);
    };
    if path == "~" {
        return PathBuf::from(home);
    }
    match path.strip_prefix("~/") {
        Some(rest) => PathBuf::from(home).join(rest),
        None => PathBuf::from(path),
    }
}

pub fn show_fallback_file(title: &str, hint: &str, initial_path: &str) -> Option<Option<PathBuf>> {
    let req = file_request(title, hint, initial_path);
    let out = run_helper(&req)?;
    let mut lines = out.lines();
    let Some(tag) = lines.next().and_then(|l| l.strip_prefix("result=")) else {
        log_helper_failure(&req, "malformed fallback prompt answer");
        return None;
    };
    match tag {
        "cancel" => Some(None),
        "path" => {
            let path = unescape(lines.next().unwrap_or(""));
            let path = path.trim();
            if path.is_empty() {
                Some(None)
            } else {
                Some(Some(expand_tilde(
                    path,
                    std::env::var_os("HOME").as_deref(),
                )))
            }
        }
        _ => {
            log_helper_failure(&req, "malformed fallback prompt answer");
            None
        }
    }
}

// ---------------------------------------------------------------------------
// Helper side: `--fallback-prompt` process entry.
// ---------------------------------------------------------------------------

/// Upper bound on the request read from stdin. The parent bounds
/// the title/body it sends (see `MAX_TITLE_CHARS`/`MAX_BODY_CHARS`;
/// wire-escaped they stay well under 64 KiB together), so the only
/// large field is the initial path — and a path the user could
/// return is already bounded by the parent's answer cap
/// ([`HELPER_STDOUT_CAP`]). The cap is that plus the display-field
/// slack: every request the parent can legitimately send fits,
/// while a huge or never-ending stdin stream (a broken/hostile
/// writer squatting on the helper's stdin) cannot grow the helper
/// without bound or park it reading forever. Over-cap requests
/// are rejected whole, never truncated — a shortened initial
/// path could open or save the wrong file.
const HELPER_REQUEST_CAP: usize = HELPER_STDOUT_CAP + 64 * 1024;

fn read_helper_request<R: Read>(reader: R) -> std::io::Result<String> {
    let mut bytes = Vec::new();
    // One byte past the cap distinguishes "exactly cap" from
    // "oversized" without consuming (or retaining) the rest of a
    // huge/never-ending stream: the helper then exits and the
    // parent's write, if it is still going, breaks instead of
    // feeding a reader that will never answer.
    reader
        .take((HELPER_REQUEST_CAP as u64).saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() > HELPER_REQUEST_CAP {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("fallback prompt request exceeds {HELPER_REQUEST_CAP} bytes"),
        ));
    }
    String::from_utf8(bytes).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

/// If this process was spawned as the fallback-prompt helper, run
/// the prompt and return the exit code; otherwise `None`. Both
/// binaries call this first in `main`, before the single-instance
/// lock (the parent already holds it) and before settings load.
pub fn run_helper_if_requested() -> Option<i32> {
    if std::env::args_os().nth(1).is_none_or(|a| a != HELPER_FLAG) {
        return None;
    }
    let input = match read_helper_request(std::io::stdin()) {
        Ok(input) => input,
        Err(e) => {
            openrecorder_engine::err_line!(
                "openrecorder: cannot read fallback prompt request: {e}"
            );
            return Some(2);
        }
    };
    let Some(req) = decode_request(&input) else {
        openrecorder_engine::err_line!("openrecorder: malformed fallback prompt request");
        return Some(2);
    };
    Some(run_helper_prompt(&req))
}

/// Record the prompt's answer, first one wins. `quit_event_loop`
/// is not instantaneous: a queued window-close (or second click)
/// can still be dispatched after a button answered, and it must
/// not overwrite the decision the user already made — a Yes
/// flipping to the close mapping (No/Cancel) would discard work
/// the user just confirmed keeping.
fn record_answer(answer: &std::cell::Cell<Option<i32>>, code: i32) {
    if answer.get().is_none() {
        answer.set(Some(code));
    }
}

fn run_helper_prompt(req: &HelperRequest) -> i32 {
    // The helper is a fresh process: the parent's chrome-dark
    // snapshot does not cross the spawn, and both binaries return
    // from `run_helper_if_requested` before their own
    // `init_chrome_dark`. Snapshot here so the caption follows the
    // system theme like every other window.
    crate::strips::init_chrome_dark();
    let form = match FallbackPromptForm::new() {
        Ok(form) => form,
        Err(e) => {
            openrecorder_engine::err_line!("openrecorder: cannot create fallback prompt: {e}");
            return 1;
        }
    };
    crate::bind_chrome_dark!(form);
    form.set_window_title(req.title.clone().into());
    form.set_mode(req.mode);
    form.set_body_text(req.text.clone().into());
    form.set_path_text(req.initial_path.clone().into());
    form.set_default_no(req.default_no);

    let answer = std::rc::Rc::new(std::cell::Cell::new(None::<i32>));
    {
        let answer = answer.clone();
        form.on_answered(move |code| {
            record_answer(&answer, code);
            let _ = slint::quit_event_loop();
        });
    }
    {
        // Window-manager close (the caption X is wired in Slint;
        // this covers WM-driven close of the no-frame window).
        let answer = answer.clone();
        let mode = req.mode;
        form.window().on_close_requested(move || {
            record_answer(
                &answer,
                match mode {
                    0 => 0,
                    1 => 2,
                    _ => 3,
                },
            );
            let _ = slint::quit_event_loop();
            slint::CloseRequestResponse::HideWindow
        });
    }
    if form.show().is_err() {
        openrecorder_engine::err_line!("openrecorder: cannot show fallback prompt");
        return 1;
    }
    form.invoke_focus_primary();
    if let Err(e) = slint::run_event_loop() {
        openrecorder_engine::err_line!("openrecorder: fallback prompt event loop failed: {e}");
        return 1;
    }
    match answer.get().and_then(FallbackResult::from_code) {
        Some(FallbackResult::Ok) if req.mode == 3 => {
            openrecorder_engine::out_line!("result=path");
            openrecorder_engine::out_line!("{}", escape(form.get_path_text().as_str()));
            0
        }
        Some(result) => {
            openrecorder_engine::out_line!("result={}", result.as_str());
            0
        }
        None => {
            openrecorder_engine::err_line!(
                "openrecorder: fallback prompt closed without an answer"
            );
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_round_trips_arbitrary_text() {
        let req = HelperRequest {
            mode: 2,
            title: "Confirmation\nwith newline".to_string(),
            text: "Are you sure? \\ Changes\r\nnot saved! = yes".to_string(),
            initial_path: "/tmp/some dir/macro.mcr".to_string(),
            default_no: true,
        };
        assert_eq!(decode_request(&encode_request(&req)), Some(req));
    }

    #[test]
    fn decode_rejects_garbage() {
        assert_eq!(decode_request(""), None);
        assert_eq!(decode_request("mode=9\ntitle=x\n"), None);
        assert_eq!(decode_request("bogus=1\nmode=0\n"), None);
        assert_eq!(decode_request("mode=abc\n"), None);
        assert_eq!(decode_request("mode=1\ndefault_no=yes\n"), None);
        // A request without the field (older helper pairing) keeps
        // the Yes default.
        assert!(!decode_request("mode=1\n").unwrap().default_no);
    }

    #[test]
    fn result_codes_match_slint() {
        for (code, result) in [
            (0, FallbackResult::Ok),
            (1, FallbackResult::Yes),
            (2, FallbackResult::No),
            (3, FallbackResult::Cancel),
        ] {
            assert_eq!(FallbackResult::from_code(code), Some(result));
            assert_eq!(FallbackResult::from_str(result.as_str()), Some(result));
        }
        assert_eq!(FallbackResult::from_code(4), None);
    }

    #[test]
    fn portal_file_interfaces_parse() {
        // Real backend files (gtk.portal, kde.portal, …) declare
        // only the implementation interface name.
        assert!(portal_file_declares_file_chooser(
            "[portal]\nDBusName=org.freedesktop.impl.portal.desktop.gtk\n\
             Interfaces=org.freedesktop.impl.portal.FileChooser;org.freedesktop.impl.portal.Print;\n"
        ));
        assert!(portal_file_declares_file_chooser(
            "Interfaces=org.freedesktop.portal.FileChooser;\n"
        ));
        assert!(!portal_file_declares_file_chooser(
            "[portal]\nInterfaces=org.freedesktop.impl.portal.ScreenCast;\n"
        ));
        assert!(!portal_file_declares_file_chooser(""));
    }

    /// The backend scan runs synchronously on the first file
    /// prompt. A huge/corrupt `.portal` file must not be loaded
    /// whole: past the cap it counts as unreadable (the existing
    /// verdict for a file that cannot be read), rejected whole
    /// rather than parsed from a prefix.
    #[test]
    fn portal_backend_scan_rejects_oversized_file() {
        let dir = std::env::temp_dir().join(format!(
            "openrecorder-portal-oversized-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("gtk.portal");
        let declares = "[portal]\nInterfaces=org.freedesktop.impl.portal.FileChooser;\n";
        std::fs::write(&path, declares).unwrap();
        assert!(portal_backend_declares_file_chooser_in(
            std::slice::from_ref(&dir)
        ));
        let mut oversized = String::from(declares);
        oversized.push_str(&"#".repeat(300 * 1024));
        std::fs::write(&path, oversized).unwrap();
        assert!(
            !portal_backend_declares_file_chooser_in(std::slice::from_ref(&dir)),
            "oversized .portal file is rejected whole, not parsed"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A FIFO squatting on a `.portal` path (e.g. in the per-user
    /// portals dir) must not block the first file prompt waiting
    /// for a writer; it counts as unreadable, like a directory.
    #[cfg(unix)]
    #[test]
    fn portal_backend_scan_skips_fifo() {
        let dir =
            std::env::temp_dir().join(format!("openrecorder-portal-fifo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("gtk.portal");
        if std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .is_ok_and(|s| s.success())
        {
            assert!(!portal_backend_declares_file_chooser_in(
                std::slice::from_ref(&dir)
            ));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The backend scan runs synchronously on the first file
    /// prompt, so a portals directory with a huge number of
    /// entries (the per-user dir is writable) must not be scanned
    /// whole: past the entry cap the directory counts as declaring
    /// nothing — the fallback prompt answers instead — while a
    /// normal directory after it is still honoured.
    #[test]
    fn portal_backend_scan_skips_oversized_directory() {
        let base = std::env::temp_dir().join(format!(
            "openrecorder-portal-oversized-dir-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let crowded = base.join("crowded");
        let normal = base.join("normal");
        std::fs::create_dir_all(&crowded).unwrap();
        std::fs::create_dir_all(&normal).unwrap();
        let declares = "[portal]\nInterfaces=org.freedesktop.impl.portal.FileChooser;\n";
        std::fs::write(crowded.join("gtk.portal"), declares).unwrap();
        for i in 0..PORTAL_BACKEND_DIR_MAX_ENTRIES - 1 {
            std::fs::write(crowded.join(format!("junk{i}.portal")), "[portal]\n").unwrap();
        }
        assert!(
            portal_backend_declares_file_chooser_in(std::slice::from_ref(&crowded)),
            "a directory exactly at the entry cap is still scanned"
        );
        std::fs::write(crowded.join("one-too-many.portal"), "[portal]\n").unwrap();
        assert!(
            !portal_backend_declares_file_chooser_in(std::slice::from_ref(&crowded)),
            "oversized portals directory is skipped whole, not scanned"
        );
        std::fs::write(normal.join("gtk.portal"), declares).unwrap();
        assert!(portal_backend_declares_file_chooser_in(&[crowded, normal]));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Probe against a private bus: a fake portal answering the
    /// FileChooser `version` property counts as alive; a bus with
    /// no portal service at all does not. Skips where dbus-daemon
    /// is unavailable.
    #[cfg(target_os = "linux")]
    #[test]
    fn portal_probe_against_private_bus() {
        use std::io::{BufRead, BufReader};

        struct FakeFileChooser;
        #[zbus::interface(name = "org.freedesktop.portal.FileChooser")]
        impl FakeFileChooser {
            // The real portal property is lowercase `version`.
            #[zbus(property, name = "version")]
            fn version(&self) -> u32 {
                4
            }
        }

        let Ok(mut daemon) = std::process::Command::new("dbus-daemon")
            .args([
                "--session",
                "--print-address=1",
                "--print-pid=1",
                "--nofork",
            ])
            .stdout(std::process::Stdio::piped())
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

        // No portal on the bus: probe must say no (not hang).
        assert!(!portal_file_chooser_answers_at(Some(&address)));

        let _server = zbus::blocking::connection::Builder::address(address.as_str())
            .unwrap()
            .name("org.freedesktop.portal.Desktop")
            .unwrap()
            .serve_at("/org/freedesktop/portal/desktop", FakeFileChooser)
            .unwrap()
            .build()
            .unwrap();
        assert!(portal_file_chooser_answers_at(Some(&address)));

        let _ = daemon.kill();
    }

    /// A bus peer that accepts the socket and then stalls — during
    /// SASL auth, mid-line, or on the bus `Hello` after auth —
    /// must fail the probe at the deadline instead of freezing
    /// the UI thread: `method_timeout` never covered `build()`.
    /// The fake server also pins that expiry closes the socket
    /// (it observes EOF), so no connection or thread leaks.
    #[cfg(target_os = "linux")]
    #[test]
    fn portal_probe_times_out_on_hanging_bus() {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::os::unix::net::UnixListener;

        for mode in ["auth", "partial-auth", "hello"] {
            let dir = std::env::temp_dir().join(format!(
                "openrecorder-portal-hang-{mode}-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let socket = dir.join("bus.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            let server = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                // A client that never closes must fail this test,
                // not hang it.
                stream
                    .set_read_timeout(Some(std::time::Duration::from_secs(10)))
                    .unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                assert!(line.contains("AUTH"), "{mode}: {line:?}");
                match mode {
                    "auth" => {}
                    "partial-auth" => {
                        // Half an OK line, then silence: the
                        // handshake reader buffers and waits.
                        stream.write_all(b"OK 0123456789abcdef").unwrap();
                    }
                    "hello" => {
                        stream
                            .write_all(b"OK 0123456789abcdef0123456789abcdef\r\n")
                            .unwrap();
                        // Answer fd negotiation, then stall on the
                        // pipelined Hello that follows BEGIN.
                        loop {
                            line.clear();
                            if reader.read_line(&mut line).unwrap() == 0 {
                                break;
                            }
                            if line.starts_with("NEGOTIATE_UNIX_FD") {
                                stream.write_all(b"AGREE_UNIX_FD\r\n").unwrap();
                            }
                            if line.starts_with("BEGIN") {
                                break;
                            }
                        }
                    }
                    _ => unreachable!(),
                }
                // True once the client socket closes (EOF); a read
                // timeout means the probe leaked the connection.
                let mut rest = Vec::new();
                reader.read_to_end(&mut rest).is_ok()
            });

            let address = format!("unix:path={}", socket.display());
            let started = std::time::Instant::now();
            let answers = portal_file_chooser_answers_within(
                Some(&address),
                std::time::Duration::from_millis(300),
            );
            let elapsed = started.elapsed();
            assert!(!answers, "{mode}: hanging bus must not answer");
            assert!(
                elapsed >= std::time::Duration::from_millis(250),
                "{mode}: probe returned before its deadline ({elapsed:?})"
            );
            assert!(
                elapsed < std::time::Duration::from_secs(5),
                "{mode}: probe outlived its deadline ({elapsed:?})"
            );
            assert!(
                server.join().unwrap(),
                "{mode}: deadline expiry must close the socket"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// A helper whose request write failed is killed AND reaped —
    /// dropping the `Child` alone would leave a zombie (dead
    /// helper) or an orphan prompt (live one) behind.
    #[cfg(unix)]
    #[test]
    fn reap_failed_helper_kills_and_reaps() {
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        reap_failed_helper(&mut child);
        assert!(
            child.try_wait().unwrap().is_some(),
            "reaped helper must report an exit status, not linger"
        );
    }

    #[test]
    fn expand_tilde_expands_home_prefix_only() {
        let home = OsStr::new("/home/tester");
        assert_eq!(expand_tilde("~", Some(home)), PathBuf::from("/home/tester"));
        assert_eq!(
            expand_tilde("~/macro.mcr", Some(home)),
            PathBuf::from("/home/tester/macro.mcr")
        );
        assert_eq!(
            expand_tilde("~/a b/c.mcr", Some(home)),
            PathBuf::from("/home/tester/a b/c.mcr")
        );
        // Not expanded: ~user, mid-path ~, plain relative/absolute.
        for p in [
            "~other/macro.mcr",
            "x/~/macro.mcr",
            "macro.mcr",
            "./~/m.mcr",
            "/abs/m.mcr",
        ] {
            assert_eq!(expand_tilde(p, Some(home)), PathBuf::from(p), "{p}");
        }
        // No HOME (or empty) leaves the typed path untouched.
        assert_eq!(expand_tilde("~/m.mcr", None), PathBuf::from("~/m.mcr"));
        assert_eq!(
            expand_tilde("~/m.mcr", Some(OsStr::new(""))),
            PathBuf::from("~/m.mcr")
        );
        // A relative HOME counts as missing too: expanding would
        // root the typed path under the launch cwd.
        for rel in ["home/tester", ".", ".."] {
            assert_eq!(
                expand_tilde("~/m.mcr", Some(OsStr::new(rel))),
                PathBuf::from("~/m.mcr"),
                "{rel}"
            );
            assert_eq!(
                expand_tilde("~", Some(OsStr::new(rel))),
                PathBuf::from("~"),
                "{rel}"
            );
        }
    }

    #[test]
    fn portal_probe_dirs_skip_relative_home_and_xdg_entries() {
        let dirs = portal_probe_dirs(
            "dbus-1/services",
            Some(OsStr::new("/opt/share:relative/share")),
            Some(OsStr::new("home/tester")),
        );
        assert_eq!(
            dirs,
            vec![
                PathBuf::from("/usr/share/dbus-1/services"),
                PathBuf::from("/usr/local/share/dbus-1/services"),
                PathBuf::from("/opt/share/dbus-1/services"),
            ]
        );
        // Absolute HOME still contributes its per-user dir.
        let dirs = portal_probe_dirs("dbus-1/services", None, Some(OsStr::new("/home/tester")));
        assert_eq!(
            dirs.last(),
            Some(&PathBuf::from("/home/tester/.local/share/dbus-1/services"))
        );
    }

    /// Every probe dir is stat'ed — and, for the backend scan,
    /// enumerated — synchronously on the first file prompt, so
    /// the number of `$XDG_DATA_DIRS` dirs honoured is bounded
    /// just like each directory's entries: a huge list must not
    /// stall that prompt probing dir after dir. Duplicates
    /// (including of the hardcoded system dirs, which real
    /// `XDG_DATA_DIRS` values repeat) never change an `any()`
    /// verdict, so they do not consume the budget; the per-user
    /// dir is always retained, however long the list is.
    #[test]
    fn portal_probe_dirs_bound_xdg_dir_count() {
        // 200 unique entries: the first 64 are honoured, the
        // tail is dropped, and HOME still comes last.
        let xdg = (0..200)
            .map(|i| format!("/data{i}/share"))
            .collect::<Vec<_>>()
            .join(":");
        let dirs = portal_probe_dirs(
            "xdg-desktop-portal/portals",
            Some(OsStr::new(&xdg)),
            Some(OsStr::new("/home/tester")),
        );
        assert_eq!(dirs.len(), 2 + 64 + 1, "{dirs:?}");
        assert!(dirs.contains(&PathBuf::from("/data63/share/xdg-desktop-portal/portals")));
        assert!(!dirs.contains(&PathBuf::from("/data64/share/xdg-desktop-portal/portals")));
        assert_eq!(
            dirs.last(),
            Some(&PathBuf::from(
                "/home/tester/.local/share/xdg-desktop-portal/portals"
            ))
        );

        // Duplicates neither repeat a probe nor eat the budget:
        // a real dir after a flood of repeats is still honoured.
        let mut entries = vec!["/usr/share"; 500];
        entries.extend(vec!["/opt/share"; 500]);
        entries.push("/real/share");
        let dirs = portal_probe_dirs(
            "dbus-1/services",
            Some(OsStr::new(&entries.join(":"))),
            None,
        );
        assert_eq!(
            dirs,
            vec![
                PathBuf::from("/usr/share/dbus-1/services"),
                PathBuf::from("/usr/local/share/dbus-1/services"),
                PathBuf::from("/opt/share/dbus-1/services"),
                PathBuf::from("/real/share/dbus-1/services"),
            ]
        );
    }

    /// The zenity probe runs synchronously on the first prompt
    /// (message or file), stat'ing every `PATH` entry, so the
    /// number of entries honoured is bounded just like the
    /// portal probe dirs: a huge `PATH` must not stall that
    /// prompt probing dir after dir. Duplicates never change an
    /// `any()` verdict, so they neither repeat a probe nor eat
    /// the budget; entries past the caps are dropped and the
    /// fallback prompt answers, the same verdict as zenity
    /// being absent.
    #[test]
    fn zenity_probe_dirs_bound_path_entries() {
        // 1000 unique entries: only the first
        // ZENITY_PATH_MAX_DIRS are probed, the tail is dropped.
        let path = (0..1000)
            .map(|i| format!("/bin{i}"))
            .collect::<Vec<_>>()
            .join(":");
        let dirs = zenity_probe_dirs(OsStr::new(&path));
        assert_eq!(dirs.len(), ZENITY_PATH_MAX_DIRS, "{dirs:?}");
        assert!(dirs.contains(&PathBuf::from(format!(
            "/bin{}/zenity",
            ZENITY_PATH_MAX_DIRS - 1
        ))));
        assert!(!dirs.contains(&PathBuf::from(format!("/bin{ZENITY_PATH_MAX_DIRS}/zenity"))));

        // Duplicates neither repeat a probe nor eat the budget:
        // a real dir after a flood of repeats is still honoured.
        let mut entries = vec!["/usr/bin"; 500];
        entries.extend(vec!["/opt/bin"; 500]);
        entries.push("/real/bin");
        let dirs = zenity_probe_dirs(OsStr::new(&entries.join(":")));
        assert_eq!(
            dirs,
            vec![
                PathBuf::from("/usr/bin/zenity"),
                PathBuf::from("/opt/bin/zenity"),
                PathBuf::from("/real/bin/zenity"),
            ]
        );

        // The total entries scanned is bounded too, so an
        // endless duplicate flood cannot stall the scan itself
        // before a later real dir is ever reached.
        let mut entries = vec!["/usr/bin"; ZENITY_PATH_MAX_ENTRIES + 1];
        entries.push("/real/bin");
        let dirs = zenity_probe_dirs(OsStr::new(&entries.join(":")));
        assert_eq!(dirs, vec![PathBuf::from("/usr/bin/zenity")]);
    }

    /// Verdicts are unchanged for ordinary `PATH` values: an
    /// executable `zenity` file is found, a non-executable file
    /// or a directory of that name is not, and no `PATH` at all
    /// is not found.
    #[cfg(unix)]
    #[test]
    fn zenity_in_path_value_verdicts() {
        use std::os::unix::fs::PermissionsExt;

        let base =
            std::env::temp_dir().join(format!("openrecorder-zenity-path-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let bin = base.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let zenity = bin.join("zenity");
        std::fs::write(&zenity, "#!/bin/sh\n").unwrap();
        let path = OsStr::new(bin.as_os_str());
        assert!(
            !zenity_in_path_value(Some(path)),
            "non-executable file does not count"
        );
        std::fs::set_permissions(&zenity, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(zenity_in_path_value(Some(path)));
        assert!(!zenity_in_path_value(None));
        assert!(!zenity_in_path_value(Some(OsStr::new("/nonexistent/bin"))));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn failure_log_appends_and_rotates() {
        let dir = std::env::temp_dir().join(format!(
            "openrecorder-fallback-log-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("nested").join("fallback-prompt.log");
        let req = HelperRequest {
            mode: 1,
            title: "Confirm\nSave".to_string(),
            text: "secret macro text".to_string(),
            initial_path: "/secret/path".to_string(),
            default_no: false,
        };
        let line = format_failure_log(123, &req, "spawn failed: no\nsuch file");
        // Single line, escaped, and the prompt body/path never log.
        assert!(!line.contains('\n'), "{line}");
        assert!(line.contains("ts=123 mode=1"), "{line}");
        assert!(!line.contains("secret"), "{line}");
        append_failure_log(&path, &line);
        append_failure_log(&path, "second");
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 2, "{text}");
        // Past the cap the log restarts instead of growing forever.
        std::fs::write(&path, "x".repeat(300 * 1024)).unwrap();
        append_failure_log(&path, "fresh");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "fresh\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The log path is app-chosen, never user-chosen, so nothing
    /// already sitting there may be written through: a symlink (or
    /// hard link) at `fallback-prompt.log` pointing at a user file
    /// must not have that file appended to — or, past the size cap,
    /// truncated away — and a FIFO there must not park the failure
    /// path waiting for a reader. A fresh log is owner-only, like
    /// the JSON stores beside it.
    #[cfg(unix)]
    #[test]
    fn failure_log_never_writes_through_links_or_non_regular() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = std::env::temp_dir().join(format!(
            "openrecorder-fallback-log-link-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("fallback-prompt.log");

        // Fresh log: created owner-only.
        append_failure_log(&log, "first");
        let mode = std::fs::metadata(&log).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "fresh log mode {mode:o}");

        // A loose-mode log from an older build is tightened.
        std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o644)).unwrap();
        append_failure_log(&log, "second");
        let mode = std::fs::metadata(&log).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "tightened log mode {mode:o}");
        std::fs::remove_file(&log).unwrap();

        // Symlink to a small user file: no append through it.
        let small = dir.join("small.txt");
        std::fs::write(&small, "keep me\n").unwrap();
        symlink(&small, &log).unwrap();
        append_failure_log(&log, "must not land");
        assert_eq!(std::fs::read_to_string(&small).unwrap(), "keep me\n");
        std::fs::remove_file(&log).unwrap();

        // Symlink to a user file past the cap: no truncation.
        let big = dir.join("big.txt");
        std::fs::write(&big, "y".repeat(300 * 1024)).unwrap();
        symlink(&big, &log).unwrap();
        append_failure_log(&log, "must not land");
        assert_eq!(std::fs::metadata(&big).unwrap().len(), 300 * 1024);
        std::fs::remove_file(&log).unwrap();

        // Hard link: the other name's file is not ours to rewrite.
        let linked = dir.join("linked.txt");
        std::fs::write(&linked, "keep me too\n").unwrap();
        std::fs::hard_link(&linked, &log).unwrap();
        append_failure_log(&log, "must not land");
        assert_eq!(std::fs::read_to_string(&linked).unwrap(), "keep me too\n");
        std::fs::remove_file(&log).unwrap();

        // FIFO: refused outright instead of blocking on open.
        let fifo = dir.join("fifo");
        assert!(std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success());
        symlink(&fifo, &log).unwrap();
        append_failure_log(&log, "must not land");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A log an older build minted under an extreme umask
    /// (`0000`/`0400`), or left read-only by a recursive chmod
    /// or backup restore (`0444`), cannot be reopened for
    /// append by its owner: every later failure record was
    /// silently dropped, forever, until the file was removed
    /// by hand — the group/other tightening never fired
    /// because it runs after the open that already failed.
    /// Such a pre-existing regular log owned by the effective
    /// user must be healed to exactly `0600` (owner read/write
    /// restored, group/other never granted) and the record
    /// must land. A write-only log is stricter but usable, so
    /// it keeps its mode; a symlink or hard link to an
    /// unwritable file is neither healed nor appended to.
    #[cfg(unix)]
    #[test]
    fn failure_log_heals_preexisting_unwritable_mode() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = std::env::temp_dir().join(format!(
            "openrecorder-fallback-log-heal-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("fallback-prompt.log");
        let mode_of = |path: &std::path::Path| {
            std::fs::symlink_metadata(path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777
        };

        for mode in [0o000u32, 0o400, 0o444] {
            std::fs::write(&log, "old\n").unwrap();
            std::fs::set_permissions(&log, std::fs::Permissions::from_mode(mode)).unwrap();
            append_failure_log(&log, "new");
            assert_eq!(mode_of(&log), 0o600, "pre-existing {mode:o} log not healed");
            assert_eq!(
                std::fs::read_to_string(&log).unwrap(),
                "old\nnew\n",
                "pre-existing {mode:o} log record dropped"
            );
            std::fs::remove_file(&log).unwrap();
        }

        // Write-only: appends already land, so the stricter
        // mode is preserved untouched.
        std::fs::write(&log, "old\n").unwrap();
        std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o200)).unwrap();
        append_failure_log(&log, "new");
        assert_eq!(mode_of(&log), 0o200, "write-only log mode changed");
        std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "old\nnew\n");
        std::fs::remove_file(&log).unwrap();

        // Symlink to an unwritable user file: the target is
        // neither healed through the link nor appended to.
        let victim = dir.join("victim.txt");
        std::fs::write(&victim, "keep me\n").unwrap();
        std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o400)).unwrap();
        symlink(&victim, &log).unwrap();
        append_failure_log(&log, "must not land");
        assert_eq!(mode_of(&victim), 0o400, "symlink target healed");
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep me\n");
        std::fs::remove_file(&log).unwrap();
        std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o600)).unwrap();

        // Hard link: the other name's file is not ours to heal
        // or rewrite, even when it is unwritable.
        let linked = dir.join("linked.txt");
        std::fs::write(&linked, "keep me too\n").unwrap();
        std::fs::hard_link(&linked, &log).unwrap();
        std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o400)).unwrap();
        append_failure_log(&log, "must not land");
        assert_eq!(mode_of(&linked), 0o400, "hard-linked log healed");
        assert_eq!(std::fs::read_to_string(&linked).unwrap(), "keep me too\n");
        std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o600)).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Child half of
    /// [`fresh_failure_log_survives_extreme_umask`]: runs only
    /// when the parent test re-execs this binary with the target
    /// directory and umask in the environment (umask is
    /// process-wide, so setting it in-process would race the
    /// parallel tests). Without the environment it is a no-op.
    #[cfg(unix)]
    #[test]
    fn extreme_umask_failure_log_child() {
        let (Ok(dir), Ok(mask)) = (
            std::env::var("OMR_UI_EXTREME_UMASK_FALLBACK_LOG_CHILD_DIR"),
            std::env::var("OMR_UI_EXTREME_UMASK_FALLBACK_LOG_CHILD_MASK"),
        ) else {
            return;
        };
        let mask = u32::from_str_radix(&mask, 8).unwrap();
        // SAFETY: umask has no preconditions; this process runs
        // only this test (the parent passes `--exact`).
        unsafe { libc::umask(mask as libc::mode_t) };
        let log = Path::new(&dir).join("fallback-prompt.log");
        // The second append reopens the file the first created:
        // a `0000`/`0400` mint refuses that open for a non-root
        // owner, silently dropping every later failure record.
        append_failure_log(&log, "first");
        append_failure_log(&log, "second");
    }

    /// The fresh log's requested `0600` creation mode is masked
    /// by the process umask: under an extreme umask (`0777`, or
    /// `0277` stripping owner write) it landed `0000`/`0400`.
    /// The first record still landed through the creating fd —
    /// and the group/other tightening never fired, since
    /// `0000`/`0400` grant nothing to group/other — but every
    /// later append failed to reopen it and was silently
    /// dropped, so the failure log died after its first entry
    /// until removed by hand. A log this call creates must land
    /// exactly `0600`. (Assertions are on mode bits: as root the
    /// reopen succeeds regardless.)
    #[cfg(unix)]
    #[test]
    fn fresh_failure_log_survives_extreme_umask() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!(
            "openrecorder-fallback-log-umask-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        for mask in [0o777u32, 0o277] {
            let dir = root.join(format!("mask-{mask:o}"));
            std::fs::create_dir_all(&dir).unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "fallback_prompt::tests::extreme_umask_failure_log_child",
                    "--nocapture",
                ])
                .env("OMR_UI_EXTREME_UMASK_FALLBACK_LOG_CHILD_DIR", &dir)
                .env(
                    "OMR_UI_EXTREME_UMASK_FALLBACK_LOG_CHILD_MASK",
                    format!("{mask:o}"),
                )
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "failure log under umask {mask:o} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let log = dir.join("fallback-prompt.log");
            let mode = std::fs::symlink_metadata(&log)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "failure log under umask {mask:o}");
            assert_eq!(
                std::fs::read_to_string(&log).unwrap(),
                "first\nsecond\n",
                "failure log under umask {mask:o}"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn escape_unescape_round_trip() {
        for s in ["", "plain", "a\\nb", "line1\nline2\r\n", "trailing\\"] {
            assert_eq!(unescape(&escape(s)), s);
        }
        // Other control characters (NUL, ESC, TAB, DEL, C1) must not
        // travel raw: the same escaping feeds the failure log, where
        // a raw ESC would inject terminal sequences when the log is
        // viewed, and the helper window title/body.
        let controls = "a\u{0}\u{1b}[31m\t\u{7f}\u{85}b";
        let escaped = escape(controls);
        assert!(
            !escaped.chars().any(|c| c.is_control()),
            "escaped form must contain no raw controls: {escaped:?}"
        );
        assert_eq!(unescape(&escaped), controls);
        // A literal `\u{...}` in the original text stays literal.
        assert_eq!(unescape(&escape(r"\u{1b}")), r"\u{1b}");
    }

    #[test]
    fn message_request_bounds_huge_title_and_body() {
        // Macro-supplied MESSAGE BOX / IF MESSAGE text is unbounded
        // in the .mcr; handing megabytes to the helper's fixed-size
        // wrapped Text stalls layout (and can OOM the helper, which
        // resolves the prompt as Cancel/No). The request must cap
        // display strings, mark the truncation, and keep the prefix.
        let req = message_request(
            &"t".repeat(10_000),
            &"é".repeat(100_000),
            FallbackButtons::YesNo,
            false,
        );
        assert_eq!(req.title.chars().count(), MAX_TITLE_CHARS);
        assert!(req.title.ends_with('…'), "{}", &req.title[..32]);
        assert_eq!(req.text.chars().count(), MAX_BODY_CHARS);
        assert!(req.text.ends_with('…'));
        assert!(req.text.starts_with('é'));
        // At/under the cap nothing changes (no spurious ellipsis).
        let exact = "x".repeat(MAX_BODY_CHARS);
        let req = message_request("Title", &exact, FallbackButtons::Ok, false);
        assert_eq!(req.title, "Title");
        assert_eq!(req.text, exact);
    }

    #[test]
    fn file_request_bounds_display_but_not_initial_path() {
        // Title/hint are display-only and capped like message text;
        // the initial path is never truncated — a silently shortened
        // path could save/open the wrong file.
        let initial = format!("/{}/macro.mcr", "d".repeat(10_000));
        let req = file_request(&"t".repeat(10_000), &"h".repeat(10_000), &initial);
        assert_eq!(req.title.chars().count(), MAX_TITLE_CHARS);
        assert_eq!(req.text.chars().count(), MAX_BODY_CHARS);
        assert_eq!(req.initial_path, initial);
    }

    #[test]
    fn request_escapes_controls_and_bidi_for_display() {
        // The wire escaping only protects the pipe/log: the helper
        // unescapes back to the original before setting the caption
        // and body, so display-bound text must itself carry no raw
        // control or bidi override that could forge/reorder the
        // prompt's wording. A title is one line; a body keeps its
        // real newlines, tabs and CRLF pairs.
        let req = message_request(
            "Confirm\nSave\t\u{1b}[31m\u{202e}x",
            "line1\nline2\r\n\ttab\rlone\u{0}\u{1b}[31m\u{202e}\u{2066}\u{2028}\u{200b}\u{feff}end",
            FallbackButtons::YesNo,
            false,
        );
        assert_eq!(req.title, "Confirm\\nSave\\t\\u{1b}[31m\\u{202e}x");
        assert_eq!(
            req.text,
            "line1\nline2\r\n\ttab\\rlone\\u{0}\\u{1b}[31m\\u{202e}\\u{2066}\\u{2028}\\u{200b}\\u{feff}end"
        );
        // Ordinary text (incl. joiner sequences) renders unchanged.
        let req = message_request(
            "Title",
            "plain \u{1f468}\u{200d}\u{1f469} text",
            FallbackButtons::Ok,
            false,
        );
        assert_eq!(req.title, "Title");
        assert_eq!(req.text, "plain \u{1f468}\u{200d}\u{1f469} text");
        // The shared invisible set beyond the older bidi/zero-
        // width subset escapes too — tag chars, blank
        // placeholders outside their script, stray variation
        // selectors, the soft hyphen and the remaining default-
        // ignorables — in title and body alike, and an isolated
        // joiner escapes; script-context spelling (flag
        // sequence, braille spacing, Hangul filler, selector
        // after a base, joining ZWNJ) renders as written.
        let req = message_request(
            "Safe\u{e0067}\u{3164}\u{2800}\u{fe0f} \u{2065}\u{00ad}txt \u{200d} x",
            "body\u{e0067}\u{3164}\u{2800}\u{fe0f} \u{2065}\u{00ad}text",
            FallbackButtons::Ok,
            false,
        );
        assert_eq!(
            req.title,
            "Safe\\u{e0067}\\u{3164}\\u{2800}\\u{fe0f} \\u{2065}\\u{ad}txt \\u{200d} x"
        );
        assert_eq!(
            req.text,
            "body\\u{e0067}\\u{3164}\\u{2800}\\u{fe0f} \\u{2065}\\u{ad}text"
        );
        let england = "\u{1f3f4}\u{e0067}\u{e0062}\u{e0065}\u{e006e}\u{e0067}\u{e007f}";
        let context = format!(
            "{england} \u{2801}\u{2800}\u{2803} \u{3131}\u{3164} \u{2764}\u{fe0f} \u{645}\u{6cc}\u{200c}\u{62e}"
        );
        let req = message_request(&context, &context, FallbackButtons::Ok, false);
        assert_eq!(req.title, context);
        assert_eq!(req.text, context);
        // The cap bounds the escaped form the form lays out, not
        // just the raw input: control-heavy text cannot expand
        // past the cap through escaping.
        let req = message_request(
            &"\u{1b}".repeat(10_000),
            &"\u{202e}".repeat(100_000),
            FallbackButtons::Ok,
            false,
        );
        assert!(
            req.title.chars().count() <= MAX_TITLE_CHARS,
            "{}",
            req.title.len()
        );
        assert!(
            req.text.chars().count() <= MAX_BODY_CHARS,
            "{}",
            req.text.len()
        );
        assert!(req.title.ends_with('…'));
        assert!(req.text.ends_with('…'));
        assert!(!req.title.contains('\u{1b}'));
        assert!(!req.text.contains('\u{202e}'));
        // The file hint gets the same display treatment, while the
        // initial path stays verbatim — it is a value to edit and
        // return, not display text, and altering it could open or
        // save the wrong file.
        let req = file_request("Open\u{202e}", "hint\u{1b}", "/tmp/a\nb\u{202e}.mcr");
        assert_eq!(req.title, "Open\\u{202e}");
        assert_eq!(req.text, "hint\\u{1b}");
        assert_eq!(req.initial_path, "/tmp/a\nb\u{202e}.mcr");
    }

    #[test]
    fn failure_log_line_has_no_raw_controls() {
        let req = HelperRequest {
            mode: 1,
            title: "Confirm\u{1b}[31m\nSave".to_string(),
            text: String::new(),
            initial_path: String::new(),
            default_no: false,
        };
        let line = format_failure_log(123, &req, "died\u{0}\u{1b}[0m");
        assert!(
            !line.chars().any(|c| c.is_control()),
            "log line must contain no raw controls: {line:?}"
        );
    }

    #[test]
    fn first_answer_wins_over_late_close() {
        // A button answer already given must not be overwritten by a
        // queued window-close (or second click) processed before the
        // event loop actually quits: Yes must stay Yes, not flip to
        // the close mapping (No/Cancel).
        let answer = std::cell::Cell::new(None::<i32>);
        record_answer(&answer, 1);
        record_answer(&answer, 2);
        assert_eq!(answer.get(), Some(1));
        let answer = std::cell::Cell::new(None::<i32>);
        record_answer(&answer, 3);
        record_answer(&answer, 1);
        assert_eq!(answer.get(), Some(3));
    }

    /// Reader that spews `remaining` bytes and records how many
    /// were actually consumed, so a test can prove the drain ran
    /// to EOF instead of stopping at the retention cap (stopping
    /// would leave the helper blocked on a full pipe).
    struct SpewReader {
        remaining: usize,
        consumed: std::rc::Rc<std::cell::Cell<usize>>,
    }

    impl Read for SpewReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = buf.len().min(self.remaining);
            buf[..n].fill(b'x');
            self.remaining -= n;
            self.consumed.set(self.consumed.get() + n);
            Ok(n)
        }
    }

    #[test]
    fn drain_capped_under_cap_is_unchanged() {
        let consumed = std::rc::Rc::new(std::cell::Cell::new(0));
        let drained = drain_capped(
            SpewReader {
                remaining: 10,
                consumed: consumed.clone(),
            },
            16,
        )
        .unwrap();
        assert_eq!(drained.retained, vec![b'x'; 10]);
        assert!(!drained.over_cap);
        assert_eq!(consumed.get(), 10);
    }

    #[test]
    fn drain_capped_at_cap_is_not_over() {
        let consumed = std::rc::Rc::new(std::cell::Cell::new(0));
        let drained = drain_capped(
            SpewReader {
                remaining: 16,
                consumed: consumed.clone(),
            },
            16,
        )
        .unwrap();
        assert_eq!(drained.retained, vec![b'x'; 16]);
        assert!(!drained.over_cap);
        assert_eq!(consumed.get(), 16);
    }

    #[test]
    fn drain_capped_over_cap_retains_head_and_drains_to_eof() {
        let consumed = std::rc::Rc::new(std::cell::Cell::new(0));
        let drained = drain_capped(
            SpewReader {
                remaining: 1_000_000,
                consumed: consumed.clone(),
            },
            16,
        )
        .unwrap();
        assert_eq!(drained.retained, vec![b'x'; 16]);
        assert!(drained.over_cap);
        // Every byte was consumed: the writer never blocks on a
        // full pipe just because retention stopped.
        assert_eq!(consumed.get(), 1_000_000);
    }

    #[test]
    fn helper_request_read_is_bounded() {
        // A huge/never-ending stdin must not be retained whole or
        // consumed to EOF: the read stops just past the cap and
        // the request is rejected, so the helper exits instead of
        // OOMing or parking on stdin forever.
        let consumed = std::rc::Rc::new(std::cell::Cell::new(0));
        let result = read_helper_request(SpewReader {
            remaining: HELPER_REQUEST_CAP + 1_000_000,
            consumed: consumed.clone(),
        });
        assert_eq!(
            result.map(|input| input.len()).unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
        assert!(
            consumed.get() <= HELPER_REQUEST_CAP + 1,
            "consumed {} bytes, cap is {HELPER_REQUEST_CAP}",
            consumed.get()
        );
    }

    #[test]
    fn helper_request_read_preserves_legitimate_requests() {
        // Normal request: unchanged, decodes to the same value.
        let req = file_request("Open", "hint", "/tmp/macro.mcr");
        let wire = encode_request(&req);
        let input = read_helper_request(std::io::Cursor::new(wire.as_bytes())).unwrap();
        assert_eq!(input, wire);
        assert_eq!(decode_request(&input), Some(req));
        // Exactly at the cap still fits (a ~1 MiB initial path is
        // the largest the parent's answer cap lets back through);
        // one byte past it is rejected whole, not truncated.
        let base = encode_request(&file_request("Open", "hint", ""));
        let pad = HELPER_REQUEST_CAP - base.len();
        let at_cap = encode_request(&file_request("Open", "hint", &"d".repeat(pad)));
        assert_eq!(at_cap.len(), HELPER_REQUEST_CAP);
        assert_eq!(
            read_helper_request(std::io::Cursor::new(at_cap.as_bytes())).unwrap(),
            at_cap
        );
        let over_cap = encode_request(&file_request("Open", "hint", &"d".repeat(pad + 1)));
        assert!(read_helper_request(std::io::Cursor::new(over_cap.as_bytes())).is_err());
        // Non-UTF-8 stdin keeps failing as before.
        assert!(read_helper_request(std::io::Cursor::new([0xff, 0xfe])).is_err());
    }
}
