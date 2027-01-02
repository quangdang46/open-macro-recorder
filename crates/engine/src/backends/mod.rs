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
    MacInputRecorder, MacosHost, RecordedInputEvent, RecordedMouseButton,
    MACOS_SCROLL_UNITS_PER_NOTCH,
};
pub use mock::{MockHost, RecordedCall};
#[cfg(windows)]
pub use windows::{InputHook, RecordedInput, WinInputRecorder, WindowsHost};

use crate::host::{PlatformHost, ScreenCapture};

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
/// `ſ` -> `s`, `ı` -> `i`, final sigma, the prosgegrammeni
/// U+1FBE and the combining ypogegrammeni U+0345 to `ι`, and
/// friends) plus every multi-char expansion (status `F` in
/// Unicode's CaseFolding.txt) plain lowercasing misses:
/// `ß`/`ẞ` -> `ss` and `İ` -> `i` + combining dot above; the
/// Latin ligatures U+FB00..=U+FB06 -> their letter sequences
/// (`ﬀ` -> `ff`, `ﬁ` -> `fi`, `ﬅ`/`ﬆ` -> `st`, ...) and the
/// remaining Latin expansions (`ŉ` -> `ʼn`, `ǰ` -> `j` +
/// combining caron, U+1E96..=U+1E9A -> letter + combining
/// mark); the Armenian ligatures (`ﬓ` -> `մն`, `ﬔ` -> `մե`,
/// `ﬕ` -> `մի`, `ﬖ` -> `վն`, `ﬗ` -> `մխ`, `և` -> `եւ`); and
/// the Greek expansions — ypogegrammeni/prosgegrammeni
/// letters fold to their base letter plus `ι` (`ᾀ`/`ᾈ` ->
/// `ἀι`, `ᾳ`/`ᾼ` -> `αι`, ...), and the dialytika,
/// perispomeni and psili letters fold to letter + combining
/// marks (`ΐ` -> `ι` + dialytika + tonos, `ᾶ` -> `α` +
/// perispomeni, ...). Distinct letters that are not case
/// variants of an expansion stay distinct: `æ` does not fold
/// to `ae`, nor `œ` to `oe`, so genuinely different bundle
/// names never collide here.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn fold_bundle_name(name: &str) -> String {
    let mut folded = String::with_capacity(name.len());
    for c in name.chars() {
        match c {
            'ß' | 'ẞ' => folded.push_str("ss"),
            '\u{0130}' => folded.push_str("i\u{0307}"),
            // Remaining Latin expansions.
            '\u{0149}' => folded.push_str("\u{02BC}n"),
            '\u{01F0}' => folded.push_str("j\u{030C}"),
            '\u{1E96}' => folded.push_str("h\u{0331}"),
            '\u{1E97}' => folded.push_str("t\u{0308}"),
            '\u{1E98}' => folded.push_str("w\u{030A}"),
            '\u{1E99}' => folded.push_str("y\u{030A}"),
            '\u{1E9A}' => folded.push_str("a\u{02BE}"),
            // Armenian ligatures.
            '\u{0587}' => folded.push_str("\u{0565}\u{0582}"),
            '\u{FB13}' => folded.push_str("\u{0574}\u{0576}"),
            '\u{FB14}' => folded.push_str("\u{0574}\u{0565}"),
            '\u{FB15}' => folded.push_str("\u{0574}\u{056B}"),
            '\u{FB16}' => folded.push_str("\u{057E}\u{0576}"),
            '\u{FB17}' => folded.push_str("\u{0574}\u{056D}"),
            // Latin ligatures.
            '\u{FB00}' => folded.push_str("ff"),
            '\u{FB01}' => folded.push_str("fi"),
            '\u{FB02}' => folded.push_str("fl"),
            '\u{FB03}' => folded.push_str("ffi"),
            '\u{FB04}' => folded.push_str("ffl"),
            '\u{FB05}' | '\u{FB06}' => folded.push_str("st"),
            // Greek dialytika/perispomeni/psili expansions.
            // U+1FD3/U+1FE3 are the polytonic spellings of
            // U+0390/U+03B0 and share their expansion.
            '\u{0390}' | '\u{1FD3}' => folded.push_str("\u{03B9}\u{0308}\u{0301}"),
            '\u{03B0}' | '\u{1FE3}' => folded.push_str("\u{03C5}\u{0308}\u{0301}"),
            '\u{1F50}' => folded.push_str("\u{03C5}\u{0313}"),
            '\u{1F52}' => folded.push_str("\u{03C5}\u{0313}\u{0300}"),
            '\u{1F54}' => folded.push_str("\u{03C5}\u{0313}\u{0301}"),
            '\u{1F56}' => folded.push_str("\u{03C5}\u{0313}\u{0342}"),
            '\u{1FB6}' => folded.push_str("\u{03B1}\u{0342}"),
            '\u{1FC6}' => folded.push_str("\u{03B7}\u{0342}"),
            '\u{1FD6}' => folded.push_str("\u{03B9}\u{0342}"),
            '\u{1FE6}' => folded.push_str("\u{03C5}\u{0342}"),
            '\u{1FF6}' => folded.push_str("\u{03C9}\u{0342}"),
            '\u{1FD2}' => folded.push_str("\u{03B9}\u{0308}\u{0300}"),
            '\u{1FD7}' => folded.push_str("\u{03B9}\u{0308}\u{0342}"),
            '\u{1FE2}' => folded.push_str("\u{03C5}\u{0308}\u{0300}"),
            '\u{1FE7}' => folded.push_str("\u{03C5}\u{0308}\u{0342}"),
            '\u{1FE4}' => folded.push_str("\u{03C1}\u{0313}"),
            // Greek ypogegrammeni/prosgegrammeni singles:
            // base letter (with its accent) plus iota. The
            // capital prosgegrammeni forms share the small
            // letter's expansion.
            '\u{1FB2}' => folded.push_str("\u{1F70}\u{03B9}"),
            '\u{1FB3}' | '\u{1FBC}' => folded.push_str("\u{03B1}\u{03B9}"),
            '\u{1FB4}' => folded.push_str("\u{03AC}\u{03B9}"),
            '\u{1FB7}' => folded.push_str("\u{03B1}\u{0342}\u{03B9}"),
            '\u{1FC2}' => folded.push_str("\u{1F74}\u{03B9}"),
            '\u{1FC3}' | '\u{1FCC}' => folded.push_str("\u{03B7}\u{03B9}"),
            '\u{1FC4}' => folded.push_str("\u{03AE}\u{03B9}"),
            '\u{1FC7}' => folded.push_str("\u{03B7}\u{0342}\u{03B9}"),
            '\u{1FF2}' => folded.push_str("\u{1F7C}\u{03B9}"),
            '\u{1FF3}' | '\u{1FFC}' => folded.push_str("\u{03C9}\u{03B9}"),
            '\u{1FF4}' => folded.push_str("\u{03CE}\u{03B9}"),
            '\u{1FF7}' => folded.push_str("\u{03C9}\u{0342}\u{03B9}"),
            // The breathing/accent ypogegrammeni blocks
            // U+1F80..=U+1FAF fold to the matching
            // U+1F00/U+1F20/U+1F60-block letter plus iota;
            // the capital (prosgegrammeni) half of each block
            // folds to the same expansion as the small half.
            c @ ('\u{1F80}'..='\u{1F87}' | '\u{1F90}'..='\u{1F97}' | '\u{1FA0}'..='\u{1FA7}') => {
                let offset = match c {
                    '\u{1F80}'..='\u{1F87}' => 0x80,
                    '\u{1F90}'..='\u{1F97}' => 0x70,
                    _ => 0x40,
                };
                folded.push(char::from_u32(c as u32 - offset).unwrap_or(c));
                folded.push('\u{03B9}');
            }
            c @ ('\u{1F88}'..='\u{1F8F}' | '\u{1F98}'..='\u{1F9F}' | '\u{1FA8}'..='\u{1FAF}') => {
                let offset = match c {
                    '\u{1F88}'..='\u{1F8F}' => 0x88,
                    '\u{1F98}'..='\u{1F9F}' => 0x78,
                    _ => 0x48,
                };
                folded.push(char::from_u32(c as u32 - offset).unwrap_or(c));
                folded.push('\u{03B9}');
            }
            _ => folded.push(crate::command::simple_fold_char(c)),
        }
    }
    folded
}

