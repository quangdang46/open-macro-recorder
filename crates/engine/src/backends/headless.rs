//! `PlatformHost` + `PlaybackHost` implementation for `--play` / scheduled
//! runs. Port of the specification: no UI, every OS service call falls
//! through to the trait's no-op defaults. Interactive prompts resolve to
//! their "empty" answers when stdin is not a terminal — but when the
//! runner IS attached to a terminal (DOC-13 / internal notes BF2 residual),
//! the four prompt methods ask on stdin instead of auto-answering, so
//! `MESSAGE BOX` blocks like the specified modal OK dialog and `IF MESSAGE`
//! can actually take the Yes branch.

use std::fmt;
use std::io::{BufRead, IsTerminal, Write};

use crate::host::{PlatformHost, PlaybackHost};

/// IPlaybackHost for headless playback. `PlatformHost` is
/// intentionally left at its trait defaults: every OS operation is a safe
/// no-op / `false` / `None`, exactly like the specified `Host.*` delegates being
/// `null` in a console run.
pub struct HeadlessHost {
    /// Port of `HeadlessHost.IsStoppedFunc`. `None` means "always stopped",
    /// matching `IsStoppedFunc?.Invoke() ?? true`. `Sync` because
    /// `PlatformHost` requires it (the host is shared via `Arc`).
    is_stopped_func: Option<Box<dyn Fn() -> bool + Send + Sync>>,
}

impl HeadlessHost {
    pub fn new() -> Self {
        warn_no_os_backend_once();
        Self::new_without_backend_warning()
    }

    /// Constructor for hosts that are NOT the platform backend:
    /// `LinuxHost` wraps a `HeadlessHost` for its process/launcher ops
    /// but has its own (accurate) X11 availability warning, and the
    /// prompt-role hosts (`RunnerPlaybackHost`, `--play`'s playback
    /// host, `create_playback_host`) delegate prompts while a real
    /// platform host does the OS work — the generic "no OS backend"
    /// notice would be a false alarm there (it fired on every Linux
    /// compiled-exe/`--play` run, working backend or not).
    pub fn new_without_backend_warning() -> Self {
        Self {
            is_stopped_func: None,
        }
    }

    /// Install the stop predicate (e.g. a shutdown flag polled by the runner).
    pub fn set_is_stopped_func(&mut self, func: impl Fn() -> bool + Send + Sync + 'static) {
        self.is_stopped_func = Some(Box::new(func));
    }

    /// Host for playback loops that must NOT look stopped: installs a
    /// `|| false` predicate so `is_stopped()` reports `false` instead of
    /// the `HeadlessHost::new()` default of `true` (which would make the
    /// engine believe playback already stopped). For real headless runs
    /// that need a stop signal, use [`HeadlessHost::new`] +
    /// [`set_is_stopped_func`](Self::set_is_stopped_func) with a live flag.
    pub fn for_playback() -> Self {
        let mut host = Self::new();
        host.set_is_stopped_func(|| false);
        host
    }
}

/// W10-linux decision (docs/internal design notes BJ1): the specified behaviour never
/// shipped off Windows. Since ENG-10, Linux `create_host()` returns
/// the real X11 `LinuxHost` (which warns itself when no DISPLAY is
/// usable and constructs its inner `HeadlessHost` without this
/// notice); this warning now covers direct `HeadlessHost` platform
/// use and the remaining no-backend OSes, where OS-effecting
/// `PlatformHost` methods are trait-default no-ops and playback
/// would otherwise "succeed" having injected nothing. ONE stderr
/// notice per process. Port-extension warning — the specified has no
/// equivalent because the binary cannot run there at all.
#[cfg(all(not(target_os = "macos"), not(windows)))]
fn warn_no_os_backend_once() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        eprintln!(
            "openrecorder: warning: no OS backend on this platform — \
             input, screen, window and clipboard commands will be no-ops"
        );
    });
}

#[cfg(any(target_os = "macos", windows))]
fn warn_no_os_backend_once() {}

impl Default for HeadlessHost {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for HeadlessHost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HeadlessHost")
            .field("is_stopped_func", &self.is_stopped_func.is_some())
            .finish()
    }
}

/// DOC-13 (internal notes BF2 residual): the headless prompt answers are
/// only "empty" when there is nobody to ask. A compiled exe / `--play`
/// run attached to a terminal is the Linux analogue of the specified modal
/// dialog — the user IS there, so ask them. Gated on
/// `stdin().is_terminal()`: piped stdin, `/dev/null`, cron, tests and
/// `OPENRECORDER_RUN_NO_UI` automation all keep the old auto-answers
/// and can never wedge waiting for input that will never arrive.
fn terminal_stdin() -> bool {
    std::io::stdin().is_terminal()
}

