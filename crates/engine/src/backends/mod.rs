//! OS-backend implementations of `PlatformHost` / `PlaybackHost`.
//!
//! - [`MockHost`]: recording fake for tests and dev tooling.
//! - [`HeadlessHost`]: `--play` / scheduled-run backend.
//! - [`MacosHost`]: real macOS backend (input inject, hotkeys, capture,
//!   windows, clipboard — implementation of the specification).
//! - `LinuxHost` (Linux only): X11 input/clipboard/screen geometry,
//!   XInput2 recording + XGrabKey hotkeys, over `HeadlessHost`'s
//!   process/launcher ops (ENG-10).
//! - [`create_host`]: factory for the real per-OS backend.

mod headless;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
mod linux_wayland;
#[cfg(target_os = "linux")]
mod linux_wayland_capture;
#[cfg(target_os = "linux")]
mod linux_wayland_clipboard;
#[cfg(target_os = "linux")]
mod linux_wayland_hotkeys;
#[cfg(target_os = "linux")]
mod linux_wayland_input_capture;
/// Bounded X11 clipboard read for capped callers (the uncapped
/// path stays on `arboard` in `linux.rs`).
#[cfg(target_os = "linux")]
mod linux_x11_clipboard;
#[cfg(target_os = "macos")]
pub mod macos;
/// Pure mouse-state tracking for the macOS backend — compiled on
/// every OS so the drag/click-state logic is unit-testable off
/// macOS (the `CGEvent` calls stay in `backends/macos/`).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) mod macos_pure;
mod mock;
/// Shared `Host.ProcessExists` name matching used by the Windows and
/// macOS backends — compiled everywhere so the matcher is unit-testable
/// off both platforms.
#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
pub(crate) mod process_match;
/// Pure BGR→RGB/rect helpers for the Windows GDI capture path —
/// compiled on every OS so the byte/rect math is unit-testable
/// off-Windows (only `backends/windows/screen.rs` consumes them).
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) mod screen_iface;
#[cfg(windows)]
pub mod windows;
/// Pure helpers for the Windows backend — compiled on every OS so the
/// logic is unit-testable off-Windows (the Win32 calls stay cfg-gated in
/// `backends/windows/`). Consumers only exist on Windows, so silence
/// dead-code warnings elsewhere.
#[cfg_attr(not(windows), allow(dead_code))]
mod windows_pure;
/// The shared window-title length bound — compiled on every OS
/// so the truncation rule is unit-testable off the platform
/// whose backend applies it. Only the real backends consume it.
#[cfg_attr(
    not(any(windows, target_os = "macos", target_os = "linux")),
    allow(dead_code)
)]
pub(crate) mod window_title;

pub use headless::HeadlessHost;
#[cfg(target_os = "linux")]
pub use linux::{
    classify_linux_session, linux_session, linux_session_diagnostic,
    linux_x11_primary_working_area, linux_x11_set_modal_dialog, register_clipboard_helper,
    run_clipboard_helper_if_requested, LinuxHost, LinuxInputRecorder, LinuxRecordedEvent,
    LinuxSession,
};
/// Non-Linux stub: the system clipboard persists after process exit
/// there (Windows/macOS), so no helper process is needed. Binaries
/// call both unconditionally at startup.
#[cfg(not(target_os = "linux"))]
pub fn register_clipboard_helper() {}
/// Non-Linux stub for [`register_clipboard_helper`]'s counterpart.
#[cfg(not(target_os = "linux"))]
pub fn run_clipboard_helper_if_requested() -> Option<i32> {
    None
}
#[cfg(target_os = "linux")]
pub use linux_wayland_capture::{PortalScreenCaptureState, PortalScreenCaptureStatus};
#[cfg(target_os = "linux")]
pub use linux_wayland_clipboard::PortalClipboardStatus;
#[cfg(target_os = "linux")]
pub use linux_wayland_input_capture::{PortalCaptureState, PortalCaptureStatus};
#[cfg(target_os = "macos")]
pub use macos::{
    MacInputRecorder, MacOsPlaybackHost, MacosHost, RecordedInputEvent, RecordedMouseButton,
    MACOS_SCROLL_UNITS_PER_NOTCH,
};
pub use mock::{MockHost, RecordedCall};
#[cfg(windows)]
pub use windows::{InputHook, RecordedInput, WinInputRecorder, WindowsHost};

use crate::host::{PlatformHost, PlaybackHost, ScreenCapture};

/// Factory for the platform backend used by the recorder UI and `--play`.
///
/// macOS returns [`MacosHost`]; Windows returns `WindowsHost` and other
/// OSes fall through to `HeadlessHost` (see the cfg variants below).
#[cfg(target_os = "macos")]
pub fn create_host() -> Box<dyn PlatformHost> {
    Box::new(MacosHost::new())
}

/// Factory for Linux — real X11 backend (ENG-10, `linux.rs`):
/// input injection, clipboard and screen geometry via enigo/arboard,
/// process/launcher ops via `HeadlessHost`'s Linux helpers. Creating
/// the host raises the one-time session diagnostic (Wayland-native /
/// XWayland / headless; silent on real X11) on stderr and queues it
/// for the GUI warning dialog, so a degraded session is announced
/// at startup instead of at the first failing command — never
/// silent pretend-success.
#[cfg(target_os = "linux")]
pub fn create_host() -> Box<dyn PlatformHost> {
    Box::new(LinuxHost::new())
}

/// Factory for OSes without a real backend (non-Linux Unix et al.) —
/// the specified behaviour never shipped there, so any behavior is a port
/// extension; `HeadlessHost` keeps the UI alive with no-op OS
/// services instead of aborting at startup.
#[cfg(all(not(target_os = "macos"), not(windows), not(target_os = "linux")))]
pub fn create_host() -> Box<dyn PlatformHost> {
    Box::new(HeadlessHost::new())
}