/// Upper bound on unique `PATH` directories probed by
/// [`macos_resolve_bare_name`]. Real values hold a handful of
/// entries (a few dozen with every toolchain manager
/// installed); 256 is generous headroom, matching the Linux
/// `OPEN FILE` and `RUN CSHARP` dotnet search budgets.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const MACOS_PATH_SEARCH_MAX_DIRS: usize = 256;

/// Upper bound on total `PATH` entries scanned (duplicates
/// included) by [`macos_resolve_bare_name`], so a duplicate
/// flood cannot stall the scan itself.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const MACOS_PATH_SEARCH_MAX_ENTRIES: usize = 4096;

/// Upper bound on total application-folder entries scanned by
/// [`macos_resolve_bare_name`]'s case-folding bundle lookup,
/// shared across every folder. Real folders hold hundreds of
/// bundles; 16384 matches the Linux desktop-file scan budget.
/// A folder past the remaining budget is skipped whole (so
/// the verdict never depends on listing order) and spends the
/// budget; the exact-case pass before it is unaffected.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const MACOS_APP_SCAN_MAX_ENTRIES: usize = 16384;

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
/// the search. The `PATH` search is bounded
/// ([`MACOS_PATH_SEARCH_MAX_DIRS`] unique dirs probed,
/// [`MACOS_PATH_SEARCH_MAX_ENTRIES`] entries scanned, duplicates
/// dropped without consuming the unique budget) like the Linux
/// `OPEN FILE` searches, so a huge or duplicate-flooded `PATH`
/// cannot stall playback probing dir after dir; entries past
/// the caps read as not found via `PATH`, never as a different
/// program, and the fixed `extra_bin_dirs` still apply. The
/// case-folding bundle scan is likewise bounded
/// ([`MACOS_APP_SCAN_MAX_ENTRIES`] entries shared across the
/// folders, a folder past the remaining budget skipped whole),
/// so a stuffed user-writable `~/Applications` cannot stall
/// playback or be retained whole on every bare-name open; the
/// listing probe receives the remaining budget and returns at
/// most one entry past it. The
/// bundle lookup is case-insensitive on a
/// case-sensitive volume too (`safari` finds `Safari.app`): an
/// exact-case bundle anywhere in `app_dirs` wins first, then the
/// first folder holding exactly one case variant supplies it;
/// several variants in that folder are ambiguous and decline
/// with a warning rather than guessing. The fold is full case
/// folding ([`fold_bundle_name`]), so exotic spellings match
/// their expansion too (`ſafari`/`Safari`, `Straße`/`Strasse`,
/// `ﬁle`/`File`, `ﬓաց`/`մնաց`, `ᾳ`/`αι`). The cwd/`PATH`/bin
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
    list_app_dir: &dyn Fn(&std::path::Path, usize) -> Vec<std::ffi::OsString>,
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
    // Bounded `PATH` search (see the constants above): probe in
    // `PATH` order, dropping duplicates — they never change a
    // first-match verdict — without letting them consume the
    // unique budget, then the fixed standard locations (also
    // de-duplicated against what was already probed).
    let mut probed_dirs: Vec<std::path::PathBuf> = Vec::new();
    if let Some(path_var) = path_var {
        let mut path_dirs_probed = 0usize;
        for dir in std::env::split_paths(path_var).take(MACOS_PATH_SEARCH_MAX_ENTRIES) {
            if path_dirs_probed >= MACOS_PATH_SEARCH_MAX_DIRS {
                break;
            }
            let dir = if dir.as_os_str().is_empty() {
                cwd.to_path_buf()
            } else if dir.is_absolute() {
                dir
            } else {
                cwd.join(dir)
            };
            if probed_dirs.contains(&dir) {
                continue;
            }
            probed_dirs.push(dir.clone());
            path_dirs_probed += 1;
            let candidate = dir.join(path);
            if is_executable_file(&candidate) {
                return Some(candidate.to_string_lossy().into_owned());
            }
        }
    }
    for dir in extra_bin_dirs {
        if probed_dirs.contains(dir) {
            continue;
        }
        probed_dirs.push(dir.clone());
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
    let mut scan_budget = MACOS_APP_SCAN_MAX_ENTRIES;
    for dir in app_dirs {
        if scan_budget == 0 {
            break;
        }
        // One entry past the remaining budget distinguishes
        // "exactly budget" from "oversized" without listing
        // the rest of a stuffed folder.
        let names = list_app_dir(dir, scan_budget);
        if names.len() > scan_budget {
            // Skipped whole, budget spent (see the constant):
            // scanning only the first entries would make the
            // verdict depend on listing order.
            break;
        }
        scan_budget -= names.len();
        let mut matches: Vec<std::path::PathBuf> = Vec::new();
        for name in names {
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
/// never reaches `open` as an option, and `arguments` already
/// split (and, for a document/app, relative-path-pinned — see
/// [`pin_open_file_argument_paths`]). Pure and compiled everywhere
/// so it is unit-testable off-macOS.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn macos_open_file_argv(path: &str, arguments: &[String]) -> Vec<String> {
    let mut argv = vec![path.to_string()];
    if !arguments.is_empty() {
        argv.push("--args".to_string());
        argv.extend(arguments.iter().cloned());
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
/// long-running program — but the shell then waits a short grace
/// period and reports its own exec-failure statuses (126/127:
/// missing interpreter, wrong-architecture binary, `noexec`
/// mount) instead of exiting 0 at once while nothing ran
/// elevated; a program still running after the grace period, or
/// one that already exited with its own status, counts as
/// launched, like the Linux `pkexec` reaper's 126/127 warning
/// (a program exiting 126/127 itself within the grace period is
/// indistinguishable and gets the same report). Entering
/// `working_dir` failing likewise exits 126 at once instead of
/// silently skipping the launch behind the backgrounded `&&`
/// list. A document/app goes through `/usr/bin/open` in the
/// foreground so a missing target or a declined password prompt
/// still surfaces as an error.
/// `working_dir` (the recorder's cwd) is entered first when
/// given: `do shell script` does not inherit it, so a direct
/// executable's relative argument paths — and any relative path
/// it opens itself — resolved against the shell's cwd instead of
/// the directory the macro's other relative paths use (the
/// Windows arm passes the cwd to the shell explicitly and the
/// Linux arm passes `pkexec --keep-cwd`). That `cd` does not
/// reach a document/app's LaunchServices working directory,
/// though, so the caller passes `arguments` already split and,
/// for the document arm, relative-path-pinned (see
/// [`pin_open_file_argument_paths`]). Pure and compiled
/// everywhere so it is unit-testable off-macOS.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn macos_admin_shell_command(
    path: &str,
    arguments: &[String],
    direct_executable: bool,
    working_dir: Option<&str>,
) -> String {
    fn quote(token: &str) -> String {
        format!("'{}'", token.replace('\'', "'\\''"))
    }
    if direct_executable {
        let mut cmd = match working_dir {
            Some(dir) if !dir.is_empty() => format!("cd {} || exit 126; ", quote(dir)),
            _ => String::new(),
        };
        cmd.push_str(&quote(path));
        for arg in arguments {
            cmd.push(' ');
            cmd.push_str(&quote(arg));
        }
        // Backgrounded so playback does not wait for the program,
        // with the grace-period exec-failure check described
        // above: `kill -0` distinguishes a program still running
        // from one the shell already reaped, and `wait` then
        // yields its remembered status.
        cmd.push_str(
            " >/dev/null 2>&1 & pid=$!; sleep 0.25; \
             kill -0 $pid 2>/dev/null && exit 0; wait $pid; code=$?; \
             if [ $code -eq 126 ] || [ $code -eq 127 ]; then \
             echo \"the program could not be executed, or exited immediately, \
             with status $code\" >&2; exit $code; fi; exit 0",
        );
        cmd
    } else {
        let prefix = match working_dir {
            Some(dir) if !dir.is_empty() => format!("cd {} && ", quote(dir)),
            _ => String::new(),
        };
        let mut cmd = format!("{prefix}{}", quote("/usr/bin/open"));
        for token in macos_open_file_argv(path, arguments) {
            cmd.push(' ');
            cmd.push_str(&quote(&token));
        }
        cmd
    }
}

/// Whether a macOS `OPEN FILE` target runs directly (spawned by
/// us, with the recorder's working directory pinned) instead of
/// through `/usr/bin/open`. `open` hands the target to
/// LaunchServices, which starts the program with its own working
/// directory (`/` for a GUI app, the home folder for a
/// Terminal-run tool) and offers no option to pin another — so a
/// plain executable's relative argument paths, and any relative
/// path it opens itself, resolved against that directory instead
/// of the macro's folder, unlike Windows (`ShellExecuteW`
/// `lpDirectory` = cwd), Linux (direct spawn inherits the cwd,
/// `pkexec --keep-cwd`) and the macOS admin arm (the elevated
/// shell `cd`s first). A regular executable file therefore runs
/// directly, like those arms; everything else (document, folder,
/// `.app` bundle, scheme target, missing target) stays on `open`
/// so LaunchServices picks the associated app. The one
/// exception is a `.command`/`.tool` Terminal script: its whole
/// point is the Terminal association (a visible, interactive
/// window) that a detached direct spawn would silently bypass,
/// so it keeps going through `open` — and keeps Terminal's
/// working directory. `is_executable_file` is the caller's
/// metadata probe (regular file with an execute bit); pure so
/// the classification is unit-testable off-macOS.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn macos_open_file_is_direct_executable(path: &str, is_executable_file: bool) -> bool {
    if !is_executable_file {
        return false;
    }
    let lower = path.to_ascii_lowercase();
    !lower.ends_with(".command") && !lower.ends_with(".tool")
}

/// Absolutise the relative argument tokens of a macOS
/// document/app `OPEN FILE` that name an existing entry under
/// `cwd`. The opened app runs with LaunchServices' working
/// directory (see [`macos_open_file_is_direct_executable`]), and
/// the admin arm's shell `cd` does not reach it either, so a
/// relative argument path resolved against `/` instead of the
/// recorder's cwd. A token naming a real entry under `cwd` is
/// unambiguously that entry, so it is pinned to its absolute
/// spelling; every other token — flags, absolute paths, URLs,
/// plain words, a relative name that does not exist there yet
/// (an output file the app is to create) — passes verbatim, as
/// the macro authored it. The Windows-authored `sub\file`
/// spelling pins to the translated entry when only that exists,
/// like the target resolution; a literal backslash-named entry
/// wins. Pure with an injected existence probe so it is
/// unit-testable off-macOS.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn pin_open_file_argument_paths(
    arguments: &[String],
    cwd: &std::path::Path,
    exists: &dyn Fn(&std::path::Path) -> bool,
) -> Vec<String> {
    arguments
        .iter()
        .map(|arg| {
            if arg.is_empty() || !std::path::Path::new(arg).is_relative() {
                return arg.clone();
            }
            let literal = cwd.join(arg);
            if exists(&literal) {
                return literal.to_string_lossy().into_owned();
            }
            #[cfg(unix)]
            if arg.contains('\\') {
                let translated = cwd.join(arg.replace('\\', "/"));
                if exists(&translated) {
                    return translated.to_string_lossy().into_owned();
                }
            }
            arg.clone()
        })
        .collect()
}

/// Spawn an `OPEN FILE` program detached — detached from the
/// recorder's session/process group, stdio on `/dev/null`,
/// never waited on or killed by playback, a reaper thread so
/// it does not linger as a zombie — with `cwd` pinned as its
/// working directory, like the Linux direct arm. A
/// shebang-less text script retries through `/bin/sh` with its
/// arguments intact; a binary the kernel rejects with the
/// same ENOEXEC (wrong architecture, foreign format) must not
/// take that retry — the shell would parse it as script text
/// and report a launch that never happened — so it surfaces
/// as the spawn error, like the Linux arm's gate. That gate
/// needs the exec failure itself, which `Command` cannot
/// report here: with a `pre_exec` hook its forked child execs
/// through `execvp`, whose POSIX ENOEXEC fallback hands the
/// file to `/bin/sh` and spawns successfully, so the binary
/// was shell-parsed and the checked launch reported success
/// while nothing ran. `posix_spawnp` reports the exec failure
/// itself (and still searches `PATH` for a bare name), like
/// the Linux arm's spawn. Detach is a new session where
/// `posix_spawn` offers one (Linux `POSIX_SPAWN_SETSID`);
/// macOS `posix_spawn` has no setsid flag, so there the child
/// gets its own process group instead — a terminal Ctrl-C /
/// hangup aimed at the recorder's foreground group still
/// cannot reach it. Compiled on every Unix so the cwd
/// pinning and the ENOEXEC gate are unit-testable off-macOS;
/// only the macOS arm calls it.
#[cfg(unix)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn spawn_open_file_program_detached(
    program: &str,
    arguments: &[String],
    cwd: &std::path::Path,
) -> std::io::Result<()> {
    fn spawn_detached(
        program: &std::ffi::OsStr,
        arguments: &[String],
        cwd: &std::path::Path,
    ) -> std::io::Result<()> {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let nul_error = || {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "launch argument contains a NUL character",
            )
        };
        let mut c_argv: Vec<CString> = Vec::with_capacity(arguments.len() + 1);
        c_argv.push(CString::new(program.as_bytes()).map_err(|_| nul_error())?);
        for argument in arguments {
            c_argv.push(CString::new(argument.as_bytes()).map_err(|_| nul_error())?);
        }
        let c_cwd = CString::new(cwd.as_os_str().as_bytes()).map_err(|_| nul_error())?;
        // Environment snapshot for `envp`: `environ` is not a
        // portable symbol to extern on macOS, and the snapshot
        // is the environment `Command` would have inherited.
        let c_env: Vec<CString> = std::env::vars_os()
            .filter_map(|(key, value)| {
                let mut entry = key.as_bytes().to_vec();
                entry.push(b'=');
                entry.extend_from_slice(value.as_bytes());
                CString::new(entry).ok()
            })
            .collect();
        let mut argv_ptrs: Vec<*mut libc::c_char> =
            c_argv.iter().map(|arg| arg.as_ptr() as *mut _).collect();
        argv_ptrs.push(std::ptr::null_mut());
        let mut env_ptrs: Vec<*mut libc::c_char> =
            c_env.iter().map(|entry| entry.as_ptr() as *mut _).collect();
        env_ptrs.push(std::ptr::null_mut());
        #[cfg(target_os = "linux")]
        let detach_flag = libc::POSIX_SPAWN_SETSID;
        #[cfg(not(target_os = "linux"))]
        let detach_flag = libc::POSIX_SPAWN_SETPGROUP;
        // SAFETY: every pointer handed to libc below outlives
        // the call (`c_argv`/`c_env`/`c_cwd` and the pointer
        // vectors are owned here), and the attr/actions
        // objects are initialised before use and destroyed on
        // every path after; a nonzero return is the errno
        // itself, including the exec failure `posix_spawnp`
        // reports synchronously.
        let pid = unsafe {
            let mut attr = std::mem::MaybeUninit::<libc::posix_spawnattr_t>::uninit();
            let rc = libc::posix_spawnattr_init(attr.as_mut_ptr());
            if rc != 0 {
                return Err(std::io::Error::from_raw_os_error(rc));
            }
            let mut actions = std::mem::MaybeUninit::<libc::posix_spawn_file_actions_t>::uninit();
            let rc = libc::posix_spawn_file_actions_init(actions.as_mut_ptr());
            if rc != 0 {
                libc::posix_spawnattr_destroy(attr.as_mut_ptr());
                return Err(std::io::Error::from_raw_os_error(rc));
            }
            let dev_null = c"/dev/null";
            let mut rc = libc::posix_spawnattr_setflags(attr.as_mut_ptr(), detach_flag as _);
            #[cfg(not(target_os = "linux"))]
            if rc == 0 {
                // Own process group (pgroup 0 = the child's
                // pid): the detach macOS `posix_spawn` offers.
                rc = libc::posix_spawnattr_setpgroup(attr.as_mut_ptr(), 0);
            }
            if rc == 0 {
                rc = libc::posix_spawn_file_actions_addopen(
                    actions.as_mut_ptr(),
                    libc::STDIN_FILENO,
                    dev_null.as_ptr(),
                    libc::O_RDONLY,
                    0,
                );
            }
            if rc == 0 {
                rc = libc::posix_spawn_file_actions_addopen(
                    actions.as_mut_ptr(),
                    libc::STDOUT_FILENO,
                    dev_null.as_ptr(),
                    libc::O_WRONLY,
                    0,
                );
            }
            if rc == 0 {
                rc = libc::posix_spawn_file_actions_addopen(
                    actions.as_mut_ptr(),
                    libc::STDERR_FILENO,
                    dev_null.as_ptr(),
                    libc::O_WRONLY,
                    0,
                );
            }
            if rc == 0 {
                rc = libc::posix_spawn_file_actions_addchdir_np(
                    actions.as_mut_ptr(),
                    c_cwd.as_ptr(),
                );
            }
            let mut pid: libc::pid_t = 0;
            if rc == 0 {
                rc = libc::posix_spawnp(
                    &mut pid,
                    argv_ptrs[0],
                    actions.as_ptr(),
                    attr.as_ptr(),
                    argv_ptrs.as_ptr(),
                    env_ptrs.as_ptr(),
                );
            }
            libc::posix_spawn_file_actions_destroy(actions.as_mut_ptr());
            libc::posix_spawnattr_destroy(attr.as_mut_ptr());
            if rc != 0 {
                return Err(std::io::Error::from_raw_os_error(rc));
            }
            pid
        };
        std::thread::spawn(move || {
            let mut status: libc::c_int = 0;
            // SAFETY: `pid` is our spawned child and `status`
            // is a valid out-pointer; EINTR simply retries.
            loop {
                let rc = unsafe { libc::waitpid(pid, &mut status, 0) };
                if rc >= 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                    break;
                }
            }
        });
        Ok(())
    }
    match spawn_detached(std::ffi::OsStr::new(program), arguments, cwd) {
        Err(e) if e.raw_os_error() == Some(libc::ENOEXEC) && needs_shell_interpreter(program) => {
            let mut shell_args = Vec::with_capacity(arguments.len() + 1);
            shell_args.push(program.to_string());
            shell_args.extend(arguments.iter().cloned());
            spawn_detached(std::ffi::OsStr::new("/bin/sh"), &shell_args, cwd)
        }
        result => result,
    }
}