/// Print `prompt` to stdout, flush, and read one line from `stdin`.
/// Returns `None` on EOF / read error — the caller falls back to the
/// empty answer, exactly like a dismissed dialog. `stdin` is injected
/// (like `openrecorder-compile`'s `confirm_overwrite`) so tests can
/// drive the prompts without a terminal.
fn read_prompt_line(prompt: &str, stdin: &mut dyn BufRead) -> Option<String> {
    print!("{prompt}");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    match stdin.read_line(&mut line) {
        Ok(0) | Err(_) => None,
        Ok(_) => {
            if line.ends_with('\n') {
                line.pop();
                if line.ends_with('\r') {
                    line.pop();
                }
            }
            Some(line)
        }
    }
}

/// Yes iff the answer is `y` / `yes` (case-insensitive, whitespace
/// trimmed) — the terminal analogue of clicking Yes; anything else,
/// including an empty line, is No like the specified dialog's X button.
fn parse_yes_no(line: &str) -> bool {
    matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

/// `PromptForm` Integer mode clamps to its `NumericUpDown` range
/// (Min=0, Max=100000 — same clamp as `RunnerPlaybackHost::answer_for`
/// in `crates/app/src/runner_prompt.rs`); an empty line keeps the
/// engine default and an unparsable line falls back to it too, like an
/// unanswered headless prompt.
fn parse_prompt_int(line: &str, default_value: i32) -> i32 {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return default_value;
    }
    trimmed
        .parse::<i32>()
        .map(|v| v.clamp(0, 100_000))
        .unwrap_or(default_value)
}

impl PlatformHost for HeadlessHost {
    /// cross-platform design's `Host.ProcessExists` null-delegate fallback runs a real
    /// process scan even headless — `--play` macros with `IF PROCESS
    /// EXISTS`/`WAIT FOR PROCESS` must see live processes, not always
    /// false. Delegate to the platform enumeration where one exists.
    #[cfg(windows)]
    fn process_exists(&self, name: &str, treat_as_regex: bool) -> bool {
        crate::backends::windows::process::process_exists(name, treat_as_regex)
    }
    #[cfg(target_os = "macos")]
    fn process_exists(&self, name: &str, treat_as_regex: bool) -> bool {
        crate::backends::macos::process::process_exists(name, treat_as_regex)
    }
    #[cfg(target_os = "macos")]
    fn process_exists_checked(&self, name: &str, treat_as_regex: bool) -> Option<bool> {
        crate::backends::macos::process::process_exists_checked(name, treat_as_regex)
    }
    // The `#[cfg(target_os = "linux")]` impls below are Linux-only: the
    // `/proc` scan and `xdg-open` helpers don't exist on other unixes, so
    // FreeBSD & co. fall through to the trait's safe no-op defaults (the
    // same "no real backend" situation as before these helpers existed).
    // Linux has no real backend either, but `/proc` still exposes live
    // process names — `IF PROCESS EXISTS`/`WAIT FOR PROCESS` get the
    // same real scan the cross-platform design null-delegate fallback provided.
    #[cfg(target_os = "linux")]
    fn process_names(&self) -> Vec<String> {
        linux_process_names()
    }
    #[cfg(target_os = "linux")]
    fn process_exists(&self, name: &str, treat_as_regex: bool) -> bool {
        crate::backends::process_match::process_name_matches(
            &linux_process_names(),
            name,
            treat_as_regex,
        )
    }
    // Linux `OPEN WEBSITE`/`OPEN FILE`: .NET `Process.Start` on Unix —
    // `xdg-open` for URLs, direct exec for files (args split
    // quote-aware like .NET's `ParseArgumentsIntoList`). Bounded wait
    // like the macOS backend's `Run` (`WaitForExit(5000)`): a dropped
    // `Child` leaves a zombie and an unbounded `wait()` can hang the
    // playback thread on a wedged helper.
    #[cfg(target_os = "linux")]
    fn open_url(&self, url: &str) {
        let mut cmd = std::process::Command::new("xdg-open");
        cmd.arg(url);
        let _ = run_bounded(cmd, std::time::Duration::from_secs(5));
    }
    #[cfg(target_os = "linux")]
    fn open_url_checked(&self, url: &str) -> Result<(), String> {
        let mut cmd = std::process::Command::new("xdg-open");
        cmd.arg(url);
        run_bounded(cmd, std::time::Duration::from_secs(5)).map_err(|e| e.to_string())
    }
    #[cfg(target_os = "linux")]
    fn open_file(&self, path: &str, arguments: &str, _run_as_admin: bool) {
        let mut cmd = std::process::Command::new(path);
        cmd.args(crate::backends::split_arguments(arguments));
        let _ = run_bounded(cmd, std::time::Duration::from_secs(5));
    }
    #[cfg(target_os = "linux")]
    fn process_exists_checked(&self, name: &str, treat_as_regex: bool) -> Option<bool> {
        crate::backends::process_match::process_name_matches_checked(
            &linux_process_names(),
            name,
            treat_as_regex,
        )
    }
}