/// Factory for the platform backend used by the recorder UI and `--play`.
#[cfg(windows)]
pub fn create_host() -> Box<dyn PlatformHost> {
    Box::new(WindowsHost::new())
}

/// Playback-side host for runs without the recorder UI (`--play`, scheduled
/// tasks). The UI shell supplies its own `PlaybackHost` implementation;
/// this is the platform default. (`MacOsPlaybackHost::is_stopped` reads its
/// own `stopped` atomic which defaults to false — no func install needed.)
#[cfg(target_os = "macos")]
pub fn create_playback_host() -> Box<dyn PlaybackHost> {
    Box::new(MacOsPlaybackHost::new())
}

/// Playback-side host for non-macOS platforms (headless default).
#[cfg(not(target_os = "macos"))]
pub fn create_playback_host() -> Box<dyn PlaybackHost> {
    // `HeadlessHost::is_stopped` defaults to TRUE (`IsStoppedFunc?.Invoke()
    // ?? true`) — every DELAY/WAIT would return instantly for any consumer
    // that doesn't install a func. The engine's PlaybackProxy ORs the
    // engine stop flag, so `false` is the correct default here; cli.rs and
    // app/lib.rs already install the same func as a workaround.
    let mut host = HeadlessHost::new_without_backend_warning();
    host.set_is_stopped_func(|| false);
    Box::new(host)
}

/// Split an `OPEN FILE` arguments string the way the Windows
/// command-line rules the string is authored under parse it
/// (`CommandLineToArgvW`): whitespace separates, `"` groups, and a
/// run of backslashes before a quote halves — an odd run leaves
/// one literal quote (`\"` included), an even run leaves the
/// quote as the group delimiter, so a quoted path ending in a
/// backslash (`"C:\My Dir\\" --flag`) closes where its author
/// closed it instead of swallowing the following arguments.
/// Only space and tab separate — `CommandLineToArgvW` knows no
/// other delimiter, so a non-breaking space or a vertical tab
/// inside an argument (a pasted file name, say) stays part of
/// that argument instead of splitting it in two.
/// Backslashes not before a quote are literal. An argument is
/// emitted even when it ends up empty (`a "" b` ->
/// `["a", "", "b"]`), and an unbalanced quote carries the group
/// to the end of the string.
#[cfg_attr(not(any(target_os = "macos", target_os = "linux")), allow(dead_code))]
pub(crate) fn split_arguments(args: &str) -> Vec<String> {
    let chars: Vec<char> = args.chars().collect();
    let mut out = Vec::new();
    let mut in_quotes = false;
    let mut i = 0;
    while i < chars.len() {
        while i < chars.len() && matches!(chars[i], ' ' | '\t') {
            i += 1;
        }
        if i == chars.len() {
            break;
        }
        let mut cur = String::new();
        while i < chars.len() && (in_quotes || !matches!(chars[i], ' ' | '\t')) {
            let c = chars[i];
            if c == '\\' {
                // Consume the whole run at once: only a run that
                // ends at a quote is an escape, and its parity
                // decides whether that quote is literal or the
                // group delimiter.
                let start = i;
                while i < chars.len() && chars[i] == '\\' {
                    i += 1;
                }
                let run = i - start;
                if i < chars.len() && chars[i] == '"' {
                    cur.extend(std::iter::repeat_n('\\', run / 2));
                    if run % 2 == 1 {
                        cur.push('"');
                    } else {
                        in_quotes = !in_quotes;
                    }
                    i += 1;
                } else {
                    cur.extend(std::iter::repeat_n('\\', run));
                }
            } else if c == '"' {
                in_quotes = !in_quotes;
                i += 1;
            } else {
                cur.push(c);
                i += 1;
            }
        }
        out.push(cur);
    }
    out
}

/// Target for a launcher `OPEN WEBSITE` (`xdg-open` on Linux,
/// `/usr/bin/open` on macOS): a target starting with `-` would be
/// parsed by the launcher as an option (`xdg-open` has no `--`
/// end-of-options support and rejects every `-*` argument as a
/// syntax error; `open`'s `--` support is unverified, so the same
/// guard applies there). A dash-leading target that is a real file
/// relative to `cwd` — `OPEN WEBSITE -notes.txt` — is absolutised
/// so it still opens; a dash-leading target that is not an
/// existing file (`-foo`, `--help`) is rejected with a clear error
/// instead of being handed to the launcher as an option. Every
/// other target (URLs, ordinary relative paths) passes through
/// verbatim. Compiled everywhere so it is unit-testable off both
/// platforms.
#[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
pub(crate) fn launcher_url_target(url: &str, cwd: &std::path::Path) -> Result<String, String> {
    if !url.starts_with('-') {
        return Ok(url.to_string());
    }
    // Windows-authored `sub\file` spelling, like `macro_path`: the
    // literal spelling wins when it exists, the `\` -> `/`
    // translation is used only when that file exists.
    #[cfg(unix)]
    let candidate = {
        let literal = cwd.join(url);
        if literal.exists() {
            Some(literal)
        } else {
            let translated = cwd.join(url.replace('\\', "/"));
            translated.exists().then_some(translated)
        }
    };
    #[cfg(not(unix))]
    let candidate = {
        let literal = cwd.join(url);
        literal.exists().then_some(literal)
    };
    match candidate {
        Some(path) => Ok(path.to_string_lossy().into_owned()),
        None => Err(format!(
            "cannot open {url:?}: it starts with '-' and is not an existing file, \
             so the launcher would parse it as an option"
        )),
    }
}

/// Target for a launcher `OPEN FILE` (`/usr/bin/open` on macOS;
/// the Linux arm absolutises inside `open_file_plan`): a relative
/// path starting with `-` is absolutised against `cwd` so the
/// launcher never parses it as an option — an existing `-notes.txt`
/// opens, a missing one reports as a missing file. Every other
/// path (absolute, `./-notes.txt`, ordinary relative) passes
/// through verbatim. Compiled everywhere so it is unit-testable
/// off-macOS.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn launcher_file_target(path: &str, cwd: &std::path::Path) -> String {
    if path.starts_with('-') {
        cwd.join(path).to_string_lossy().into_owned()
    } else {
        path.to_string()
    }
}

