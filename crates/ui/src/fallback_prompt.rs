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
//!   portal cannot answer (no session bus address, or no
//!   `org.freedesktop.portal.Desktop` D-Bus service file in the
//!   standard service dirs).
//!
//! `OPENRECORDER_FALLBACK_PROMPTS=1` forces the fallback on Linux
//! (testing / desktops where zenity exists but is broken). Windows
//! and macOS never take this path — their rfd backends are in-process
//! native dialogs.
//!
//! If the helper itself cannot run (spawn failure, no display), the
//! caller gets `None` and keeps the previous degraded answer
//! (Cancel / no file) with a stderr note — never worse than before.

use std::io::{Read, Write};
use std::path::PathBuf;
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
}

// ---------------------------------------------------------------------------
// Wire protocol: `key=escaped-value` lines. Escaping covers `\`, LF
// and CR so arbitrary prompt text / paths survive one line each.
// ---------------------------------------------------------------------------

fn escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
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

fn encode_request(req: &HelperRequest) -> String {
    format!(
        "mode={}\ntitle={}\ntext={}\ninitial={}\n",
        req.mode,
        escape(&req.title),
        escape(&req.text),
        escape(&req.initial_path)
    )
}

fn decode_request(input: &str) -> Option<HelperRequest> {
    let mut req = HelperRequest {
        mode: -1,
        title: String::new(),
        text: String::new(),
        initial_path: String::new(),
    };
    for line in input.lines() {
        let (key, value) = line.split_once('=')?;
        match key {
            "mode" => req.mode = value.parse().ok()?,
            "title" => req.title = unescape(value),
            "text" => req.text = unescape(value),
            "initial" => req.initial_path = unescape(value),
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
    *FOUND.get_or_init(|| {
        std::env::var_os("PATH").is_some_and(|path| {
            std::env::split_paths(&path).any(|dir| {
                let candidate = dir.join("zenity");
                candidate.is_file() && is_executable(&candidate)
            })
        })
    })
}

#[cfg(unix)]
fn is_executable(path: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(_path: &std::path::Path) -> bool {
    true
}

/// Whether the xdg-desktop-portal file dialog could plausibly
/// answer: a session bus to talk to and a portal service registered
/// on it. The service-file check covers the common "D-Bus session
/// exists but no portal installed" minimal-desktop case; a portal
/// that is installed but fails at runtime still degrades to rfd's
/// zenity fallback / `None` as before.
fn portal_plausible() -> bool {
    if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none_or(|v| v.is_empty()) {
        return false;
    }
    const SERVICE: &str = "org.freedesktop.portal.Desktop.service";
    let mut dirs: Vec<PathBuf> = vec![
        PathBuf::from("/usr/share/dbus-1/services"),
        PathBuf::from("/usr/local/share/dbus-1/services"),
    ];
    if let Some(xdg) = std::env::var_os("XDG_DATA_DIRS") {
        dirs.extend(std::env::split_paths(&xdg).map(|d| d.join("dbus-1/services")));
    }
    if let Some(home) = std::env::var_os("HOME") {
        dirs.push(PathBuf::from(home).join(".local/share/dbus-1/services"));
    }
    dirs.iter().any(|d| d.join(SERVICE).is_file())
}

/// Message prompts need the fallback when rfd's only Linux message
/// backend (`zenity`) is absent.
pub fn message_fallback_needed() -> bool {
    cfg!(target_os = "linux") && (forced() || !zenity_in_path())
}

/// File prompts need the fallback when neither rfd Linux backend
/// (portal, then zenity) can answer.
pub fn file_fallback_needed() -> bool {
    cfg!(target_os = "linux") && (forced() || (!zenity_in_path() && !portal_plausible()))
}

// ---------------------------------------------------------------------------
// Parent side: spawn the helper, block for its answer.
// ---------------------------------------------------------------------------

fn run_helper(req: &HelperRequest) -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    let mut child = Command::new(exe)
        .arg(HELPER_FLAG)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| eprintln!("openrecorder: cannot spawn fallback prompt helper: {e}"))
        .ok()?;
    child
        .stdin
        .take()?
        .write_all(encode_request(req).as_bytes())
        .ok()?;
    let output = child.wait_with_output().ok()?;
    if !output.status.success() {
        eprintln!(
            "openrecorder: fallback prompt helper exited with {}",
            output.status
        );
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

/// Show a fallback message prompt. `None` = helper could not run;
/// the caller keeps its previous degraded answer.
pub fn show_fallback_message(
    title: &str,
    text: &str,
    buttons: FallbackButtons,
) -> Option<FallbackResult> {
    let mode = match buttons {
        FallbackButtons::Ok => 0,
        FallbackButtons::YesNo => 1,
        FallbackButtons::YesNoCancel => 2,
    };
    let out = run_helper(&HelperRequest {
        mode,
        title: title.to_string(),
        text: text.to_string(),
        initial_path: String::new(),
    })?;
    let value = out.trim().strip_prefix("result=")?;
    FallbackResult::from_str(value)
}

/// Show the fallback file-path entry. Outer `None` = helper could
/// not run; inner `None` = user cancelled (or left the path empty).
pub fn show_fallback_file(title: &str, hint: &str, initial_path: &str) -> Option<Option<PathBuf>> {
    let out = run_helper(&HelperRequest {
        mode: 3,
        title: title.to_string(),
        text: hint.to_string(),
        initial_path: initial_path.to_string(),
    })?;
    let mut lines = out.lines();
    match lines.next()?.strip_prefix("result=")? {
        "cancel" => Some(None),
        "path" => {
            let path = unescape(lines.next().unwrap_or(""));
            let path = path.trim();
            if path.is_empty() {
                Some(None)
            } else {
                Some(Some(PathBuf::from(path)))
            }
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Helper side: `--fallback-prompt` process entry.
// ---------------------------------------------------------------------------

/// If this process was spawned as the fallback-prompt helper, run
/// the prompt and return the exit code; otherwise `None`. Both
/// binaries call this first in `main`, before the single-instance
/// lock (the parent already holds it) and before settings load.
pub fn run_helper_if_requested() -> Option<i32> {
    if std::env::args_os().nth(1).is_none_or(|a| a != HELPER_FLAG) {
        return None;
    }
    let mut input = String::new();
    if std::io::stdin().read_to_string(&mut input).is_err() {
        return Some(2);
    }
    let Some(req) = decode_request(&input) else {
        eprintln!("openrecorder: malformed fallback prompt request");
        return Some(2);
    };
    Some(run_helper_prompt(&req))
}

fn run_helper_prompt(req: &HelperRequest) -> i32 {
    let form = match FallbackPromptForm::new() {
        Ok(form) => form,
        Err(e) => {
            eprintln!("openrecorder: cannot create fallback prompt: {e}");
            return 1;
        }
    };
    form.set_window_title(req.title.clone().into());
    form.set_mode(req.mode);
    form.set_body_text(req.text.clone().into());
    form.set_path_text(req.initial_path.clone().into());

    let answer = std::rc::Rc::new(std::cell::Cell::new(None::<i32>));
    {
        let answer = answer.clone();
        form.on_answered(move |code| {
            answer.set(Some(code));
            let _ = slint::quit_event_loop();
        });
    }
    {
        // Window-manager close (the caption X is wired in Slint;
        // this covers WM-driven close of the no-frame window).
        let answer = answer.clone();
        let mode = req.mode;
        form.window().on_close_requested(move || {
            answer.set(Some(match mode {
                0 => 0,
                1 => 2,
                _ => 3,
            }));
            let _ = slint::quit_event_loop();
            slint::CloseRequestResponse::HideWindow
        });
    }
    if form.show().is_err() {
        eprintln!("openrecorder: cannot show fallback prompt");
        return 1;
    }
    form.invoke_focus_primary();
    if slint::run_event_loop().is_err() {
        return 1;
    }
    match answer.get().and_then(FallbackResult::from_code) {
        Some(FallbackResult::Ok) if req.mode == 3 => {
            println!("result=path");
            println!("{}", escape(form.get_path_text().as_str()));
            0
        }
        Some(result) => {
            println!("result={}", result.as_str());
            0
        }
        None => 1,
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
        };
        assert_eq!(decode_request(&encode_request(&req)), Some(req));
    }

    #[test]
    fn decode_rejects_garbage() {
        assert_eq!(decode_request(""), None);
        assert_eq!(decode_request("mode=9\ntitle=x\n"), None);
        assert_eq!(decode_request("bogus=1\nmode=0\n"), None);
        assert_eq!(decode_request("mode=abc\n"), None);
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
    fn escape_unescape_round_trip() {
        for s in ["", "plain", "a\\nb", "line1\nline2\r\n", "trailing\\"] {
            assert_eq!(unescape(&escape(s)), s);
        }
    }
}