/// Spawn `cmd` and wait up to `timeout` for it to exit — the Linux
/// analogue of the macOS backend's `output_with_timeout` /
/// cross-platform design `WaitForExit(5000)`. `Err` only when the spawn itself (or the
/// wait) fails; a child killed at the deadline still counts as `Ok`
/// since the launch succeeded. No `wait-timeout` dep: poll `try_wait`
/// like the macOS helper.
#[cfg(target_os = "linux")]
fn run_bounded(
    mut cmd: std::process::Command,
    timeout: std::time::Duration,
) -> Result<(), std::io::Error> {
    let mut child = cmd.spawn()?;
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait()? {
            Some(_) => return Ok(()),
            None if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            None => {
                let _ = child.kill();
                let _ = child.wait();
                return Ok(());
            }
        }
    }
}

/// `/proc/<pid>/comm` names — the closest Linux analogue of
/// `Process.ProcessName` (exe basename, no extension). Entries that
/// vanish mid-scan are skipped. `comm` is kernel-truncated to 15
/// bytes, so a long-named binary (`verylongprocessname123`) used to
/// appear — and only match — as its 15-byte prefix; when the
/// `/proc/<pid>/exe` basename proves the truncation (comm is exactly
/// its first 15 bytes) the full basename is reported instead. The
/// prefix proof keeps interpreter/script semantics intact: a process
/// whose comm was set independently (script name, `prctl` rename)
/// still reports comm unless it is precisely a truncated exe name.
#[cfg(target_os = "linux")]
fn linux_process_names() -> Vec<String> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .filter_map(|e| {
            let pid = e.ok()?.file_name();
            let pid = pid.to_string_lossy();
            if !pid.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let comm = std::fs::read(format!("/proc/{pid}/comm")).ok()?;
            let exe = std::fs::read_link(format!("/proc/{pid}/exe")).ok();
            linux_process_name(&comm, exe.as_deref())
        })
        .collect()
}

/// One process name from its raw `comm` bytes (newline-terminated,
/// possibly truncated mid-UTF-8 at 15 bytes) and optional exe path.
/// See [`linux_process_names`] for the truncation-proof rule.
#[cfg(target_os = "linux")]
fn linux_process_name(comm: &[u8], exe: Option<&std::path::Path>) -> Option<String> {
    let comm = match comm.iter().rposition(|b| *b != b'\n' && *b != 0) {
        Some(end) => &comm[..=end],
        None => return None,
    };
    if comm.len() == 15 {
        if let Some(base) = exe
            .and_then(|p| p.file_name())
            .map(|n| n.as_encoded_bytes())
        {
            // A deleted binary's exe link gains a " (deleted)" suffix.
            let base = base.strip_suffix(b" (deleted)").unwrap_or(base);
            if base.len() > 15 && &base[..15] == comm {
                return Some(String::from_utf8_lossy(base).into_owned());
            }
        }
    }
    let name = String::from_utf8_lossy(comm).trim().to_string();
    (!name.is_empty()).then_some(name)
}

impl PlaybackHost for HeadlessHost {
    /// `IsStopped => IsStoppedFunc?.Invoke() ?? true` — TRUE when unset.
    fn is_stopped(&self) -> bool {
        self.is_stopped_func.as_ref().map(|f| f()).unwrap_or(true)
    }

    /// `StopPlayback() => IsStoppedFunc?.Invoke()` — invokes the predicate
    /// and discards the result (faithful to the specified oddity).
    fn stop_playback(&mut self) {
        if let Some(f) = &self.is_stopped_func {
            f();
        }
    }

    /// `ShowMessage(text) => Console.WriteLine(text)`.
    fn show_message(&self, text: &str) {
        // `Console.WriteLine` -> stdout, not stderr.
        println!("{text}");
    }

    /// `MessageBox.Show(text, caption)` — modal like the specified call, so on
    /// a terminal it blocks on Enter via `show_message_blocking` (the
    /// caption is dropped in the print, like the trait default — the
    /// text is what the user must see).
    fn show_message_captioned(&self, text: &str, _caption: &str) {
        self.show_message_blocking(text);
    }