/// Full case folding for the bundle-name comparison in
/// [`macos_resolve_bare_name`]: the shared simple fold
/// ([`crate::command::simple_fold_char`], which already maps
/// `ſ` -> `s`, `ı` -> `i`, final sigma and friends) plus the
/// multi-char expansions plain lowercasing misses — `ß`/`ẞ`
/// -> `ss`, the Latin ligatures U+FB00..=U+FB06 -> their
/// letter sequences (`ﬀ` -> `ff`, `ﬁ` -> `fi`, `ﬅ`/`ﬆ` ->
/// `st`, ...), and `İ` -> `i` + combining dot above (the one
/// expansion `to_lowercase` already performed, kept so that
/// spelling keeps matching). Distinct letters that are not
/// case variants of an expansion stay distinct: `æ` does not
/// fold to `ae`, nor `œ` to `oe`, so genuinely different
/// bundle names never collide here.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn fold_bundle_name(name: &str) -> String {
    let mut folded = String::with_capacity(name.len());
    for c in name.chars() {
        match c {
            'ß' | 'ẞ' => folded.push_str("ss"),
            '\u{0130}' => folded.push_str("i\u{0307}"),
            '\u{FB00}' => folded.push_str("ff"),
            '\u{FB01}' => folded.push_str("fi"),
            '\u{FB02}' => folded.push_str("fl"),
            '\u{FB03}' => folded.push_str("ffi"),
            '\u{FB04}' => folded.push_str("ffl"),
            '\u{FB05}' | '\u{FB06}' => folded.push_str("st"),
            _ => folded.push(crate::command::simple_fold_char(c)),
        }
    }
    folded
}

/// Resolve a bare-name macOS `OPEN FILE` target (no `/`, e.g.
/// `python3` or `Safari`) to an absolute path, or `None` to hand
/// the name to `/usr/bin/open` verbatim as before. `open` does no
/// `PATH` lookup at all — it treats a bare name as a file relative
/// to the working directory — so `OPEN FILE python3` failed even
/// with `python3` in `/usr/bin`, and a GUI launch's minimal
/// inherited `PATH` (`/usr/bin:/bin:/usr/sbin:/sbin`) additionally
/// hides the standard tool locations a shell profile would add
/// (`/opt/homebrew/bin`, `/usr/local/bin`), the same trap the
/// `RUN CSHARP` runtime lookup already works around. Resolution
/// mirrors the Linux arm's order: a file in the working directory
/// first (a document sitting next to the macro), then an
/// executable in `PATH`, then an executable in `extra_bin_dirs`
/// (the standard locations), then an application bundle in
/// `app_dirs` (`Safari` -> `/Applications/Safari.app`). A scheme
/// target (`mailto:…`) is never resolved — `open` dispatches it —
/// unless a literal file of that spelling sits in the working
/// directory. Relative (and empty) `PATH` entries are pinned
/// against `cwd`, and a non-executable `PATH` match does not stop
/// the search. The bundle lookup is case-insensitive on a
/// case-sensitive volume too (`safari` finds `Safari.app`): an
/// exact-case bundle anywhere in `app_dirs` wins first, then the
/// first folder holding exactly one case variant supplies it;
/// several variants in that folder are ambiguous and decline
/// with a warning rather than guessing. The fold is full case
/// folding ([`fold_bundle_name`]), so exotic spellings match
/// their expansion too (`ſafari`/`Safari`, `Straße`/`Strasse`,
/// `ﬁle`/`File`). The cwd/`PATH`/bin
/// lookups stay exact-case, like the shell. Pure with injected
/// filesystem probes so the order is unit-testable off-macOS.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn macos_resolve_bare_name(
    path: &str,
    cwd: &std::path::Path,
    path_var: Option<&std::ffi::OsStr>,
    extra_bin_dirs: &[std::path::PathBuf],
    app_dirs: &[std::path::PathBuf],
    exists: &dyn Fn(&std::path::Path) -> bool,
    is_executable_file: &dyn Fn(&std::path::Path) -> bool,
    list_app_dir: &dyn Fn(&std::path::Path) -> Vec<std::ffi::OsString>,
) -> Option<String> {
    if path.is_empty() || path.contains('/') || path == "." || path == ".." {
        return None;
    }
    let in_cwd = cwd.join(path);
    if exists(&in_cwd) {
        return Some(in_cwd.to_string_lossy().into_owned());
    }
    if crate::macro_path::url_scheme(path).is_some() {
        return None;
    }
    let search_dirs = path_var
        .into_iter()
        .flat_map(std::env::split_paths)
        .map(|dir| {
            if dir.as_os_str().is_empty() {
                cwd.to_path_buf()
            } else if dir.is_absolute() {
                dir
            } else {
                cwd.join(dir)
            }
        })
        .chain(extra_bin_dirs.iter().cloned());
    for dir in search_dirs {
        let candidate = dir.join(path);
        if is_executable_file(&candidate) {
            return Some(candidate.to_string_lossy().into_owned());
        }
    }
    let wanted = if path.to_ascii_lowercase().ends_with(".app") {
        path.to_string()
    } else {
        format!("{path}.app")
    };
    // Exact case first, across every folder: on the usual
    // case-insensitive volume this already resolves any spelling
    // (`exists` folds), and on a case-sensitive volume an
    // exact-case bundle still beats a case variant sitting in an
    // earlier folder.
    for dir in app_dirs {
        let candidate = dir.join(&wanted);
        if exists(&candidate) {
            return Some(candidate.to_string_lossy().into_owned());
        }
    }
    // Case-sensitive volume, differently-cased bundle (`safari`
    // vs `Safari.app`): scan each folder in order and take its
    // sole case variant. Several variants in one folder
    // (`Foo.app` beside `FOO.app`, or `Straße.app` beside
    // `Strasse.app`) cannot be told apart by the typed name, so
    // decline with a warning instead of opening an arbitrary
    // one — typing the exact name still resolves through the
    // pass above. Non-UTF-8 entry names cannot be case-folded
    // against the typed name and are skipped.
    let wanted_folded = fold_bundle_name(&wanted);
    for dir in app_dirs {
        let mut matches: Vec<std::path::PathBuf> = Vec::new();
        for name in list_app_dir(dir) {
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if name_str != wanted && fold_bundle_name(name_str) == wanted_folded {
                let candidate = dir.join(&name);
                if exists(&candidate) && !matches.contains(&candidate) {
                    matches.push(candidate);
                }
            }
        }
        match matches.len() {
            0 => continue,
            1 => return Some(matches[0].to_string_lossy().into_owned()),
            _ => {
                let names: Vec<String> = matches
                    .iter()
                    .map(|m| m.to_string_lossy().into_owned())
                    .collect();
                crate::err_line!(
                    "openrecorder: warning: OPEN FILE {path:?} matches several \
                     application bundles under case folding ({}); \
                     type the exact name to pick one",
                    names.join(", ")
                );
                return None;
            }
        }
    }
    None
}