/// Whether `program` is a shebang-less text script the shell
/// should interpret after an ENOEXEC exec failure: no `#!` line
/// (a shebang script's ENOEXEC means a bad interpreter line the
/// shell cannot fix either) and no NUL byte in its head (a
/// binary). Mirrors the Linux arm's gate of the same name,
/// including its non-regular-file bound: the spawn that just
/// failed ENOEXEC confirms a regular executable first, but the
/// program can be swapped between that spawn and this probe — a
/// sync tool or cleanup replacing it mid-launch — and a plain
/// blocking open of a swapped-in FIFO/device (or a symlink to
/// one) would park playback forever, with no stop flag polled
/// here. The open is non-blocking so even a swap landing
/// between any metadata check and the open cannot park it, and
/// the opened fd is judged regular before any byte is read. A
/// symlink to a regular file still qualifies, as before.
#[cfg(unix)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn needs_shell_interpreter(program: &str) -> bool {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).custom_flags(libc::O_NONBLOCK);
    let Ok(mut file) = opts.open(program) else {
        return false;
    };
    if !file.metadata().is_ok_and(|md| md.is_file()) {
        return false;
    }
    let mut head = [0u8; 8192];
    let Ok(n) = file.read(&mut head) else {
        return false;
    };
    let head = &head[..n];
    !head.starts_with(b"#!") && !head.contains(&0)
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

    /// Regression (macOS copy of the Linux probe fixed in
    /// headless.rs): this `needs_shell_interpreter` opened the
    /// program with a plain blocking `File::open` and no
    /// regular-file check. The spawn that just failed ENOEXEC
    /// confirms a regular executable first, but a program swapped
    /// for a FIFO or device between that spawn and this probe —
    /// a sync tool or cleanup replacing the file mid-launch —
    /// parked playback in the open forever, with no stop flag
    /// polled on that path. A non-regular program must decline
    /// at once, like a missing or unreadable one, while regular
    /// scripts keep their verdicts. Compiled on every unix so
    /// Linux CI exercises the macOS probe.
    #[cfg(unix)]
    #[test]
    fn shell_interpreter_probe_declines_non_regular_program() {
        use std::os::unix::ffi::OsStrExt;
        let dir = std::env::temp_dir().join(format!(
            "openrecorder-macos-shell-probe-non-regular-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let fifo = dir.join("swapped-in-fifo");
        let c_path = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o755) }, 0);
        assert!(
            !needs_shell_interpreter(fifo.to_str().unwrap()),
            "FIFO program must decline instead of blocking the open"
        );
        let device = dir.join("device-link");
        std::os::unix::fs::symlink("/dev/zero", &device).unwrap();
        assert!(
            !needs_shell_interpreter(device.to_str().unwrap()),
            "device program must decline instead of being read"
        );

        // Regular files keep the probe's verdicts.
        let script = dir.join("no-shebang");
        std::fs::write(&script, "echo hi\n").unwrap();
        assert!(needs_shell_interpreter(script.to_str().unwrap()));
        let shebang = dir.join("with-shebang");
        std::fs::write(&shebang, "#!/bin/sh\necho hi\n").unwrap();
        assert!(!needs_shell_interpreter(shebang.to_str().unwrap()));
        let binary = dir.join("binary");
        std::fs::write(&binary, b"\x7fELF\0\0\0\0").unwrap();
        assert!(!needs_shell_interpreter(binary.to_str().unwrap()));
        assert!(!needs_shell_interpreter(
            dir.join("missing").to_str().unwrap()
        ));
        let _ = std::fs::remove_dir_all(&dir);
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

    /// Regression: a non-admin macOS `OPEN FILE` handed every
    /// target to `/usr/bin/open`, so the launched program's
    /// working directory was LaunchServices' choice (`/` for a
    /// GUI app, the home folder for a Terminal-run tool) instead
    /// of the recorder's — relative argument paths and the
    /// program's own relative reads/writes missed the macro's
    /// folder, unlike Windows (`lpDirectory` = cwd), Linux
    /// (direct spawn inherits, `pkexec --keep-cwd`) and the macOS
    /// admin arm (shell `cd`). A plain executable file must run
    /// directly so its cwd can be pinned; documents, folders,
    /// bundles and missing targets stay on `open`, and so do
    /// `.command`/`.tool` Terminal scripts, whose whole point is
    /// the Terminal association a direct spawn would bypass.
    #[test]
    fn macos_open_file_direct_executable_classification() {
        assert!(macos_open_file_is_direct_executable(
            "/usr/local/bin/tool",
            true
        ));
        assert!(macos_open_file_is_direct_executable("sub/tool.sh", true));
        // An executable document-extension file runs, like the
        // Linux direct arm and the macOS admin arm.
        assert!(macos_open_file_is_direct_executable("/tmp/notes.txt", true));
        // Not an executable regular file: document, folder,
        // bundle, scheme target or missing — `open` decides.
        assert!(!macos_open_file_is_direct_executable(
            "/tmp/notes.txt",
            false
        ));
        assert!(!macos_open_file_is_direct_executable(
            "/Applications/Foo.app",
            false
        ));
        assert!(!macos_open_file_is_direct_executable("mailto:a@b.c", false));
        // Terminal scripts keep their association.
        assert!(!macos_open_file_is_direct_executable(
            "/tmp/run.command",
            true
        ));
        assert!(!macos_open_file_is_direct_executable("/tmp/run.TOOL", true));
    }

    /// Regression: a document/app opened through `/usr/bin/open`
    /// runs with LaunchServices' working directory, so a relative
    /// argument path (`OPEN FILE Foo.app : rel.ini`) resolved
    /// against `/` instead of the recorder's cwd — the admin arm's
    /// shell `cd` never reached the app either. Relative tokens
    /// naming an existing entry under the cwd absolutise before
    /// `--args`; flags, absolute paths, URLs and relative tokens
    /// naming nothing there (a not-yet-created output name, a
    /// plain word) pass verbatim.
    #[test]
    fn pin_open_file_argument_paths_absolutises_existing_relative_entries() {
        use std::collections::HashSet;
        use std::path::{Path, PathBuf};
        let cwd = Path::new("/work");
        let existing: HashSet<PathBuf> = [
            "/work/rel.ini",
            "/work/sub/data.txt",
            "/work/-notes.txt",
            "/work/sub/win.ini",
        ]
        .iter()
        .map(PathBuf::from)
        .collect();
        let args: Vec<String> = [
            "--config",
            "rel.ini",
            "sub/data.txt",
            "missing.txt",
            "/abs/x.txt",
            "--flag",
            "-notes.txt",
            "https://example.com/x",
            "",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(
            pin_open_file_argument_paths(&args, cwd, &|p| existing.contains(p)),
            vec![
                "--config",
                "/work/rel.ini",
                "/work/sub/data.txt",
                "missing.txt",
                "/abs/x.txt",
                "--flag",
                "/work/-notes.txt",
                "https://example.com/x",
                "",
            ]
        );
        // Windows-authored `sub\file` spelling pins to the real
        // entry when only the translated spelling exists, like
        // the target resolution.
        #[cfg(unix)]
        assert_eq!(
            pin_open_file_argument_paths(&[r"sub\win.ini".to_string()], cwd, &|p| {
                existing.contains(p)
            }),
            vec!["/work/sub/win.ini"]
        );
    }

    /// Regression: the direct macOS `OPEN FILE` spawn must run
    /// the program in the recorder's working directory (see
    /// `macos_open_file_direct_executable_classification`), so
    /// its relative reads land in the macro's folder. The script
    /// is shebang-less text: the spawn must still run it (the
    /// `/bin/sh` ENOEXEC retry, like the Linux arm) instead of
    /// reporting a launch failure or opening an editor.
    #[cfg(unix)]
    #[test]
    fn spawn_open_file_program_detached_runs_in_given_cwd() {
        use std::os::unix::fs::PermissionsExt;
        let dir =
            std::env::temp_dir().join(format!("openrecorder-open-file-cwd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("rel.txt"), "relative-content\n").unwrap();
        let script = dir.join("tool");
        std::fs::write(&script, "pwd > \"$1\"; cat rel.txt >> \"$1\"\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let out = dir.join("out.txt");
        spawn_open_file_program_detached(
            script.to_str().unwrap(),
            &[out.to_string_lossy().into_owned()],
            &dir,
        )
        .unwrap();
        let mut content = String::new();
        for _ in 0..100 {
            if let Ok(text) = std::fs::read_to_string(&out) {
                if text.contains("relative-content") {
                    content = text;
                    break;
                }
                content = text;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let canonical = std::fs::canonicalize(&dir).unwrap();
        assert!(
            content.starts_with(&format!("{}\n", canonical.display())),
            "child cwd is not the given directory: {content:?}"
        );
        assert!(
            content.contains("relative-content"),
            "relative read missed the given directory: {content:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression: a binary the kernel rejects with ENOEXEC
    /// (wrong architecture, foreign format, corrupted) must
    /// surface as the spawn error, not be shell-parsed. The
    /// `Command` spawn this used to go through searches with
    /// `execvp`, whose POSIX ENOEXEC fallback hands the file to
    /// `/bin/sh` as a script: the spawn reported success, the
    /// shell exited 127 on the binary bytes, and the checked
    /// launch (Test launch / playback warning queue) called a
    /// program that never ran launched. The Linux arm already
    /// avoids `execvp` for exactly this; the marker line after
    /// the binary head proves the shell ran the file pre-fix.
    #[cfg(unix)]
    #[test]
    fn spawn_open_file_program_detached_rejects_enoexec_binary() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "openrecorder-open-file-enoexec-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("shell-ran-this");
        let program = dir.join("foreign-binary");
        let mut bytes = b"\x7fELF\x00garbage\x00\x01\x02\n".to_vec();
        bytes.extend_from_slice(format!("touch {}\n", marker.display()).as_bytes());
        std::fs::write(&program, bytes).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let result = spawn_open_file_program_detached(program.to_str().unwrap(), &[], &dir);
        assert_eq!(
            result.map_err(|e| e.raw_os_error()),
            Err(Some(libc::ENOEXEC)),
            "an ENOEXEC binary must surface as a spawn error"
        );
        assert!(
            !marker.exists(),
            "the binary was shell-parsed instead of rejected"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn macos_open_file_argv_forwards_arguments_after_args_flag() {
        // Regression: arguments used to be appended bare, so `open`
        // treated them as extra files to open and the target app
        // never received them.
        assert_eq!(
            macos_open_file_argv("/Applications/Foo.app", &split_arguments("--flag \"a b\"")),
            vec!["/Applications/Foo.app", "--args", "--flag", "a b"]
        );
        assert_eq!(
            macos_open_file_argv("/tmp/notes.txt", &[]),
            vec!["/tmp/notes.txt"]
        );
        assert_eq!(
            macos_open_file_argv("/tmp/notes.txt", &split_arguments("   ")),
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
                    &|dir, _limit| {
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

    /// Regression: the macOS bare-name `PATH` search stat'ed
    /// every entry without bound (duplicates included), so a
    /// huge or duplicate-flooded `PATH` stalled `OPEN FILE`
    /// playback probing dir after dir — the same class bounded
    /// for the Linux `OPEN FILE` searches, the `RUN CSHARP`
    /// dotnet lookup and the launcher autostart guard. The
    /// honoured entries are capped (256 unique dirs probed,
    /// 4096 entries scanned): a program only reachable past the
    /// caps reads as not found via `PATH` (the fixed standard
    /// locations still apply), while duplicates within the
    /// scanned bound do not consume the unique budget and
    /// empty/relative entries keep their meaning and order.
    #[test]
    fn macos_resolve_bare_name_path_search_is_bounded() {
        use std::cell::Cell;
        use std::collections::HashSet;
        use std::path::{Path, PathBuf};
        let resolve = |path_var: &str,
                       extra: &[PathBuf],
                       executable: &[&str],
                       probes: &Cell<usize>|
         -> Option<String> {
            let executable: HashSet<PathBuf> = executable.iter().map(PathBuf::from).collect();
            macos_resolve_bare_name(
                "tool",
                Path::new("/work"),
                Some(std::ffi::OsStr::new(path_var)),
                extra,
                &[],
                &|_| false,
                &|p| {
                    probes.set(probes.get() + 1);
                    executable.contains(p)
                },
                &|_, _| Vec::new(),
            )
        };

        // Past the unique-dir cap the program is not found via
        // `PATH`, and probing stops at the cap.
        let mut entries: Vec<String> = (0..300).map(|i| format!("/nonexistent-omr-{i}")).collect();
        entries.push("/real/bin".to_string());
        let flooded = entries.join(":");
        let probes = Cell::new(0);
        assert_eq!(
            resolve(&flooded, &[], &["/real/bin/tool"], &probes),
            None,
            "macOS PATH search unbounded"
        );
        assert_eq!(probes.get(), 256);

        // The fixed standard locations still apply past the cap.
        let probes = Cell::new(0);
        assert_eq!(
            resolve(
                &flooded,
                &[PathBuf::from("/opt/homebrew/bin")],
                &["/opt/homebrew/bin/tool"],
                &probes
            )
            .as_deref(),
            Some("/opt/homebrew/bin/tool")
        );
        assert_eq!(probes.get(), 257);

        // A duplicate flood past the scanned-entries bound is
        // not honoured, and the repeated dir is probed once.
        let mut entries = vec!["/nonexistent-omr-dup".to_string(); 5000];
        entries.push("/real/bin".to_string());
        let probes = Cell::new(0);
        assert_eq!(
            resolve(&entries.join(":"), &[], &["/real/bin/tool"], &probes),
            None,
            "duplicate PATH flood unbounded"
        );
        assert_eq!(probes.get(), 1);

        // Duplicates within the scanned bound do not consume
        // the unique budget, and a normal search still resolves.
        let mut entries = vec!["/nonexistent-omr-dup".to_string(); 300];
        entries.push("/real/bin".to_string());
        let probes = Cell::new(0);
        assert_eq!(
            resolve(&entries.join(":"), &[], &["/real/bin/tool"], &probes).as_deref(),
            Some("/real/bin/tool")
        );
        assert_eq!(probes.get(), 2);

        // Empty and relative entries keep their `PATH` meaning
        // and order (empty is the cwd, relative is pinned
        // against it); only exact duplicates are dropped.
        let probes = Cell::new(0);
        assert_eq!(
            resolve(":bin", &[], &["/work/tool"], &probes).as_deref(),
            Some("/work/tool")
        );
        let probes = Cell::new(0);
        assert_eq!(
            resolve("bin:/real/bin", &[], &["/work/bin/tool"], &probes).as_deref(),
            Some("/work/bin/tool")
        );
        let probes = Cell::new(0);
        assert_eq!(
            resolve("::/real/bin", &[], &["/real/bin/tool"], &probes).as_deref(),
            Some("/real/bin/tool")
        );
        assert_eq!(probes.get(), 2);
    }

    /// Regression: the case-folding bundle scan collected and
    /// folded every entry of every application folder without
    /// bound, so a stuffed user-writable `~/Applications`
    /// (millions of entries) stalled `OPEN FILE <bare name>`
    /// playback — and retained every name — on each launch,
    /// while the `PATH` search beside it was already capped.
    /// The scan shares one entry budget across folders; a
    /// folder past the remaining budget is skipped whole (the
    /// verdict must not depend on listing order) and spends
    /// the budget, like the Linux desktop-file scan. The
    /// exact-case pass runs first and is unaffected.
    #[test]
    fn macos_resolve_bare_name_app_scan_is_bounded() {
        use std::path::{Path, PathBuf};
        let apps = vec![
            PathBuf::from("/home/u/Applications"),
            PathBuf::from("/Applications"),
        ];
        let resolve = |listed: Vec<std::ffi::OsString>| {
            macos_resolve_bare_name(
                "safari",
                Path::new("/work"),
                Some(std::ffi::OsStr::new("/usr/bin")),
                &[],
                &apps,
                &|p| p == Path::new("/home/u/Applications/Safari.app"),
                &|_| false,
                &|dir, _limit| {
                    if dir == Path::new("/home/u/Applications") {
                        listed.clone()
                    } else {
                        vec![std::ffi::OsString::from("Safari.app")]
                    }
                },
            )
        };
        // A stuffed first folder is skipped whole and spends
        // the budget: neither its variant nor the later
        // folder's is reached by the folding scan.
        let mut stuffed: Vec<std::ffi::OsString> = (0..20_000)
            .map(|i| std::ffi::OsString::from(format!("Filler{i}.app")))
            .collect();
        stuffed.push(std::ffi::OsString::from("Safari.app"));
        assert_eq!(resolve(stuffed), None, "macOS app scan unbounded");
        // A normal folder still resolves its sole variant.
        assert_eq!(
            resolve(vec![std::ffi::OsString::from("Safari.app")]).as_deref(),
            Some("/home/u/Applications/Safari.app")
        );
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
                &|dir, _limit| {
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
        // Non-Latin expansions match in either direction too:
        // Armenian ligatures, Greek ypogegrammeni/
        // prosgegrammeni and dialytika/perispomeni/psili
        // letters, and the remaining Latin expansions. Each
        // pair is (expansion spelling, single-char spelling);
        // both typed directions must find the other bundle.
        for (expanded, single) in [
            // Armenian: մն մե մի վն մխ եւ.
            ("\u{0574}\u{0576}աց", "\u{FB13}աց"),
            ("\u{0574}\u{0565}ծ", "\u{FB14}ծ"),
            ("\u{0574}\u{056B}շտ", "\u{FB15}շտ"),
            ("\u{057E}\u{0576}աս", "\u{FB16}աս"),
            ("\u{0574}\u{056D}իթար", "\u{FB17}իթար"),
            ("\u{0565}\u{0582}րոպա", "\u{0587}րոպա"),
            // Greek ypogegrammeni/prosgegrammeni: ἀι (small
            // and capital), ἠι, ὠι, αι, ηι, ωι, ᾷ spelled out.
            ("\u{1F00}\u{03B9}δης", "\u{1F80}δης"),
            ("\u{1F00}\u{03B9}δης", "\u{1F88}δης"),
            ("\u{1F20}\u{03B9}δης", "\u{1F90}δης"),
            ("\u{1F20}\u{03B9}δης", "\u{1F98}δης"),
            ("\u{1F60}\u{03B9}δης", "\u{1FA0}δης"),
            ("\u{1F60}\u{03B9}δης", "\u{1FA8}δης"),
            ("\u{03B1}\u{03B9}δης", "\u{1FB3}δης"),
            ("\u{03B1}\u{03B9}δης", "\u{1FBC}δης"),
            ("\u{03B7}\u{03B9}δης", "\u{1FC3}δης"),
            ("\u{03B7}\u{03B9}δης", "\u{1FCC}δης"),
            ("\u{03C9}\u{03B9}δης", "\u{1FF3}δης"),
            ("\u{03C9}\u{03B9}δης", "\u{1FFC}δης"),
            ("\u{03B1}\u{0342}\u{03B9}δης", "\u{1FB7}δης"),
            // The combining ypogegrammeni spelling folds to
            // the same iota.
            ("\u{03B1}\u{0345}δης", "\u{1FB3}δης"),
            // Greek dialytika/perispomeni/psili letters.
            ("\u{03B9}\u{0308}\u{0301}δης", "\u{0390}δης"),
            ("\u{03B9}\u{0308}\u{0301}δης", "\u{1FD3}δης"),
            ("\u{03C5}\u{0308}\u{0301}δης", "\u{03B0}δης"),
            ("\u{03C5}\u{0308}\u{0301}δης", "\u{1FE3}δης"),
            ("\u{03B1}\u{0342}δης", "\u{1FB6}δης"),
            ("\u{03C5}\u{0313}δης", "\u{1F50}δης"),
            ("\u{03C1}\u{0313}δης", "\u{1FE4}δης"),
            // Remaining Latin expansions: ʼn, j + caron,
            // h/t/w/y + combining mark, a + half ring.
            ("\u{02BC}nasa", "\u{0149}asa"),
            ("j\u{030C}asa", "\u{01F0}asa"),
            ("h\u{0331}asa", "\u{1E96}asa"),
            ("t\u{0308}asa", "\u{1E97}asa"),
            ("w\u{030A}asa", "\u{1E98}asa"),
            ("y\u{030A}asa", "\u{1E99}asa"),
            ("a\u{02BE}asa", "\u{1E9A}asa"),
        ] {
            let expanded_bundle = format!("/Applications/{expanded}.app");
            let single_bundle = format!("/Applications/{single}.app");
            assert_eq!(
                both(single, &[&expanded_bundle]).as_deref(),
                Some(expanded_bundle.as_str()),
                "{single:?} -> {expanded:?}"
            );
            assert_eq!(
                both(expanded, &[&single_bundle]).as_deref(),
                Some(single_bundle.as_str()),
                "{expanded:?} -> {single:?}"
            );
        }
        // Cherokee already matched through plain lowercasing
        // (capital folds to the small letter), the opposite
        // normal form from CaseFolding.txt but the same
        // equivalence; pin both directions.
        assert_eq!(
            both("\u{AB70}test", &["/Applications/\u{13A0}test.app"]).as_deref(),
            Some("/Applications/\u{13A0}test.app")
        );
        assert_eq!(
            both("\u{13A0}test", &["/Applications/\u{AB70}test.app"]).as_deref(),
            Some("/Applications/\u{AB70}test.app")
        );
        // Exact name still beats a non-Latin variant in an
        // earlier folder.
        assert_eq!(
            both(
                "\u{03B1}\u{03B9}",
                &[
                    "/home/u/Applications/\u{1FB3}.app",
                    "/Applications/\u{03B1}\u{03B9}.app",
                ]
            )
            .as_deref(),
            Some("/Applications/\u{03B1}\u{03B9}.app")
        );
        // Two non-Latin variants in one folder are ambiguous
        // for a third spelling: decline; typing either exact
        // name still resolves.
        let armenian = [
            "/home/u/Applications/\u{FB13}աց.app",
            "/home/u/Applications/\u{0574}\u{0576}աց.app",
        ];
        assert_eq!(both("\u{0544}\u{0546}ԱՑ", &armenian), None);
        assert_eq!(
            both("\u{FB13}աց", &armenian).as_deref(),
            Some("/home/u/Applications/\u{FB13}աց.app")
        );
        assert_eq!(
            both("\u{0574}\u{0576}աց", &armenian).as_deref(),
            Some("/home/u/Applications/\u{0574}\u{0576}աց.app")
        );
        let greek = [
            "/home/u/Applications/\u{1FB3}.app",
            "/home/u/Applications/\u{03B1}\u{03B9}.app",
        ];
        assert_eq!(both("\u{0391}\u{0399}", &greek), None);
        assert_eq!(
            both("\u{1FB3}", &greek).as_deref(),
            Some("/home/u/Applications/\u{1FB3}.app")
        );
        // Genuinely different names do not collide: a single `s`
        // is not `ß`, a ligature is not one of its letters, and
        // `æ`/`œ` are distinct letters, not `ae`/`oe` spellings.
        assert_eq!(both("strase", &["/Applications/Straße.app"]), None);
        assert_eq!(both("fie", &["/Applications/ﬁle.app"]), None);
        assert_eq!(both("\u{0574}աց", &["/Applications/\u{FB13}աց.app"]), None);
        assert_eq!(both("\u{03B1}", &["/Applications/\u{1FB3}.app"]), None);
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

    /// Every multi-char (status `F`) mapping in Unicode's
    /// CaseFolding.txt, pinned exhaustively so a future edit
    /// cannot silently drop an expansion family (the Latin
    /// ligatures landed first; Armenian and Greek followed).
    /// The expansion itself must fold to itself, or the two
    /// spellings would not meet.
    #[test]
    fn fold_bundle_name_expands_every_full_fold() {
        for (single, expanded) in [
            ("\u{00DF}", "\u{0073}\u{0073}"),
            ("\u{0130}", "\u{0069}\u{0307}"),
            ("\u{0149}", "\u{02BC}\u{006E}"),
            ("\u{01F0}", "\u{006A}\u{030C}"),
            ("\u{0390}", "\u{03B9}\u{0308}\u{0301}"),
            ("\u{03B0}", "\u{03C5}\u{0308}\u{0301}"),
            ("\u{0587}", "\u{0565}\u{0582}"),
            ("\u{1E96}", "\u{0068}\u{0331}"),
            ("\u{1E97}", "\u{0074}\u{0308}"),
            ("\u{1E98}", "\u{0077}\u{030A}"),
            ("\u{1E99}", "\u{0079}\u{030A}"),
            ("\u{1E9A}", "\u{0061}\u{02BE}"),
            ("\u{1E9E}", "\u{0073}\u{0073}"),
            ("\u{1F50}", "\u{03C5}\u{0313}"),
            ("\u{1F52}", "\u{03C5}\u{0313}\u{0300}"),
            ("\u{1F54}", "\u{03C5}\u{0313}\u{0301}"),
            ("\u{1F56}", "\u{03C5}\u{0313}\u{0342}"),
            ("\u{1F80}", "\u{1F00}\u{03B9}"),
            ("\u{1F81}", "\u{1F01}\u{03B9}"),
            ("\u{1F82}", "\u{1F02}\u{03B9}"),
            ("\u{1F83}", "\u{1F03}\u{03B9}"),
            ("\u{1F84}", "\u{1F04}\u{03B9}"),
            ("\u{1F85}", "\u{1F05}\u{03B9}"),
            ("\u{1F86}", "\u{1F06}\u{03B9}"),
            ("\u{1F87}", "\u{1F07}\u{03B9}"),
            ("\u{1F88}", "\u{1F00}\u{03B9}"),
            ("\u{1F89}", "\u{1F01}\u{03B9}"),
            ("\u{1F8A}", "\u{1F02}\u{03B9}"),
            ("\u{1F8B}", "\u{1F03}\u{03B9}"),
            ("\u{1F8C}", "\u{1F04}\u{03B9}"),
            ("\u{1F8D}", "\u{1F05}\u{03B9}"),
            ("\u{1F8E}", "\u{1F06}\u{03B9}"),
            ("\u{1F8F}", "\u{1F07}\u{03B9}"),
            ("\u{1F90}", "\u{1F20}\u{03B9}"),
            ("\u{1F91}", "\u{1F21}\u{03B9}"),
            ("\u{1F92}", "\u{1F22}\u{03B9}"),
            ("\u{1F93}", "\u{1F23}\u{03B9}"),
            ("\u{1F94}", "\u{1F24}\u{03B9}"),
            ("\u{1F95}", "\u{1F25}\u{03B9}"),
            ("\u{1F96}", "\u{1F26}\u{03B9}"),
            ("\u{1F97}", "\u{1F27}\u{03B9}"),
            ("\u{1F98}", "\u{1F20}\u{03B9}"),
            ("\u{1F99}", "\u{1F21}\u{03B9}"),
            ("\u{1F9A}", "\u{1F22}\u{03B9}"),
            ("\u{1F9B}", "\u{1F23}\u{03B9}"),
            ("\u{1F9C}", "\u{1F24}\u{03B9}"),
            ("\u{1F9D}", "\u{1F25}\u{03B9}"),
            ("\u{1F9E}", "\u{1F26}\u{03B9}"),
            ("\u{1F9F}", "\u{1F27}\u{03B9}"),
            ("\u{1FA0}", "\u{1F60}\u{03B9}"),
            ("\u{1FA1}", "\u{1F61}\u{03B9}"),
            ("\u{1FA2}", "\u{1F62}\u{03B9}"),
            ("\u{1FA3}", "\u{1F63}\u{03B9}"),
            ("\u{1FA4}", "\u{1F64}\u{03B9}"),
            ("\u{1FA5}", "\u{1F65}\u{03B9}"),
            ("\u{1FA6}", "\u{1F66}\u{03B9}"),
            ("\u{1FA7}", "\u{1F67}\u{03B9}"),
            ("\u{1FA8}", "\u{1F60}\u{03B9}"),
            ("\u{1FA9}", "\u{1F61}\u{03B9}"),
            ("\u{1FAA}", "\u{1F62}\u{03B9}"),
            ("\u{1FAB}", "\u{1F63}\u{03B9}"),
            ("\u{1FAC}", "\u{1F64}\u{03B9}"),
            ("\u{1FAD}", "\u{1F65}\u{03B9}"),
            ("\u{1FAE}", "\u{1F66}\u{03B9}"),
            ("\u{1FAF}", "\u{1F67}\u{03B9}"),
            ("\u{1FB2}", "\u{1F70}\u{03B9}"),
            ("\u{1FB3}", "\u{03B1}\u{03B9}"),
            ("\u{1FB4}", "\u{03AC}\u{03B9}"),
            ("\u{1FB6}", "\u{03B1}\u{0342}"),
            ("\u{1FB7}", "\u{03B1}\u{0342}\u{03B9}"),
            ("\u{1FBC}", "\u{03B1}\u{03B9}"),
            ("\u{1FC2}", "\u{1F74}\u{03B9}"),
            ("\u{1FC3}", "\u{03B7}\u{03B9}"),
            ("\u{1FC4}", "\u{03AE}\u{03B9}"),
            ("\u{1FC6}", "\u{03B7}\u{0342}"),
            ("\u{1FC7}", "\u{03B7}\u{0342}\u{03B9}"),
            ("\u{1FCC}", "\u{03B7}\u{03B9}"),
            ("\u{1FD2}", "\u{03B9}\u{0308}\u{0300}"),
            ("\u{1FD3}", "\u{03B9}\u{0308}\u{0301}"),
            ("\u{1FD6}", "\u{03B9}\u{0342}"),
            ("\u{1FD7}", "\u{03B9}\u{0308}\u{0342}"),
            ("\u{1FE2}", "\u{03C5}\u{0308}\u{0300}"),
            ("\u{1FE3}", "\u{03C5}\u{0308}\u{0301}"),
            ("\u{1FE4}", "\u{03C1}\u{0313}"),
            ("\u{1FE6}", "\u{03C5}\u{0342}"),
            ("\u{1FE7}", "\u{03C5}\u{0308}\u{0342}"),
            ("\u{1FF2}", "\u{1F7C}\u{03B9}"),
            ("\u{1FF3}", "\u{03C9}\u{03B9}"),
            ("\u{1FF4}", "\u{03CE}\u{03B9}"),
            ("\u{1FF6}", "\u{03C9}\u{0342}"),
            ("\u{1FF7}", "\u{03C9}\u{0342}\u{03B9}"),
            ("\u{1FFC}", "\u{03C9}\u{03B9}"),
            ("\u{FB00}", "\u{0066}\u{0066}"),
            ("\u{FB01}", "\u{0066}\u{0069}"),
            ("\u{FB02}", "\u{0066}\u{006C}"),
            ("\u{FB03}", "\u{0066}\u{0066}\u{0069}"),
            ("\u{FB04}", "\u{0066}\u{0066}\u{006C}"),
            ("\u{FB05}", "\u{0073}\u{0074}"),
            ("\u{FB06}", "\u{0073}\u{0074}"),
            ("\u{FB13}", "\u{0574}\u{0576}"),
            ("\u{FB14}", "\u{0574}\u{0565}"),
            ("\u{FB15}", "\u{0574}\u{056B}"),
            ("\u{FB16}", "\u{057E}\u{0576}"),
            ("\u{FB17}", "\u{0574}\u{056D}"),
        ] {
            assert_eq!(fold_bundle_name(single), expanded, "{single:?}");
            assert_eq!(fold_bundle_name(expanded), expanded, "{expanded:?}");
        }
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
            macos_admin_shell_command(
                "/opt/my app/tool",
                &split_arguments("--flag \"a b\" $HOME \"it's\""),
                true,
                None
            ),
            "'/opt/my app/tool' '--flag' 'a b' '$HOME' 'it'\\''s' >/dev/null 2>&1 & pid=$!; sleep 0.25; kill -0 $pid 2>/dev/null && exit 0; wait $pid; code=$?; if [ $code -eq 126 ] || [ $code -eq 127 ]; then echo \"the program could not be executed, or exited immediately, with status $code\" >&2; exit $code; fi; exit 0"
        );
        assert_eq!(
            macos_admin_shell_command(
                "/tmp/it's notes.txt",
                &split_arguments("--flag"),
                false,
                None
            ),
            "'/usr/bin/open' '/tmp/it'\\''s notes.txt' '--args' '--flag'"
        );
        assert_eq!(
            macos_admin_shell_command("/Applications/Foo.app", &[], false, None),
            "'/usr/bin/open' '/Applications/Foo.app'"
        );
        // The recorder's working directory is entered first (and
        // quoted like every other token): `do shell script` does
        // not inherit it, so relative argument paths resolved
        // against the shell's cwd. An empty directory adds no
        // prefix.
        assert_eq!(
            macos_admin_shell_command(
                "/opt/tool",
                &split_arguments("--config rel.ini"),
                true,
                Some("/home/u/my macros")
            ),
            "cd '/home/u/my macros' || exit 126; '/opt/tool' '--config' 'rel.ini' >/dev/null 2>&1 & pid=$!; sleep 0.25; kill -0 $pid 2>/dev/null && exit 0; wait $pid; code=$?; if [ $code -eq 126 ] || [ $code -eq 127 ]; then echo \"the program could not be executed, or exited immediately, with status $code\" >&2; exit $code; fi; exit 0"
        );
        assert_eq!(
            macos_admin_shell_command("/tmp/notes.txt", &[], false, Some("/home/u/it's")),
            "cd '/home/u/it'\\''s' && '/usr/bin/open' '/tmp/notes.txt'"
        );
        assert_eq!(
            macos_admin_shell_command("/opt/tool", &[], true, Some("")),
            "'/opt/tool' >/dev/null 2>&1 & pid=$!; sleep 0.25; kill -0 $pid 2>/dev/null && exit 0; wait $pid; code=$?; if [ $code -eq 126 ] || [ $code -eq 127 ]; then echo \"the program could not be executed, or exited immediately, with status $code\" >&2; exit $code; fi; exit 0"
        );
    }

    /// Regression: the elevated direct-executable arm backgrounded
    /// the program with its output discarded and the shell exited
    /// 0 at once, so an exec failure (missing interpreter,
    /// wrong-architecture binary, `noexec` mount) — and a failed
    /// `cd` into the working directory — reported a successful
    /// checked launch while nothing ran elevated. Every other
    /// arm surfaces that failure (Windows synchronously, Linux
    /// through the `pkexec` reaper's 126/127 warning, the macOS
    /// document arm through `open`'s exit status). The command
    /// must report the shell's exec-failure statuses (126/127)
    /// after a short grace period, while a program that starts
    /// and keeps running — or exits quickly with its own status —
    /// still counts as launched and never blocks the shell.
    #[cfg(unix)]
    #[test]
    fn macos_admin_shell_command_reports_exec_failure() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "openrecorder-macos-admin-exec-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let script = |name: &str, body: &str| {
            let path = dir.join(name);
            std::fs::write(&path, body).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path.to_string_lossy().into_owned()
        };
        let run = |command: String| {
            std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(command)
                .output()
                .unwrap()
        };
        // Missing interpreter: the shell cannot exec it (126/127),
        // which must surface instead of silent success.
        let bad_interp = script("bad-interp", "#!/nonexistent/interpreter\necho hi\n");
        let out = run(macos_admin_shell_command(&bad_interp, &[], true, None));
        assert!(
            !out.status.success(),
            "exec failure reported as success: {out:?}"
        );
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("could not be executed"),
            "stderr does not name the failure: {out:?}"
        );
        // A working directory that cannot be entered must not
        // silently skip the launch either.
        let quick = script("quick", "#!/bin/sh\nexit 1\n");
        let missing_dir = dir.join("gone").to_string_lossy().into_owned();
        let out = run(macos_admin_shell_command(
            &quick,
            &[],
            true,
            Some(&missing_dir),
        ));
        assert!(
            !out.status.success(),
            "failed cd reported as success: {out:?}"
        );
        // A program that starts and exits quickly with its own
        // status was launched: success, like the other arms.
        let out = run(macos_admin_shell_command(&quick, &[], true, None));
        assert!(out.status.success(), "quick exit misreported: {out:?}");
        // A long-running program must not block the shell.
        let pid_file = dir.join("pid");
        let long = script(
            "long",
            &format!(
                "#!/bin/sh\necho $$ > {}\nexec sleep 30\n",
                pid_file.display()
            ),
        );
        let started = std::time::Instant::now();
        let out = run(macos_admin_shell_command(
            &long,
            &[],
            true,
            Some(dir.to_str().unwrap()),
        ));
        assert!(out.status.success(), "long-running launch failed: {out:?}");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "shell blocked on the program for {:?}",
            started.elapsed()
        );
        if let Ok(pid) = std::fs::read_to_string(&pid_file) {
            let _ = std::process::Command::new("kill").arg(pid.trim()).status();
        }
        let _ = std::fs::remove_dir_all(&dir);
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