    /// `TopMostMessageBox(..., "Message", OK, icon 64)` — the specified modal
    /// OK dialog BLOCKS the playback thread until dismissed. On a
    /// terminal the Enter key is the dismissal; piped/non-TTY stdin
    /// keeps the old non-blocking print so automation never wedges.
    fn show_message_blocking(&self, text: &str) {
        self.show_message(text);
        if terminal_stdin() {
            let stdin = std::io::stdin();
            let mut lock = stdin.lock();
            let _ = read_prompt_line("[Press Enter to continue] ", &mut lock);
        }
    }

    /// `TopMostMessageBox(..., "Question", YesNo, icon 32)` — on a
    /// terminal the user answers `y`/`n`; anywhere else the No branch,
    /// matching the old `HeadlessHost` default.
    fn confirm_yes_no(&self, text: &str) -> bool {
        if !terminal_stdin() {
            return false;
        }
        let stdin = std::io::stdin();
        let mut lock = stdin.lock();
        match read_prompt_line(&format!("{text} [y/N] "), &mut lock) {
            Some(line) => parse_yes_no(&line),
            None => false,
        }
    }

    /// `PromptForm` String/StringMultiLine — on a terminal read one
    /// line verbatim (only the line ending is stripped; the specified text
    /// box returns its contents untrimmed). Non-TTY keeps `""`.
    fn prompt_string(&self, text: &str, _multiline: bool) -> String {
        if !terminal_stdin() {
            return String::new();
        }
        let stdin = std::io::stdin();
        let mut lock = stdin.lock();
        read_prompt_line(&format!("{text} "), &mut lock).unwrap_or_default()
    }

    /// `PromptForm` Integer mode — on a terminal read one line and
    /// parse + clamp it (0..=100000, like the specified `NumericUpDown`);
    /// empty / unparsable / non-TTY keeps `default_value`.
    fn prompt_int(&self, text: &str, default_value: i32) -> i32 {
        if !terminal_stdin() {
            return default_value;
        }
        let stdin = std::io::stdin();
        let mut lock = stdin.lock();
        match read_prompt_line(&format!("{text} [{default_value}]: "), &mut lock) {
            Some(line) => parse_prompt_int(&line, default_value),
            None => default_value,
        }
    }

    /// `RunOnUiThread(action) => action()` — there is no UI thread.
    fn run_on_ui_thread(&self, action: Box<dyn FnOnce() + Send>) {
        action();
    }