/// Argv for macOS `OPEN FILE` (`/usr/bin/open`): the macro's
/// arguments must follow `--args`, which passes them to the opened
/// application's `argv`. Without it `open` treats each argument as
/// another file/URL to open — `OPEN FILE Foo.app : --flag` tried to
/// open a file literally named `--flag` (silently, since the launch
/// result is swallowed) and Foo never saw the flag, unlike the
/// Windows `ShellExecuteW` parameters and the Linux direct-exec
/// forwarding. The caller passes `path` through
/// [`launcher_file_target`] first, so a dash-leading relative path
/// never reaches `open` as an option. Pure and compiled everywhere
/// so it is unit-testable off-macOS.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn macos_open_file_argv(path: &str, arguments: &str) -> Vec<String> {
    let args = split_arguments(arguments);
    let mut argv = vec![path.to_string()];
    if !args.is_empty() {
        argv.push("--args".to_string());
        argv.extend(args);
    }
    argv
}

/// Shell command for an elevated macOS `OPEN FILE`, run through
/// AppleScript `do shell script … with administrator privileges`
/// (the macOS analogue of the Windows `runas` verb / Linux
/// `pkexec`; the flag used to be ignored on macOS, so the target
/// silently ran unprivileged). Every token is single-quoted, so
/// spaces, `$`, backticks, quotes and newlines in the path or
/// arguments reach the target verbatim instead of being
/// reinterpreted by the shell. A direct executable is
/// backgrounded with its output discarded — `do shell script`
/// otherwise waits for it to exit, hanging playback on a
/// long-running program; a document/app goes through
/// `/usr/bin/open` in the foreground so a missing target or a
/// declined password prompt still surfaces as an error. Pure and
/// compiled everywhere so it is unit-testable off-macOS.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn macos_admin_shell_command(
    path: &str,
    arguments: &str,
    direct_executable: bool,
) -> String {
    fn quote(token: &str) -> String {
        format!("'{}'", token.replace('\'', "'\\''"))
    }
    if direct_executable {
        let mut cmd = quote(path);
        for arg in split_arguments(arguments) {
            cmd.push(' ');
            cmd.push_str(&quote(&arg));
        }
        cmd.push_str(" >/dev/null 2>&1 &");
        cmd
    } else {
        let mut cmd = quote("/usr/bin/open");
        for token in macos_open_file_argv(path, arguments) {
            cmd.push(' ');
            cmd.push_str(&quote(&token));
        }
        cmd
    }
}

/// Argv for macOS `RASCONNECT` (`scutil --nc start <name>`): the
/// connection name is one verbatim positional argument, spaces and
/// all. Pure and compiled everywhere so it is unit-testable
/// off-macOS, like [`macos_open_file_argv`].
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn macos_connect_vpn_argv(name: &str) -> Vec<String> {
    vec!["--nc".to_string(), "start".to_string(), name.to_string()]
}

/// Argv for polling a macOS VPN service after `start`
/// (`scutil --nc status <name>`). `start` is fire-and-forget — it
/// returns as soon as the request is accepted, before the tunnel is
/// up (or has failed) — so the backend polls this until the status
/// word reads `Connected`, like the Linux `nmcli --wait` and Windows
/// dial-dialog arms block until activation settles. Pure and
/// compiled everywhere so it is unit-testable off-macOS.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn macos_connect_vpn_status_argv(name: &str) -> Vec<String> {
    vec!["--nc".to_string(), "status".to_string(), name.to_string()]
}

/// Status word from `scutil --nc status <name>` output: the first
/// line is the bare state (`Connected` / `Connecting` /
/// `Disconnected` / `Disconnecting`), followed by extended
/// key/value lines. `None` for empty output. Pure, like
/// [`macos_connect_vpn_status_argv`].
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn macos_scutil_status_word(stdout: &str) -> Option<&str> {
    stdout.lines().map(str::trim).find(|l| !l.is_empty())
}