    // `pause_playback` / `resume_playback` / `pause_play_wait_for_user`
    // / `resume_play_wait_for_user` stay trait-default no-ops.
    fn pause_playback(&mut self) {}
    fn resume_playback(&mut self) {}
    fn pause_play_wait_for_user(&mut self) {}
    fn resume_play_wait_for_user(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    #[test]
    fn is_stopped_defaults_to_true() {
        let host = HeadlessHost::new();
        assert!(host.is_stopped());
    }

    #[test]
    fn for_playback_reports_not_stopped() {
        // `HeadlessHost::new()` defaults `is_stopped` to true (C#
        // `IsStoppedFunc?.Invoke() ?? true`) — a footgun for playback
        // loops. `for_playback` installs `|| false`.
        let host = HeadlessHost::for_playback();
        assert!(!host.is_stopped());
        // stop_playback still just invokes the predicate (discards result).
        let mut host = host;
        host.stop_playback();
        assert!(!host.is_stopped());
    }

    #[test]
    fn is_stopped_uses_installed_func() {
        let mut host = HeadlessHost::new();
        let flag = Arc::new(AtomicBool::new(false));
        let flag2 = flag.clone();
        host.set_is_stopped_func(move || flag2.load(Ordering::SeqCst));
        assert!(!host.is_stopped());
        flag.store(true, Ordering::SeqCst);
        assert!(host.is_stopped());
    }

    #[test]
    fn prompts_resolve_to_empty_answers() {
        let host = HeadlessHost::new();
        assert!(!host.confirm_yes_no("continue?"));
        assert_eq!(host.prompt_string("name?", true), "");
        assert_eq!(host.prompt_int("count?", 7), 7);
    }

    /// DOC-13 helpers — driven through an injected `BufRead` so no
    /// terminal is needed (the `is_terminal` gate itself is what keeps
    /// the test above on the empty answers under `cargo test`).
    #[test]
    fn yes_no_parsing() {
        assert!(parse_yes_no("y"));
        assert!(parse_yes_no("Y"));
        assert!(parse_yes_no("yes"));
        assert!(parse_yes_no("YES"));
        assert!(parse_yes_no("  Yes  "));
        assert!(!parse_yes_no(""));
        assert!(!parse_yes_no("n"));
        assert!(!parse_yes_no("no"));
        assert!(!parse_yes_no("maybe"));
        assert!(!parse_yes_no("yep"));
    }

    #[test]
    fn prompt_int_parsing_and_clamping() {
        assert_eq!(parse_prompt_int("42", 7), 42);
        assert_eq!(parse_prompt_int("0", 7), 0);
        // Empty line keeps the default (C# NumericUpDown keeps Value).
        assert_eq!(parse_prompt_int("", 7), 7);
        assert_eq!(parse_prompt_int("   ", 7), 7);
        // PromptForm NumericUpDown range 0..=100000.
        assert_eq!(parse_prompt_int("100001", 7), 100_000);
        assert_eq!(parse_prompt_int("-5", 7), 0);
        assert_eq!(parse_prompt_int("99999999999999999999", 7), 7);
        assert_eq!(parse_prompt_int("abc", 7), 7);
        assert_eq!(parse_prompt_int("12x", 7), 7);
    }

    #[test]
    fn read_prompt_line_strips_only_line_ending() {
        // Verbatim otherwise: leading/trailing spaces are user input
        // (the specified text box returns its contents untrimmed).
        let mut input: &[u8] = b"  hello world  \r\n";
        assert_eq!(
            read_prompt_line("q? ", &mut input).as_deref(),
            Some("  hello world  ")
        );
        // LF-only ending.
        let mut input: &[u8] = b"second\n";
        assert_eq!(
            read_prompt_line("q? ", &mut input).as_deref(),
            Some("second")
        );
        // EOF with no bytes -> None (caller falls back to the empty
        // answer, like a dismissed dialog).
        let mut input: &[u8] = b"";
        assert_eq!(read_prompt_line("q? ", &mut input), None);
        // EOF after a partial line still yields the line.
        let mut input: &[u8] = b"partial";
        assert_eq!(
            read_prompt_line("q? ", &mut input).as_deref(),
            Some("partial")
        );
    }

    #[test]
    fn platform_ops_are_safe_noops() {
        let host = HeadlessHost::new();
        assert_eq!(host.get_cursor_pos(), None);
        assert_eq!(host.screen_width(), 0);
        assert!(!host.window_exists("x", false));
        // `process_exists` delegates to the real platform scan (S12) —
        // use a name no real process can match (empty would match-all
        // like .NET's full-scan fallback, not panic).
        assert!(!host.process_exists("zzz_no_such_process_zzz", false));
        assert!(!host.block_input(true));
        assert!(!host.mouse_buttons_swapped());
    }

    /// Regression: `comm` truncates at 15 bytes, so a long-named
    /// binary only matched (and only showed in the process combo) as
    /// its prefix. The exe basename restores the full name only when
    /// comm is exactly its truncated prefix.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_process_name_restores_truncated_comm() {
        use std::path::Path;
        assert_eq!(
            linux_process_name(
                b"verylongprocess\n",
                Some(Path::new("/tmp/verylongprocessname123"))
            )
            .as_deref(),
            Some("verylongprocessname123")
        );
        // Deleted binary: the " (deleted)" suffix is not part of the name.
        assert_eq!(
            linux_process_name(
                b"verylongprocess\n",
                Some(Path::new("/tmp/verylongprocessname123 (deleted)"))
            )
            .as_deref(),
            Some("verylongprocessname123")
        );
        // Short names and independently-set comm (script/interpreter)
        // keep comm even when an exe link exists.
        assert_eq!(
            linux_process_name(b"sleep\n", Some(Path::new("/usr/bin/sleep"))).as_deref(),
            Some("sleep")
        );
        assert_eq!(
            linux_process_name(b"my-script-name1\n", Some(Path::new("/usr/bin/python3")))
                .as_deref(),
            Some("my-script-name1")
        );
        // No exe link (kernel thread / other user): truncated comm is
        // still reported rather than dropping the process.
        assert_eq!(
            linux_process_name(b"verylongprocess\n", None).as_deref(),
            Some("verylongprocess")
        );
        assert_eq!(linux_process_name(b"\n", None), None);
    }

    #[test]
    fn run_on_ui_thread_executes_inline() {
        let host = HeadlessHost::new();
        let ran = Arc::new(AtomicBool::new(false));
        let ran2 = ran.clone();
        host.run_on_ui_thread(Box::new(move || ran2.store(true, Ordering::SeqCst)));
        assert!(ran.load(Ordering::SeqCst));
    }
}