/// Pixel colour from a located 1x1 capture, only when the capture
/// actually covers `(x, y)`. Capture backends clamp the requested
/// rect to the monitor union, so a point just outside the union
/// yields a 1x1 buffer of the NEAREST edge pixel with a shifted
/// origin — reading it unconditionally (the old macOS arm) reports
/// the neighbouring pixel's colour as if the requested point had
/// been read, e.g. the color picker silently picking the edge
/// colour for a cursor in a dead zone between offset monitors.
/// `None` routes callers to their unreadable-pixel sentinel, like
/// the Linux arm's located-origin check. Pure and compiled
/// everywhere so it is unit-testable off-macOS.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn pixel_rgb_from_located_capture(cap: &ScreenCapture, x: i32, y: i32) -> Option<u32> {
    if cap.origin_x != x || cap.origin_y != y || cap.image.rgb24.len() < 3 {
        return None;
    }
    let b = &cap.image.rgb24;
    Some((u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Regression: a fresh `create_playback_host` must NOT report stopped —
    /// the bare `HeadlessHost` default (`IsStoppedFunc ?? true`) would make
    /// every DELAY/WAIT return instantly for consumers that don't install
    /// their own func.
    #[test]
    fn playback_host_is_not_stopped_by_default() {
        let host = create_playback_host();
        assert!(!host.is_stopped());
    }

    /// Regression: macOS `get_pixel_rgb` read the clamped 1x1
    /// capture unconditionally, so a point just outside the
    /// monitor union (dead zone between offset monitors, past an
    /// edge) returned the nearest edge pixel's colour instead of
    /// unreadable. Only a capture whose origin is the requested
    /// point may be read.
    #[test]
    fn pixel_rgb_from_located_capture_rejects_clamped_origin() {
        use crate::host::ScreenCaptureRgb24;
        let cap = |origin_x, origin_y, rgb24| ScreenCapture {
            origin_x,
            origin_y,
            image: ScreenCaptureRgb24 {
                width: 1,
                height: 1,
                rgb24,
            },
        };
        // Exact cover: the pixel is read.
        assert_eq!(
            pixel_rgb_from_located_capture(&cap(10, 20, vec![0x12, 0x34, 0x56]), 10, 20),
            Some(0x123456)
        );
        // Clamped origin (requested point outside the union, buffer
        // holds the edge pixel): unreadable, not the neighbour.
        assert_eq!(
            pixel_rgb_from_located_capture(&cap(10, 20, vec![0x12, 0x34, 0x56]), 9, 20),
            None
        );
        assert_eq!(
            pixel_rgb_from_located_capture(&cap(10, 20, vec![0x12, 0x34, 0x56]), 10, 21),
            None
        );
        // Short buffer never reads.
        assert_eq!(
            pixel_rgb_from_located_capture(&cap(10, 20, vec![0x12, 0x34]), 10, 20),
            None
        );
    }

    #[test]
    fn split_arguments_backslash_runs_before_a_quote_follow_windows_rules() {
        // Regression: a quoted Windows path ending in a backslash
        // is written with the backslash doubled before the closing
        // quote (`"C:\My Dir\\" --flag`). Treating the second
        // backslash + quote as an escaped quote left the group
        // open, so every following argument was swallowed into
        // the path argument on Linux/macOS while the same macro
        // split correctly on Windows. A run of backslashes before
        // a quote halves; an odd run leaves one literal quote, an
        // even run leaves the quote as the group delimiter.
        assert_eq!(
            split_arguments(r#""C:\My Dir\\" --flag"#),
            vec![r"C:\My Dir\", "--flag"]
        );
        assert_eq!(split_arguments(r#"a\\\"b c"#), vec![r#"a\"b"#, "c"]);
        assert_eq!(split_arguments(r#"a\\\\"b c" d"#), vec![r"a\\b c", "d"]);
        // Backslashes not before a quote stay literal, and a
        // single `\"` is still a literal quote.
        assert_eq!(split_arguments(r"a\\b c\"), vec![r"a\\b", r"c\"]);
        assert_eq!(split_arguments(r#"c\"d plain"#), vec![r#"c"d"#, "plain"]);
    }

    #[test]
    fn split_arguments_only_space_and_tab_separate() {
        // Regression: the split used `char::is_whitespace`, so a
        // non-breaking space (U+00A0, and the narrow U+202F in
        // screenshot-style file names) or a vertical tab / form
        // feed inside an argument separated it into two on
        // Linux/macOS, while the Windows command-line rules the
        // string is authored under (`CommandLineToArgvW`) treat
        // only space and tab as delimiters — the same macro
        // handed the program different arguments per platform.
        assert_eq!(
            split_arguments("report\u{a0}2026.txt --flag"),
            vec!["report\u{a0}2026.txt", "--flag"]
        );
        assert_eq!(
            split_arguments("shot\u{202f}PM.png\t--flag"),
            vec!["shot\u{202f}PM.png", "--flag"]
        );
        assert_eq!(
            split_arguments("a\u{b}b a\u{c}b a\rb a\nb"),
            vec!["a\u{b}b", "a\u{c}b", "a\rb", "a\nb"]
        );
        // Space and tab still separate, runs of them included.
        assert_eq!(split_arguments(" \t a \t b\t"), vec!["a", "b"]);
    }

    #[test]
    fn macos_open_file_argv_forwards_arguments_after_args_flag() {
        // Regression: arguments used to be appended bare, so `open`
        // treated them as extra files to open and the target app
        // never received them.
        assert_eq!(
            macos_open_file_argv("/Applications/Foo.app", "--flag \"a b\""),
            vec!["/Applications/Foo.app", "--args", "--flag", "a b"]
        );
        assert_eq!(
            macos_open_file_argv("/tmp/notes.txt", ""),
            vec!["/tmp/notes.txt"]
        );
        assert_eq!(
            macos_open_file_argv("/tmp/notes.txt", "   "),
            vec!["/tmp/notes.txt"]
        );
    }

    /// Regression: a bare-name macOS `OPEN FILE` target went to
    /// `/usr/bin/open` verbatim, and `open` does no `PATH` lookup,
    /// so `OPEN FILE python3` / `OPEN FILE Safari` failed unless
    /// the file sat in the working directory — and a GUI launch's
    /// minimal `PATH` hides Homebrew/MacPorts tools even where a
    /// lookup happens. Resolution order: cwd file, `PATH`
    /// executable, standard bin locations, application bundle.
    #[test]
    fn macos_resolve_bare_name_searches_cwd_path_standard_dirs_then_apps() {
        use std::collections::HashSet;
        use std::path::{Path, PathBuf};
        let cwd = Path::new("/work");
        let extra = vec![
            PathBuf::from("/opt/homebrew/bin"),
            PathBuf::from("/usr/local/bin"),
        ];
        let apps = vec![
            PathBuf::from("/Applications"),
            PathBuf::from("/home/u/Applications"),
        ];
        let resolve =
            |path: &str, path_var: Option<&str>, existing: &[&str], executable: &[&str]| {
                let existing: HashSet<PathBuf> = existing.iter().map(PathBuf::from).collect();
                let executable: HashSet<PathBuf> = executable.iter().map(PathBuf::from).collect();
                macos_resolve_bare_name(
                    path,
                    cwd,
                    path_var.map(std::ffi::OsStr::new),
                    &extra,
                    &apps,
                    &|p| existing.contains(p) || executable.contains(p),
                    &|p| executable.contains(p),
                    &|dir| {
                        existing
                            .iter()
                            .chain(executable.iter())
                            .filter(|p| p.parent() == Some(dir))
                            .filter_map(|p| p.file_name().map(std::ffi::OsStr::to_os_string))
                            .collect()
                    },
                )
            };
        // GUI-minimal PATH: the Homebrew tool is still found.
        assert_eq!(
            resolve(
                "python3",
                Some("/usr/bin:/bin:/usr/sbin:/sbin"),
                &[],
                &["/opt/homebrew/bin/python3"]
            )
            .as_deref(),
            Some("/opt/homebrew/bin/python3")
        );
        // PATH wins over the standard locations.
        assert_eq!(
            resolve(
                "python3",
                Some("/usr/bin:/bin"),
                &[],
                &["/usr/bin/python3", "/opt/homebrew/bin/python3"]
            )
            .as_deref(),
            Some("/usr/bin/python3")
        );
        // A cwd file (even a non-executable document) wins over PATH.
        assert_eq!(
            resolve(
                "notes.txt",
                Some("/usr/bin"),
                &["/work/notes.txt"],
                &["/usr/bin/notes.txt"]
            )
            .as_deref(),
            Some("/work/notes.txt")
        );
        // A non-executable PATH match does not stop the search; a
        // relative PATH entry is pinned against the cwd.
        assert_eq!(
            resolve(
                "tool",
                Some("/usr/bin:bin"),
                &["/usr/bin/tool"],
                &["/work/bin/tool"]
            )
            .as_deref(),
            Some("/work/bin/tool")
        );
        // Application bundles, with and without the suffix.
        assert_eq!(
            resolve(
                "Safari",
                Some("/usr/bin"),
                &["/Applications/Safari.app"],
                &[]
            )
            .as_deref(),
            Some("/Applications/Safari.app")
        );
        assert_eq!(
            resolve(
                "Foo.app",
                Some("/usr/bin"),
                &["/home/u/Applications/Foo.app"],
                &[]
            )
            .as_deref(),
            Some("/home/u/Applications/Foo.app")
        );
        // Scheme targets dispatch through `open`, never resolve —
        // unless a literal file of that spelling sits in the cwd.
        assert_eq!(resolve("mailto:a@b.c", Some("/usr/bin"), &[], &[]), None);
        assert_eq!(
            resolve(
                "mailto:a@b.c",
                Some("/usr/bin"),
                &["/work/mailto:a@b.c"],
                &[]
            )
            .as_deref(),
            Some("/work/mailto:a@b.c")
        );
        // Paths, empty and missing names pass through unresolved.
        assert_eq!(
            resolve("sub/tool", Some("/usr/bin"), &[], &["/usr/bin/sub/tool"]),
            None
        );
        assert_eq!(resolve("", Some("/usr/bin"), &[], &[]), None);
        assert_eq!(resolve("missing", Some("/usr/bin"), &[], &[]), None);
        assert_eq!(resolve("missing", None, &[], &[]), None);
        // Dash-leading: an existing cwd file absolutises, a missing
        // one stays unresolved for `launcher_file_target`.
        assert_eq!(
            resolve("-notes.txt", Some("/usr/bin"), &["/work/-notes.txt"], &[]).as_deref(),
            Some("/work/-notes.txt")
        );
        assert_eq!(resolve("-missing.txt", Some("/usr/bin"), &[], &[]), None);
    }

    /// Regression: on a case-sensitive volume the bundle lookup
    /// built only the typed spelling (`safari.app`), so
    /// `OPEN FILE safari` / `terminal` resolved nowhere even
    /// though `Safari.app` / `Terminal.app` were installed; the
    /// usual case-insensitive volume masked it because `exists`
    /// folds there. The scan must stay bundle-only: cwd documents
    /// and `PATH` tools keep exact-case shell semantics.
    #[test]
    fn macos_resolve_bare_name_folds_bundle_case_on_case_sensitive_volume() {
        use std::collections::HashSet;
        use std::path::{Path, PathBuf};
        let apps = vec![
            PathBuf::from("/home/u/Applications"),
            PathBuf::from("/Applications"),
            PathBuf::from("/System/Applications/Utilities"),
        ];
        // `listed` is what a folder scan sees; `existing` is what
        // `exists` confirms (they differ only for a dangling
        // bundle symlink).
        let resolve = |path: &str, existing: &[&str], listed: &[&str]| {
            let existing: HashSet<PathBuf> = existing.iter().map(PathBuf::from).collect();
            let listed: Vec<PathBuf> = listed.iter().map(PathBuf::from).collect();
            macos_resolve_bare_name(
                path,
                Path::new("/work"),
                Some(std::ffi::OsStr::new("/usr/bin")),
                &[],
                &apps,
                &|p| existing.contains(p),
                &|p| existing.contains(p),
                &|dir| {
                    listed
                        .iter()
                        .filter(|p| p.parent() == Some(dir))
                        .filter_map(|p| p.file_name().map(std::ffi::OsStr::to_os_string))
                        .collect()
                },
            )
        };
        let both = |path: &str, present: &[&str]| resolve(path, present, present);
        // Lowercase and shouting spellings find the bundle, with
        // or without a differently-cased suffix.
        for typed in ["safari", "SAFARI", "safari.APP", "Safari.App"] {
            assert_eq!(
                both(typed, &["/Applications/Safari.app"]).as_deref(),
                Some("/Applications/Safari.app"),
                "{typed}"
            );
        }
        assert_eq!(
            both("terminal", &["/System/Applications/Utilities/Terminal.app"]).as_deref(),
            Some("/System/Applications/Utilities/Terminal.app")
        );
        // Exact case anywhere beats a variant in an earlier
        // folder, and the exact spelling is returned untouched.
        assert_eq!(
            both(
                "Safari",
                &[
                    "/home/u/Applications/safari.app",
                    "/Applications/Safari.app"
                ]
            )
            .as_deref(),
            Some("/Applications/Safari.app")
        );
        // No exact match: the first folder with a sole variant
        // wins, so the per-user copy still shadows the system one.
        assert_eq!(
            both(
                "SAFARI",
                &[
                    "/home/u/Applications/safari.app",
                    "/Applications/Safari.app"
                ]
            )
            .as_deref(),
            Some("/home/u/Applications/safari.app")
        );
        // Two variants in one folder are ambiguous: decline
        // rather than guess, even if a later folder is unambiguous;
        // typing either exact case still resolves.
        let ambiguous = [
            "/home/u/Applications/Foo.app",
            "/home/u/Applications/FOO.app",
        ];
        assert_eq!(both("foo", &ambiguous), None);
        assert_eq!(
            both(
                "foo",
                &[
                    "/home/u/Applications/Foo.app",
                    "/home/u/Applications/FOO.app",
                    "/Applications/Foo.app",
                ]
            ),
            None
        );
        assert_eq!(
            both("Foo", &ambiguous).as_deref(),
            Some("/home/u/Applications/Foo.app")
        );
        assert_eq!(
            both("FOO", &ambiguous).as_deref(),
            Some("/home/u/Applications/FOO.app")
        );
        // Exotic folds: long s, sharp s and the Latin ligatures
        // match their expansion in either direction — plain
        // lowercasing left all of them untouched, so these
        // spellings resolved nowhere on a case-sensitive volume.
        assert_eq!(
            both("ſafari", &["/Applications/Safari.app"]).as_deref(),
            Some("/Applications/Safari.app")
        );
        assert_eq!(
            both("safari", &["/Applications/ſafari.app"]).as_deref(),
            Some("/Applications/ſafari.app")
        );
        for typed in ["strasse", "STRASSE", "straße", "STRAẞE"] {
            assert_eq!(
                both(typed, &["/Applications/Straße.app"]).as_deref(),
                Some("/Applications/Straße.app"),
                "{typed}"
            );
            assert_eq!(
                both(typed, &["/Applications/Strasse.app"]).as_deref(),
                Some("/Applications/Strasse.app"),
                "{typed}"
            );
        }
        assert_eq!(
            both("strasse", &["/Applications/STRAẞE.app"]).as_deref(),
            Some("/Applications/STRAẞE.app")
        );
        for (typed, bundle) in [
            ("effect", "/Applications/Eﬀect.app"),
            ("eﬀect", "/Applications/Effect.app"),
            ("file", "/Applications/ﬁle.app"),
            ("ﬁle", "/Applications/File.app"),
            ("flag", "/Applications/ﬂag.app"),
            ("ﬂag", "/Applications/Flag.app"),
            ("office", "/Applications/Oﬃce.app"),
            ("oﬃce", "/Applications/Office.app"),
            ("waffle", "/Applications/Waﬄe.app"),
            ("waﬄe", "/Applications/Waffle.app"),
            ("stop", "/Applications/ﬅop.app"),
            ("stop", "/Applications/ﬆop.app"),
            ("ﬅop", "/Applications/Stop.app"),
            ("ﬆop", "/Applications/Stop.app"),
        ] {
            assert_eq!(both(typed, &[bundle]).as_deref(), Some(bundle), "{typed}");
        }
        // The dotted capital I keeps the expansion lowercasing
        // already gave it, in either direction.
        assert_eq!(
            both("i\u{0307}stanbul", &["/Applications/İstanbul.app"]).as_deref(),
            Some("/Applications/İstanbul.app")
        );
        assert_eq!(
            both("İstanbul", &["/Applications/i\u{0307}stanbul.app"]).as_deref(),
            Some("/Applications/i\u{0307}stanbul.app")
        );
        // Exact name still beats an exotic variant in an earlier
        // folder.
        assert_eq!(
            both(
                "Strasse",
                &[
                    "/home/u/Applications/Straße.app",
                    "/Applications/Strasse.app"
                ]
            )
            .as_deref(),
            Some("/Applications/Strasse.app")
        );
        // Two exotic variants in one folder are ambiguous for a
        // third spelling: decline; typing either exact name
        // still resolves.
        let sharp = [
            "/home/u/Applications/Straße.app",
            "/home/u/Applications/Strasse.app",
        ];
        assert_eq!(both("STRASSE", &sharp), None);
        assert_eq!(
            both("Straße", &sharp).as_deref(),
            Some("/home/u/Applications/Straße.app")
        );
        assert_eq!(
            both("Strasse", &sharp).as_deref(),
            Some("/home/u/Applications/Strasse.app")
        );
        assert_eq!(
            both(
                "SAFARI",
                &[
                    "/home/u/Applications/Safari.app",
                    "/home/u/Applications/ſafari.app",
                ]
            ),
            None
        );
        // Genuinely different names do not collide: a single `s`
        // is not `ß`, a ligature is not one of its letters, and
        // `æ`/`œ` are distinct letters, not `ae`/`oe` spellings.
        assert_eq!(both("strase", &["/Applications/Straße.app"]), None);
        assert_eq!(both("fie", &["/Applications/ﬁle.app"]), None);
        assert_eq!(both("aether", &["/Applications/Æther.app"]), None);
        assert_eq!(both("oeuvre", &["/Applications/Œuvre.app"]), None);
        // A dangling bundle symlink the scan can see but `exists`
        // rejects does not resolve.
        assert_eq!(resolve("safari", &[], &["/Applications/Safari.app"]), None);
        // A suffix-less entry is not a bundle match.
        assert_eq!(both("safari", &["/Applications/Safari"]), None);
        // Documents and PATH tools stay exact-case.
        assert_eq!(both("Notes.txt", &["/work/notes.txt"]), None);
        assert_eq!(both("python3", &["/usr/bin/Python3"]), None);
    }

    /// Regression: macOS `run_as_admin` was ignored, so an OPEN
    /// FILE the user marked administrator silently ran
    /// unprivileged. The elevated shell command must quote every
    /// token (a path/argument with spaces, quotes or `$` must not
    /// be reinterpreted by the shell), background a direct
    /// executable (else `do shell script` hangs playback until it
    /// exits), and keep documents on `/usr/bin/open --args`.
    #[test]
    fn macos_admin_shell_command_quotes_and_backgrounds() {
        assert_eq!(
            macos_admin_shell_command("/opt/my app/tool", "--flag \"a b\" $HOME \"it's\"", true),
            "'/opt/my app/tool' '--flag' 'a b' '$HOME' 'it'\\''s' >/dev/null 2>&1 &"
        );
        assert_eq!(
            macos_admin_shell_command("/tmp/it's notes.txt", "--flag", false),
            "'/usr/bin/open' '/tmp/it'\\''s notes.txt' '--args' '--flag'"
        );
        assert_eq!(
            macos_admin_shell_command("/Applications/Foo.app", "", false),
            "'/usr/bin/open' '/Applications/Foo.app'"
        );
    }

    /// Regression: a dash-leading OPEN WEBSITE / OPEN FILE target
    /// reached `xdg-open` / `open` verbatim and was parsed as a
    /// launcher option (`xdg-open: unexpected option '-foo'`).
    /// Existing dash-leading files absolutise and still open;
    /// dash-leading URLs that are not files are a clear error;
    /// ordinary targets are untouched.
    #[test]
    fn launcher_targets_never_hand_a_dash_option_to_the_launcher() {
        let dir =
            std::env::temp_dir().join(format!("openrecorder-launcher-dash-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("-docs")).unwrap();
        std::fs::write(dir.join("-notes.txt"), "x").unwrap();
        std::fs::write(dir.join("-docs").join("page.html"), "x").unwrap();

        // Ordinary targets pass through verbatim.
        assert_eq!(
            launcher_url_target("https://example.com/-foo", &dir).unwrap(),
            "https://example.com/-foo"
        );
        assert_eq!(launcher_url_target("notes.txt", &dir).unwrap(), "notes.txt");
        assert_eq!(launcher_url_target("", &dir).unwrap(), "");
        assert_eq!(launcher_file_target("notes.txt", &dir), "notes.txt");
        assert_eq!(
            launcher_file_target("/tmp/-notes.txt", &dir),
            "/tmp/-notes.txt"
        );
        assert_eq!(launcher_file_target("./-notes.txt", &dir), "./-notes.txt");

        // A real dash-leading file opens via its absolute path.
        assert_eq!(
            launcher_url_target("-notes.txt", &dir).unwrap(),
            dir.join("-notes.txt").to_string_lossy()
        );
        assert_eq!(
            launcher_url_target("-docs/page.html", &dir).unwrap(),
            dir.join("-docs").join("page.html").to_string_lossy()
        );
        #[cfg(unix)]
        assert_eq!(
            launcher_url_target("-docs\\page.html", &dir).unwrap(),
            dir.join("-docs").join("page.html").to_string_lossy()
        );

        // A dash-leading URL that is not an existing file is a
        // clear error, never a launcher option.
        for url in ["-foo", "--help", "-missing.txt"] {
            let err = launcher_url_target(url, &dir).unwrap_err();
            assert!(err.contains("starts with '-'"), "{url}: {err}");
        }

        // OPEN FILE absolutises dash-leading relative paths whether
        // or not they exist, so a missing one reports as missing.
        assert_eq!(
            launcher_file_target("-notes.txt", &dir),
            dir.join("-notes.txt").to_string_lossy()
        );
        assert_eq!(
            launcher_file_target("-missing.txt", &dir),
            dir.join("-missing.txt").to_string_lossy()
        );
        assert_eq!(
            launcher_file_target("--args", &dir),
            dir.join("--args").to_string_lossy()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn macos_connect_vpn_argv_keeps_name_verbatim() {
        assert_eq!(
            macos_connect_vpn_argv("Office VPN"),
            vec!["--nc", "start", "Office VPN"]
        );
        assert_eq!(macos_connect_vpn_argv(""), vec!["--nc", "start", ""]);
    }

    #[test]
    fn macos_scutil_status_word_reads_first_line_only() {
        // Regression: `scutil --nc start` is fire-and-forget, so the
        // backend polls `--nc status`; the state is the first line,
        // the extended block below it must not confuse the match
        // (it can itself contain the word Connected in values).
        assert_eq!(
            macos_connect_vpn_status_argv("Office VPN"),
            vec!["--nc", "status", "Office VPN"]
        );
        assert_eq!(
            macos_scutil_status_word("Connected\nExtended Status <dictionary> {\n}"),
            Some("Connected")
        );
        assert_eq!(
            macos_scutil_status_word("Disconnected\n"),
            Some("Disconnected")
        );
        assert_eq!(
            macos_scutil_status_word("  Connecting  \n"),
            Some("Connecting")
        );
        assert_eq!(macos_scutil_status_word(""), None);
        assert_eq!(macos_scutil_status_word("\n \n"), None);
    }
}
