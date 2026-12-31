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

#[cfg(target_os = "linux")]
use crate::host::bounded_warning_line;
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
    /// host) delegate prompts while a real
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
        crate::err_line!(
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

/// Whether a blocking MESSAGE BOX must ALSO echo its text to stderr:
/// the text itself keeps `Console.WriteLine` stdout parity and the
/// "[Press Enter]" prompt goes to stderr, so with stdin on a terminal
/// but stdout redirected to a log the user was asked to dismiss a
/// message they could not see (every other prompt carries its label
/// on stderr already). Echo only in that split case — both-terminal
/// would double-print, and non-terminal stdin never blocks.
fn message_needs_stderr_echo(stdin_terminal: bool, stdout_terminal: bool) -> bool {
    stdin_terminal && !stdout_terminal
}

/// Print `prompt` to stderr, flush, and read one line from `stdin`.
/// Stderr, not stdout: the prompt blocks playback, so it must stay
/// visible when stdout is redirected to a log (the MESSAGE BOX text
/// itself keeps the `Console.WriteLine` stdout parity). Returns
/// `None` on EOF / read error — the caller falls back to the
/// empty answer, exactly like a dismissed dialog. `stdin` is injected
/// (like `openrecorder-compile`'s `confirm_overwrite`) so tests can
/// drive the prompts without a terminal.
fn read_prompt_line(prompt: &str, stdin: &mut dyn BufRead) -> Option<String> {
    read_prompt_line_to(prompt, stdin, &mut std::io::stderr().lock())
}

/// Most bytes one headless prompt answer may retain. Generous for
/// a typed/pasted answer (yes/no, a REPEAT count, a clipboard
/// string) and in line with the repo's other input caps (64 KiB
/// single-instance request, 16 MiB settings store), while keeping
/// a huge/hostile stdin line from being held whole in memory
/// before the caller parses or clamps it.
const MAX_PROMPT_LINE_BYTES: usize = 1024 * 1024;

/// Split out with the prompt writer injected so tests can drive a
/// failing stderr. The prompt write is lossy: `eprint!` panics on a
/// broken/full stderr (`--play` in a terminal whose stderr was
/// redirected to a closed pipe or `/dev/full`), which surfaced as
/// "Error executing command …: unknown panic" and aborted the
/// prompt command instead of just asking unseen.
///
/// The line read is bounded: at most [`MAX_PROMPT_LINE_BYTES`]
/// bytes are retained and the remainder of an oversized line is
/// drained/discarded, so the next prompt reads the next line, not
/// the tail. Semantics otherwise match `BufRead::read_line`:
/// only a `\n` (and a `\r` immediately before it) is stripped,
/// EOF with no bytes and read errors yield `None`, a partial
/// final line still answers, and invalid UTF-8 in the retained
/// bytes yields `None` (a partial character cut by the cap is
/// dropped instead; bytes past the cap are discarded unvalidated).
fn read_prompt_line_to(
    prompt: &str,
    stdin: &mut dyn BufRead,
    out: &mut dyn Write,
) -> Option<String> {
    let _ = write!(out, "{prompt}");
    let _ = out.flush();
    let mut retained: Vec<u8> = Vec::new();
    let mut discarded = false;
    let mut saw_lf = false;
    loop {
        let buf = match stdin.fill_buf() {
            Ok(buf) => buf,
            // `read_line`/`read_until` retry interrupted reads.
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        };
        if buf.is_empty() {
            break; // EOF
        }
        let (content_len, lf) = match buf.iter().position(|&b| b == b'\n') {
            Some(i) => (i, true),
            None => (buf.len(), false),
        };
        let keep = (MAX_PROMPT_LINE_BYTES - retained.len()).min(content_len);
        retained.extend_from_slice(&buf[..keep]);
        discarded |= keep < content_len;
        stdin.consume(content_len + usize::from(lf));
        if lf {
            saw_lf = true;
            break;
        }
    }
    if retained.is_empty() && !saw_lf {
        return None; // EOF with no bytes
    }
    // Strip a CR only when it immediately preceded the LF in the
    // stream: with bytes discarded between the retained tail and
    // the LF, a trailing CR is answer content, not line ending.
    if saw_lf && !discarded && retained.last() == Some(&b'\r') {
        retained.pop();
    }
    match String::from_utf8(retained) {
        Ok(line) => Some(line),
        Err(e) => {
            let err = e.utf8_error();
            if discarded && err.error_len().is_none() {
                // The cap cut a multi-byte character: keep the
                // valid prefix instead of failing the answer.
                let mut bytes = e.into_bytes();
                bytes.truncate(err.valid_up_to());
                String::from_utf8(bytes).ok()
            } else {
                None
            }
        }
    }
}

/// Terminal `PAUSE PLAYBACK`: block until Enter (or EOF, like a
/// dismissed dialog) and report the pause satisfied, so the engine
/// does not also park paused — a `--play` run has no strip to resume
/// from, and without this the command hung silently forever in a
/// terminal (Enter presses went nowhere). Injected `stdin` for tests.
fn pause_until_enter(stdin: &mut dyn BufRead) -> bool {
    let _ = read_prompt_line("[Playback paused — press Enter to resume] ", stdin);
    true
}

/// Yes iff the answer is `y` / `yes` (case-insensitive, whitespace
/// trimmed) — the terminal analogue of clicking Yes; anything else,
/// including an empty line, is No like the specified dialog's X button.
fn parse_yes_no(line: &str) -> bool {
    matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

/// `PromptForm` Integer mode (the REPEAT prompt-for-count, the
/// only caller) clamps to its `NumericUpDown` range (Min=0,
/// Max=100000); an empty line keeps the engine default. The text
/// grammar is the GUI field's
/// ([`crate::command::parse_updown_int_zero_is_value`]) so a count
/// typed here resolves exactly as it would in the GUI or compiled
/// runner: 0 repeats is a deliberate value (skip the loop), so a
/// typed negative or a fraction truncating to 0 is invalid
/// (`None` — the caller re-prompts) instead of silently skipping
/// the loop, like unparsable text.
fn parse_prompt_int(line: &str, default_value: i32) -> Option<i32> {
    if line
        .trim_matches(crate::command::is_dotnet_white)
        .is_empty()
    {
        return Some(default_value);
    }
    crate::command::parse_updown_int_zero_is_value(line, 100_000)
}

/// Terminal REPEAT prompt loop: re-prompt on an invalid count
/// (negative / fraction-to-zero / unparsable) like the GUI prompt
/// keeping its dialog open; EOF keeps the engine default, like a
/// dismissed dialog. Injected `stdin` for tests.
fn prompt_int_from(stdin: &mut dyn BufRead, text: &str, default_value: i32) -> i32 {
    loop {
        match read_prompt_line(&format!("{text} [{default_value}]: "), stdin) {
            None => return default_value,
            Some(line) => match parse_prompt_int(&line, default_value) {
                Some(value) => return value,
                None => {
                    let _ = writeln!(std::io::stderr().lock(), "Invalid number.");
                }
            },
        }
    }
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
    #[cfg(windows)]
    fn process_exists_stoppable(
        &self,
        name: &str,
        treat_as_regex: bool,
        is_stopped: &dyn Fn() -> bool,
    ) -> bool {
        crate::backends::windows::process::process_exists_stoppable(
            name,
            treat_as_regex,
            is_stopped,
        )
    }
    #[cfg(windows)]
    fn process_exists_checked(&self, name: &str, treat_as_regex: bool) -> Option<bool> {
        crate::backends::windows::process::process_exists_checked(name, treat_as_regex, None)
    }
    // IF PROCESS EXISTS playback headless: the trait default would
    // delegate to the btnTest checked variant above, collapsing a
    // Toolhelp32 enumeration failure into the `None` the command
    // layer reports as an invalid regular expression. The headless
    // playback form panics naming the searched process instead,
    // keeping `None` for the pattern only.
    #[cfg(windows)]
    fn process_exists_checked_for_playback(
        &self,
        name: &str,
        treat_as_regex: bool,
    ) -> Option<bool> {
        crate::backends::windows::process::process_exists_checked_headless(name, treat_as_regex)
    }
    #[cfg(windows)]
    fn process_exists_checked_for_playback_stoppable(
        &self,
        name: &str,
        treat_as_regex: bool,
        is_stopped: &dyn Fn() -> bool,
    ) -> Option<bool> {
        crate::backends::windows::process::process_exists_checked_headless_stoppable(
            name,
            treat_as_regex,
            is_stopped,
        )
    }
    #[cfg(target_os = "macos")]
    fn process_exists(&self, name: &str, treat_as_regex: bool) -> bool {
        crate::backends::macos::process::process_exists(name, treat_as_regex)
    }
    #[cfg(target_os = "macos")]
    fn process_exists_stoppable(
        &self,
        name: &str,
        treat_as_regex: bool,
        is_stopped: &dyn Fn() -> bool,
    ) -> bool {
        crate::backends::macos::process::process_exists_stoppable(name, treat_as_regex, is_stopped)
    }
    #[cfg(target_os = "macos")]
    fn process_exists_checked(&self, name: &str, treat_as_regex: bool) -> Option<bool> {
        crate::backends::macos::process::process_exists_checked(name, treat_as_regex, None)
    }
    // IF PROCESS EXISTS playback headless: the trait default would
    // delegate to the btnTest checked variant above, collapsing a
    // sysctl enumeration failure into the `None` the command layer
    // reports as an invalid regular expression. The headless
    // playback form panics naming the searched process instead,
    // keeping `None` for the pattern only.
    #[cfg(target_os = "macos")]
    fn process_exists_checked_for_playback(
        &self,
        name: &str,
        treat_as_regex: bool,
    ) -> Option<bool> {
        crate::backends::macos::process::process_exists_checked_headless(name, treat_as_regex)
    }
    #[cfg(target_os = "macos")]
    fn process_exists_checked_for_playback_stoppable(
        &self,
        name: &str,
        treat_as_regex: bool,
        is_stopped: &dyn Fn() -> bool,
    ) -> Option<bool> {
        crate::backends::macos::process::process_exists_checked_headless_stoppable(
            name,
            treat_as_regex,
            is_stopped,
        )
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
        // Picker list: a failed or partial `/proc` scan degrades to
        // the names that could be read plus a warn-once warning,
        // never a silently empty/incomplete list that looks like
        // the whole machine. A clean scan re-arms the whole
        // process-enumeration family (pending/GUI gate and the
        // headless/Test stderr dedup), so a playback failure
        // after this clean picker scan warns again.
        let enumeration = linux_process_enumeration();
        match &enumeration.failure {
            None => super::windows_pure::rearm_partial_enumeration_warning(
                LINUX_PROCESS_PARTIAL_ENUMERATION_KEY,
                Some(&|_| {
                    for key in LINUX_PROCESS_ENUMERATION_WARNING_KEYS {
                        super::linux::forget_pending_warning_key(key);
                    }
                }),
            ),
            Some(detail) => {
                let (key, msg) = linux_process_list_enumeration_failure(detail);
                super::linux::warn_pending_once(key, &format!("openrecorder: warning: {msg}"));
            }
        }
        enumeration.names
    }
    #[cfg(target_os = "linux")]
    fn process_exists(&self, name: &str, treat_as_regex: bool) -> bool {
        self.process_exists_stoppable(name, treat_as_regex, &|| false)
    }
    #[cfg(target_os = "linux")]
    fn process_exists_stoppable(
        &self,
        name: &str,
        treat_as_regex: bool,
        is_stopped: &dyn Fn() -> bool,
    ) -> bool {
        if is_stopped() {
            return false;
        }
        // WAIT FOR PROCESS polls this: a stop landing during
        // the `/proc` scan or the candidate scan abandons the
        // poll (no verdict, no scan-failure panic).
        linux_process_exists_from_stoppable(
            linux_process_enumeration_stoppable(is_stopped),
            name,
            treat_as_regex,
            None,
            Some(&|_| {
                for key in LINUX_PROCESS_ENUMERATION_WARNING_KEYS {
                    super::linux::forget_pending_warning_key(key);
                }
            }),
            is_stopped,
        )
    }
    // Linux `OPEN WEBSITE`/`OPEN FILE`: the shell-launch semantics of
    // the other backends (Windows `ShellExecuteW`, macOS
    // `/usr/bin/open`) — launching returns as soon as the target is
    // started, documents/folders open in their associated app, and
    // the launched program is never waited on or killed by us.
    #[cfg(target_os = "linux")]
    fn open_url(&self, url: &str) {
        // Like `open_file` below: the unchecked form keeps the
        // failure in the log instead of dropping it entirely.
        if let Err(e) = self.open_url_checked(url) {
            crate::err_line!(
                "openrecorder: warning: {}",
                bounded_warning_line(&format!("could not open {url}: {e}"))
            );
        }
    }
    #[cfg(target_os = "linux")]
    fn open_url_checked(&self, url: &str) -> Result<(), String> {
        self.open_url_checked_stoppable(url, &|| false)
    }
    #[cfg(target_os = "linux")]
    fn open_url_checked_stoppable(
        &self,
        url: &str,
        is_stopped: &dyn Fn() -> bool,
    ) -> Result<(), String> {
        if is_stopped() {
            return Ok(());
        }
        // An empty target or a control character in a URL-shaped
        // one must not reach the launcher (see
        // `macro_path::open_url_launch_error`): report it like any
        // other launch failure, with the actual problem named.
        if let Some(e) = crate::macro_path::open_url_launch_error(url) {
            return Err(e.to_string());
        }
        // `xdg-open` parses every `-*` argument as an option (it
        // has no `--` support): a dash-leading target that is a
        // real file opens via its absolute path, one that is not
        // is rejected here instead of failing as a launcher syntax
        // error (see `launcher_url_target`). A schemeless local
        // target first gets its environment spellings expanded
        // (`~/page.html`, `%USERPROFILE%\page.html`), which
        // `xdg-open` would otherwise look up literally.
        let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        let expanded = crate::macro_path::expand_open_url(url);
        // A spelling expanding to nothing (`$EMPTY`) is the same
        // empty target refused above, one step later.
        if crate::macro_path::expanded_launch_target_is_empty(&expanded) {
            return Err("the address is empty".to_string());
        }
        let target = crate::backends::launcher_url_target(&expanded, &cwd)?;
        let mut cmd = std::process::Command::new("xdg-open");
        cmd.arg(&target);
        run_launcher_stoppable(cmd, std::time::Duration::from_secs(5), is_stopped)
    }
    #[cfg(target_os = "linux")]
    fn open_file(&self, path: &str, arguments: &str, run_as_admin: bool) {
        // Playback `OPEN FILE` swallows launch failure (specified
        // `try { } catch { }`); keep it in the log instead of
        // dropping it entirely. The UI paths use the checked form
        // and show an error box.
        if let Err(e) = self.open_file_checked(path, arguments, run_as_admin) {
            crate::err_line!(
                "openrecorder: warning: {}",
                bounded_warning_line(&format!("could not open {path}: {e}"))
            );
        }
    }
    #[cfg(target_os = "linux")]
    fn open_file_stoppable(
        &self,
        path: &str,
        arguments: &str,
        run_as_admin: bool,
        is_stopped: &dyn Fn() -> bool,
    ) {
        if let Err(e) = self.open_file_checked_stoppable(path, arguments, run_as_admin, is_stopped)
        {
            // Stop landing during the launcher wait, with the
            // launcher then exiting nonzero, stays silent.
            if !is_stopped() {
                crate::err_line!(
                    "openrecorder: warning: {}",
                    bounded_warning_line(&format!("could not open {path}: {e}"))
                );
            }
        }
    }
    #[cfg(target_os = "linux")]
    fn open_file_checked(
        &self,
        path: &str,
        arguments: &str,
        run_as_admin: bool,
    ) -> Result<(), String> {
        self.open_file_checked_stoppable(path, arguments, run_as_admin, &|| false)
    }
    #[cfg(target_os = "linux")]
    fn open_file_checked_stoppable(
        &self,
        path: &str,
        arguments: &str,
        run_as_admin: bool,
        is_stopped: &dyn Fn() -> bool,
    ) -> Result<(), String> {
        if is_stopped() {
            return Ok(());
        }
        // A NUL in the path or arguments can never launch as
        // written, and a control character in a URL-shaped path
        // would be stripped by the browser and open a different
        // address (see `macro_path::open_file_launch_error`):
        // report it like any other launch failure instead of
        // handing the spawn APIs a value they reject with a bare
        // OS error.
        if let Some(e) = crate::macro_path::open_file_launch_error(path, arguments) {
            return Err(e.to_string());
        }
        let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        let path_var = std::env::var_os("PATH");
        // Environment spellings (`~/tool.sh`, `$HOME/tool.sh`,
        // `%USERPROFILE%\notes.txt`) expand first: `ShellExecuteW`
        // expands `%VAR%` on Windows, but `exec`/`xdg-open` expand
        // nothing, so the literal spelling silently missed (see
        // `macro_path`). Arguments expand the same way, before the
        // quote-aware split downstream.
        let expanded_path = crate::macro_path::expand_open_file_path(path);
        let expanded_args = crate::macro_path::expand_open_file_arguments(arguments);
        let arguments: &str = &expanded_args;
        // Windows-authored `sub\prog` spelling: resolve to the real
        // file before planning, or the `\` reads as a bare name and
        // the launch misses (see `macro_path`).
        let resolved = crate::macro_path::resolve_existing(&expanded_path);
        // A spelling expanding to nothing (`$EMPTY`) is the same
        // empty target `open_file_launch_error` refuses above, one
        // step later: planning it launched `""` directly, and
        // elevated that spawned `pkexec` and reported success.
        if crate::macro_path::expanded_launch_target_is_empty(&resolved) {
            return Err("the path is empty".to_string());
        }
        let plan = open_file_plan(&resolved, &cwd, path_var.as_deref());
        // A document/folder/scheme target with extra arguments:
        // `xdg-open` cannot forward them (appending them is a
        // syntax error there), so resolve the associated
        // application up front — as this user, before any `pkexec`
        // elevation, so the user's own associations decide — and
        // launch it directly with the arguments intact. Only when
        // no associated app can be resolved does the launch fall
        // back to `xdg-open` and drop them — and then the drop is
        // warned about through the pending-warning queue (stderr
        // plus the GUI dialog queue), not stderr alone, which the
        // GUI app never shows. The warning is raised only once
        // the fallback launch has actually succeeded, below: a
        // failed or stopped launch must not also claim the
        // target opened without its arguments.
        let mut dropped_arguments_warning: Option<String> = None;
        let associated = match &plan {
            OpenFilePlan::XdgOpen(target)
                if !crate::backends::split_arguments(arguments).is_empty() =>
            {
                let resolved = associated_document_argv_stoppable(
                    target,
                    arguments,
                    &cwd,
                    path_var.as_deref(),
                    is_stopped,
                );
                if resolved.is_none() {
                    dropped_arguments_warning = Some(format!(
                        "openrecorder: warning: could not resolve an associated \
                         application for {}; opening it without the macro's arguments",
                        target.display()
                    ));
                }
                resolved
            }
            _ => None,
        };
        // A stop landing during association resolution (the
        // `xdg-mime` queries can block for seconds) must not fall
        // through to launching the target after the abort.
        if is_stopped() {
            return Ok(());
        }
        let result = match open_file_launch(&plan, arguments, run_as_admin, associated) {
            OpenFileLaunch::Direct(argv) => spawn_open_file_direct(&argv, None, true, is_stopped),
            OpenFileLaunch::Associated(launch) => spawn_open_file_direct(
                &launch.argv,
                launch.working_dir.as_deref(),
                false,
                is_stopped,
            ),
            OpenFileLaunch::Elevated { argv, working_dir } => {
                // `run_as_admin` must never silently degrade to an
                // unprivileged launch: if `pkexec` is missing or the
                // user declines the auth prompt, the target does not
                // run at all and the failure is reported.
                // Only a spawn failure is knowable here: `pkexec`
                // stays alive for the program's lifetime, so a
                // declined auth prompt cannot be this `Err` — the
                // reaper thread reports it instead (stderr plus
                // the GUI warning queue, naming the target), like
                // the dropped-arguments warning below. Returning
                // `Ok` here used to leave a declined prompt
                // GUI-silent while playback carried on.
                spawn_detached_elevated(&argv, working_dir.as_deref(), path)
                    .map_err(|e| format!("elevated launch failed: {e}"))
            }
            OpenFileLaunch::XdgOpen(argv) => {
                // Plain document open, or the fallback when no
                // associated app could be resolved for the extra
                // arguments (warned about below): opening the
                // document/folder at all beats failing the launch.
                let mut cmd = std::process::Command::new(&argv[0]);
                cmd.args(&argv[1..]);
                run_launcher_stoppable(cmd, std::time::Duration::from_secs(5), is_stopped)
            }
        };
        if result.is_ok() {
            if let Some(warning) = dropped_arguments_warning {
                super::linux::warn_pending_once("open-file-arguments-dropped", &warning);
            } else if !crate::backends::split_arguments(arguments).is_empty() {
                // Arguments reached the target this time: a later
                // drop warns again instead of staying latched.
                super::linux::forget_pending_warning_key("open-file-arguments-dropped");
            }
        }
        result
    }
    #[cfg(target_os = "linux")]
    fn process_exists_checked(&self, name: &str, treat_as_regex: bool) -> Option<bool> {
        // Test-button variant: a failed/partial `/proc` scan with
        // no match is could-not-determine (`None`), distinct from
        // a clean not-found (`Some(false)`).
        linux_process_exists_checked_from(
            linux_process_enumeration(),
            name,
            treat_as_regex,
            None,
            Some(&|_| {
                for key in LINUX_PROCESS_ENUMERATION_WARNING_KEYS {
                    super::linux::forget_pending_warning_key(key);
                }
            }),
        )
    }
    // IF PROCESS EXISTS playback headless: the trait default would
    // delegate to the Test-button checked variant above, collapsing
    // a `/proc` scan failure into the `None` the command layer
    // reports as an invalid regular expression. The playback form
    // panics naming the searched process instead, keeping `None`
    // for the pattern only.
    #[cfg(target_os = "linux")]
    fn process_exists_checked_for_playback(
        &self,
        name: &str,
        treat_as_regex: bool,
    ) -> Option<bool> {
        self.process_exists_checked_for_playback_stoppable(name, treat_as_regex, &|| false)
    }
    #[cfg(target_os = "linux")]
    fn process_exists_checked_for_playback_stoppable(
        &self,
        name: &str,
        treat_as_regex: bool,
        is_stopped: &dyn Fn() -> bool,
    ) -> Option<bool> {
        if is_stopped() {
            return Some(false);
        }
        // A stop landing during the `/proc` scan or the
        // candidate scan abandons the check (no verdict, no
        // scan-failure panic).
        linux_process_exists_checked_playback_from_stoppable(
            linux_process_enumeration_stoppable(is_stopped),
            name,
            treat_as_regex,
            None,
            Some(&|_| {
                for key in LINUX_PROCESS_ENUMERATION_WARNING_KEYS {
                    super::linux::forget_pending_warning_key(key);
                }
            }),
            is_stopped,
        )
    }
}

/// How a Linux `OPEN FILE` target is launched.
#[cfg(target_os = "linux")]
#[derive(Debug, PartialEq, Eq)]
enum OpenFilePlan {
    /// An executable program: spawn it directly (with the macro's
    /// arguments) and let it run independently of playback.
    Direct(std::path::PathBuf),
    /// A document, folder, `.desktop` entry or missing target: hand
    /// it to `xdg-open` for the associated application.
    XdgOpen(std::path::PathBuf),
}

/// Upper bound on unique `PATH` directories probed by one
/// program search. Real values hold a handful of entries (a few
/// dozen with every toolchain manager installed); 256 is
/// generous headroom, matching the zenity probe budget in the
/// UI crate.
#[cfg(target_os = "linux")]
const PATH_SEARCH_MAX_DIRS: usize = 256;

/// Upper bound on total `PATH` entries scanned (duplicates
/// included) while collecting the probed directories, so a
/// duplicate flood cannot stall the scan itself.
#[cfg(target_os = "linux")]
const PATH_SEARCH_MAX_ENTRIES: usize = 4096;

/// The `PATH` directories one program search probes, in `PATH`
/// order. Every directory returned is stat'ed synchronously
/// during OPEN FILE playback — once for a bare program name,
/// again for the associated `Exec=` program (and the program
/// behind an `env` prefix), and again for the `TryExec=` guard
/// — so the probed dirs are bounded
/// ([`PATH_SEARCH_MAX_DIRS`] unique, [`PATH_SEARCH_MAX_ENTRIES`]
/// scanned), like the XDG association dirs: a huge `PATH` must
/// not stall playback probing dir after dir. Entries past the
/// caps are dropped (the program simply is not found there,
/// the same verdict as it being absent — never a different
/// program); duplicate entries — real `PATH` values repeat
/// dirs — never change a first-match verdict, so they are
/// dropped without consuming the unique budget. Relative and
/// empty entries keep their `PATH` meaning (relative to / the
/// current directory), exactly as the shell resolves them;
/// callers absolutise a relative match against the cwd.
#[cfg(target_os = "linux")]
fn bounded_path_dirs(path_var: &std::ffi::OsStr) -> Vec<std::path::PathBuf> {
    let mut dirs: Vec<std::path::PathBuf> = Vec::new();
    for dir in std::env::split_paths(path_var).take(PATH_SEARCH_MAX_ENTRIES) {
        if dirs.len() >= PATH_SEARCH_MAX_DIRS {
            break;
        }
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs
}

/// Decide the launch for `path` the way a shell would resolve it:
/// a bare name first matches a file in the working directory (a
/// document sitting next to the macro must not be looked up only in
/// `PATH`), then an executable in `PATH`; anything with a separator
/// is taken relative to the working directory. Only a regular file
/// with an execute bit is run directly — everything else goes to
/// `xdg-open`, so `OPEN FILE notes.txt` / `OPEN FILE /home/u/docs`
/// open instead of failing exec silently. Every relative file
/// target is absolutised against `cwd`, so a dash-leading name
/// (`-notes.txt`) never reaches `xdg-open`/`pkexec` as an option;
/// a bare scheme target (`mailto:…`) passes through verbatim.
#[cfg(target_os = "linux")]
fn open_file_plan(
    path: &str,
    cwd: &std::path::Path,
    path_var: Option<&std::ffi::OsStr>,
) -> OpenFilePlan {
    use std::os::unix::fs::PermissionsExt;
    let is_executable_file = |p: &std::path::Path| {
        std::fs::metadata(p)
            .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    };
    if path.is_empty() {
        return OpenFilePlan::Direct(std::path::PathBuf::from(path));
    }
    // A URL target (`https://…`, `file:///…`, `mailto:…`) goes to
    // the scheme handler verbatim, like `ShellExecuteW` / `open`
    // dispatch it. The separator branch below used to absolutise
    // every `://` target against the cwd (`$cwd/https:/…`), so
    // `OPEN FILE https://example.com` reported a missing local
    // file and never opened — only the slash-free `mailto:` form
    // survived. A literal relative file of that spelling sitting
    // in the cwd still wins, like the other spelling translations.
    if crate::macro_path::url_scheme(path).is_some() && !cwd.join(path).exists() {
        return OpenFilePlan::XdgOpen(std::path::PathBuf::from(path));
    }
    let p = std::path::Path::new(path);
    let candidate = if path.contains('/') {
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            cwd.join(p)
        }
    } else if cwd.join(p).exists() {
        cwd.join(p)
    } else if let Some(found) = path_var.and_then(|v| {
        bounded_path_dirs(v)
            .into_iter()
            .map(|dir| dir.join(p))
            .find(|candidate| is_executable_file(candidate))
    }) {
        // Resolve to the full path: `pkexec` (the admin launch) only
        // accepts an absolute program, and spawning the resolved path
        // cannot be redirected by a later `PATH` change. A relative
        // `PATH` entry (`-bin`, or the empty entry meaning the cwd)
        // would otherwise hand `pkexec` a dash-leading or bare
        // program name it parses as an option / cannot resolve.
        return OpenFilePlan::Direct(if found.is_absolute() {
            found
        } else {
            cwd.join(found)
        });
    } else {
        // Bare name found nowhere: absolutise against the cwd
        // instead of handing it to `xdg-open` verbatim — `xdg-open`
        // parses a dash-leading name (`-missing.txt`) as an option
        // and fails with a syntax error rather than reporting the
        // missing file (it has no `--` support), and the elevated
        // `pkexec xdg-open <target>` argv needs the same guard.
        // A scheme target stays verbatim (handled above, before
        // the separator branch): `xdg-open` dispatches it to the
        // scheme handler, while the absolutised spelling is just
        // a missing file.
        return OpenFilePlan::XdgOpen(cwd.join(p));
    };
    let is_desktop_entry = candidate
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("desktop"));
    if !is_desktop_entry && is_executable_file(&candidate) {
        OpenFilePlan::Direct(candidate)
    } else {
        OpenFilePlan::XdgOpen(candidate)
    }
}

/// Spawn an `OPEN FILE` program/associated-app argv detached. A
/// shebang-less text script retries through `/bin/sh` with its
/// arguments intact (the `execvp` ENOEXEC fallback); handing it
/// to `xdg-open` instead opened it in an editor / associated app
/// and silently dropped the macro's arguments. A binary the
/// kernel rejects with the same ENOEXEC (wrong architecture,
/// foreign format, corrupted) must not take that retry: the
/// shell would parse it as script text, spawn successfully, and
/// report a launch that never happened, so it falls through to
/// the spawn-failure handling below like the elevated arm's
/// `needs_shell_interpreter` gate. Only the direct
/// program arm falls back to `xdg-open` on other spawn failures
/// (interpreter missing etc. — the shell would still hand the
/// file to an associated app), and only when the macro passed
/// no arguments: `xdg-open` cannot forward them, so with
/// arguments the spawn failure is reported instead of opening
/// the program in an editor without them and calling it
/// success. The no-arguments fallback warns through the
/// pending-warning queue (stderr plus the GUI dialog queue) so
/// it does not pass silently either. An associated-app argv
/// already names the app, so its spawn failure is reported
/// as-is. An associated entry's `Path=` working directory
/// applies to both the direct spawn and the `/bin/sh` retry.
#[cfg(target_os = "linux")]
fn spawn_open_file_direct(
    argv: &[std::ffi::OsString],
    working_dir: Option<&std::path::Path>,
    xdg_open_fallback: bool,
    is_stopped: &dyn Fn() -> bool,
) -> Result<(), String> {
    match spawn_detached_reaped(argv, working_dir) {
        Ok(()) => {
            // Direct spawn works: a later xdg-open fallback
            // warns again instead of staying latched.
            super::linux::forget_pending_warning_key("open-file-xdg-open-fallback");
            Ok(())
        }
        Err(e)
            if e.raw_os_error() == Some(libc::ENOEXEC)
                && needs_shell_interpreter(std::path::Path::new(&argv[0])) =>
        {
            let shell_argv = enoexec_shell_argv(argv);
            spawn_detached_reaped(&shell_argv, working_dir).map_err(|e| {
                format!(
                    "could not run {} via /bin/sh: {e}",
                    argv[0].to_string_lossy()
                )
            })
        }
        Err(e) if xdg_open_fallback && !is_stopped() => {
            if argv.len() > 1 {
                return Err(format!(
                    "could not run {}: {e}; not opening it through xdg-open \
                     because that would drop its arguments",
                    argv[0].to_string_lossy()
                ));
            }
            let mut cmd = std::process::Command::new("xdg-open");
            cmd.arg(&argv[0]);
            let result = run_launcher_stoppable(cmd, std::time::Duration::from_secs(5), is_stopped);
            if result.is_ok() {
                super::linux::warn_pending_once(
                    "open-file-xdg-open-fallback",
                    &format!(
                        "openrecorder: warning: could not run {}: {e}; \
                         opened it through xdg-open instead",
                        argv[0].to_string_lossy()
                    ),
                );
            }
            result
        }
        // Stopped while the direct spawn failed: do not fall back
        // to launching through `xdg-open` after the abort.
        Err(_) if xdg_open_fallback => Ok(()),
        Err(e) => Err(format!("could not run {}: {e}", argv[0].to_string_lossy())),
    }
}

/// The concrete argv for a Linux `OPEN FILE` launch. Pure so the
/// admin mapping is unit-testable without spawning anything;
/// `associated` is the pre-resolved associated-application argv
/// for a document target carrying extra arguments (see
/// [`associated_document_argv`]).
#[cfg(target_os = "linux")]
#[derive(Debug, PartialEq, Eq)]
enum OpenFileLaunch {
    /// Spawn the program directly (macro arguments forwarded,
    /// split with the Windows command-line quoting rules).
    Direct(Vec<std::ffi::OsString>),
    /// Spawn the document's associated application directly, extra
    /// arguments forwarded — `xdg-open` has no way to pass them on.
    Associated(AssociatedLaunch),
    /// `run_as_admin`: launch through `pkexec` (the polkit elevation
    /// prompt, the Linux analogue of the Windows `runas` verb). A
    /// document with extra arguments elevates its associated app
    /// (arguments intact); without them it elevates `xdg-open`
    /// itself so the associated app still runs elevated, matching
    /// `runas` on a document. Every elevated argv carries
    /// `--keep-cwd`: `pkexec` otherwise runs the program in the
    /// target user's home directory, so relative argument paths
    /// (and an associated entry's `Path=`, carried in
    /// `working_dir` and set on the `pkexec` process) silently
    /// resolved against `/root` instead of the working directory
    /// the unprivileged launch — and the Windows `runas` arm,
    /// whose working directory is the caller's — would use.
    /// `working_dir` is `None` unless an associated entry
    /// supplied a `Path=`.
    Elevated {
        argv: Vec<std::ffi::OsString>,
        working_dir: Option<std::path::PathBuf>,
    },
    /// Hand a document/folder to `xdg-open`. Reached with extra
    /// arguments only when no associated application could be
    /// resolved; they cannot be forwarded through `xdg-open` and
    /// are dropped (the caller warns about that).
    XdgOpen(Vec<std::ffi::OsString>),
}

#[cfg(target_os = "linux")]
fn open_file_launch(
    plan: &OpenFilePlan,
    arguments: &str,
    run_as_admin: bool,
    associated: Option<AssociatedLaunch>,
) -> OpenFileLaunch {
    use std::ffi::OsString;
    match plan {
        OpenFilePlan::Direct(program) => {
            let mut argv: Vec<OsString> = Vec::new();
            if run_as_admin {
                argv.push(OsString::from("pkexec"));
                argv.push(OsString::from("--keep-cwd"));
                // `pkexec` execs the program itself, so the
                // unprivileged arm's ENOEXEC -> `/bin/sh` retry can
                // never happen inside it: a shebang-less script
                // died there with only the reaper's log line. Route
                // it through `/bin/sh` up front, arguments intact
                // (the auth dialog then names `/bin/sh`, with the
                // script in the command line it displays).
                if needs_shell_interpreter(program) {
                    argv.push(OsString::from("/bin/sh"));
                }
            }
            argv.push(program.clone().into_os_string());
            argv.extend(
                crate::backends::split_arguments(arguments)
                    .into_iter()
                    .map(OsString::from),
            );
            if run_as_admin {
                OpenFileLaunch::Elevated {
                    argv,
                    working_dir: None,
                }
            } else {
                OpenFileLaunch::Direct(argv)
            }
        }
        OpenFilePlan::XdgOpen(target) => match associated {
            // Extra arguments present and the associated app
            // resolved: launch it (elevated if asked) with the
            // arguments already appended by the resolver. Every
            // token stays a separate argv entry — no shell ever
            // re-parses the target or the arguments, dash-leading
            // or not.
            Some(launch) if run_as_admin => {
                let AssociatedLaunch { argv, working_dir } = launch;
                let mut elevated = vec![OsString::from("pkexec"), OsString::from("--keep-cwd")];
                // Same ENOEXEC guard as the direct program arm: a
                // shebang-less associated script cannot retry
                // inside `pkexec`, so route it through `/bin/sh`.
                if argv
                    .first()
                    .is_some_and(|program| needs_shell_interpreter(std::path::Path::new(program)))
                {
                    elevated.push(OsString::from("/bin/sh"));
                }
                elevated.extend(argv);
                OpenFileLaunch::Elevated {
                    argv: elevated,
                    working_dir,
                }
            }
            Some(launch) => OpenFileLaunch::Associated(launch),
            None if run_as_admin => OpenFileLaunch::Elevated {
                argv: vec![
                    OsString::from("pkexec"),
                    OsString::from("--keep-cwd"),
                    OsString::from("xdg-open"),
                    target.clone().into_os_string(),
                ],
                working_dir: None,
            },
            None => OpenFileLaunch::XdgOpen(vec![
                OsString::from("xdg-open"),
                target.clone().into_os_string(),
            ]),
        },
    }
}

/// A resolved associated-application launch: the argv built from
/// the entry's `Exec=`, plus its `Path=` working directory when
/// the entry carries a usable one.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, PartialEq, Eq)]
struct AssociatedLaunch {
    argv: Vec<std::ffi::OsString>,
    working_dir: Option<std::path::PathBuf>,
}

/// The target forms a desktop entry's field codes expand to:
/// `%f`/`%F` take the local path, `%u`/`%U` the URI.
#[cfg(target_os = "linux")]
struct AssociatedTarget {
    file: std::ffi::OsString,
    uri: String,
}

/// Resolve the argv that opens document/folder/scheme `target`
/// in its associated application with the macro's extra
/// `arguments` appended, or `None` when that cannot be done
/// faithfully (missing target, no default association, no usable
/// `Exec=`, a `Terminal=true` entry whose terminal only
/// `xdg-open` knows how to pick, …) and the caller must fall
/// back to `xdg-open`, dropping the arguments. The association
/// is the invoking user's (`xdg-mime query default`, the same
/// lookup `xdg-open` performs), resolved before elevation so an
/// elevated open does not silently switch to root's associations
/// the way `pkexec xdg-open …` did. That lookup already covers
/// `[Default Applications]`, `defaults.list`/`mimeinfo.cache`
/// and a `MimeType=` scan, but it never consults
/// `[Added Associations]`: an application associated only there
/// (its entry need not declare the type) is the default the
/// desktop itself opens, yet the query comes back empty and the
/// arguments were dropped. Only when the query finds no
/// association at all are the added associations tried, in
/// `mimeapps.list` precedence order; a resolved-but-stale
/// default still declines to `xdg-open` exactly as before, it
/// is never silently replaced by another application. The
/// program is absolutised: `pkexec` only accepts an absolute
/// program, and a bare name must not be re-resolved against a
/// later `PATH`.
#[cfg(target_os = "linux")]
fn associated_document_argv(
    target: &std::path::Path,
    arguments: &str,
    cwd: &std::path::Path,
    path_var: Option<&std::ffi::OsStr>,
) -> Option<AssociatedLaunch> {
    associated_document_argv_stoppable(target, arguments, cwd, path_var, &|| false)
}

#[cfg(target_os = "linux")]
fn associated_document_argv_stoppable(
    target: &std::path::Path,
    arguments: &str,
    cwd: &std::path::Path,
    path_var: Option<&std::ffi::OsStr>,
    is_stopped: &dyn Fn() -> bool,
) -> Option<AssociatedLaunch> {
    use std::ffi::OsString;
    let extra = crate::backends::split_arguments(arguments);
    if extra.is_empty() {
        return None;
    }
    let is_desktop_entry = target
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("desktop"));
    // One total read budget for the whole resolution: the
    // `mimeapps.list` probes (when the added-associations
    // fallback runs) and the candidate `.desktop` entry reads
    // charge against the same remainder, in that order, so
    // the aggregate stays bounded instead of each phase
    // spending a fresh budget. Opening a `.desktop` entry
    // directly and the `xdg-mime` default path probe no
    // lists, so their entry reads see the full budget exactly
    // as before.
    let mut read_budget = DESKTOP_ASSOCIATION_MAX_TOTAL_BYTES;
    let (desktop_paths, associated_target) = if is_desktop_entry && target.is_file() {
        // Opening a `.desktop` entry itself: its own `Exec=` is
        // the program, and there is no document to substitute.
        (vec![target.to_path_buf()], None)
    } else if let Some(scheme) = scheme_target(target) {
        let mime = format!("x-scheme-handler/{scheme}");
        let uri = target.to_string_lossy().into_owned();
        (
            associated_candidate_paths(&mime, is_stopped, &mut read_budget),
            Some(AssociatedTarget {
                file: OsString::from(uri.as_str()),
                uri,
            }),
        )
    } else if target.exists() {
        let mime = xdg_mime_query(&["filetype", &target.to_string_lossy()], is_stopped)?;
        (
            associated_candidate_paths(&mime, is_stopped, &mut read_budget),
            Some(AssociatedTarget {
                file: target.as_os_str().to_os_string(),
                uri: file_uri(target),
            }),
        )
    } else {
        // Missing target: `xdg-open` reports it; there is no
        // association to resolve from a file that is not there.
        return None;
    };
    // A stop landing during association resolution must not
    // fall through to building (and then launching) an argv.
    if is_stopped() {
        return None;
    }
    first_usable_associated_launch_with_budget(
        &desktop_paths,
        associated_target.as_ref(),
        &extra,
        cwd,
        path_var,
        &mut read_budget,
    )
}

/// Candidate desktop-entry paths for `mime`, in launch order.
/// The `xdg-mime` default is the only candidate when it
/// resolves one: if that entry then proves stale or unusable
/// the caller declines to `xdg-open`, whose own handling of a
/// stale default is the desktop's business, not a silent swap
/// to a different application. Only a query that finds no
/// association at all falls through to `[Added Associations]`
/// (see [`associated_document_argv`]), whose entries are tried
/// in order until one launches faithfully.
#[cfg(target_os = "linux")]
fn associated_candidate_paths(
    mime: &str,
    is_stopped: &dyn Fn() -> bool,
    read_budget: &mut usize,
) -> Vec<std::path::PathBuf> {
    let data_dirs = xdg_data_dirs();
    if let Some(id) = xdg_mime_query(&["default", mime], is_stopped) {
        return find_desktop_file(&id, &data_dirs).into_iter().collect();
    }
    if is_stopped() {
        return Vec::new();
    }
    let files = mimeapps_list_files(&xdg_config_dirs(), &data_dirs, &current_desktop_prefixes());
    desktop_candidate_paths(
        &added_association_ids_with_budget(mime, &files, read_budget),
        &data_dirs,
        DESKTOP_FILE_SCAN_MAX_ENTRIES,
    )
}

/// Resolve candidate desktop-file `ids` to entry paths, in
/// listed order, under one shared scan budget: the budget is
/// for the whole OPEN FILE resolution, not per candidate, so
/// a list of stale IDs cannot multiply it by re-scanning the
/// same applications directories once per ID (up to the
/// `[Added Associations]` candidate cap). Candidates are
/// still tried in order and a direct-ID entry still resolves
/// after the budget is spent (see [`find_desktop_file`]), so
/// only a scan-only entry behind enough stale scans to spend
/// the budget drops out, to the `xdg-open` fallback.
#[cfg(target_os = "linux")]
fn desktop_candidate_paths(
    ids: &[String],
    data_dirs: &[std::path::PathBuf],
    scan_budget: usize,
) -> Vec<std::path::PathBuf> {
    let mut budget = scan_budget;
    ids.iter()
        .filter_map(|id| find_desktop_file_with_budget(id, data_dirs, &mut budget))
        .collect()
}

/// The first candidate entry that launches faithfully, with
/// its program absolutised and confirmed executable; `None`
/// when every candidate declines (stale program, `TryExec=`
/// guard, `Terminal=true`, …). The candidate entry reads
/// charge against the resolution's one total byte budget
/// ([`DESKTOP_ASSOCIATION_MAX_TOTAL_BYTES`], already partly
/// spent by any `mimeapps.list` probes) in candidate order:
/// an entry that no longer
/// fits the remaining budget is skipped whole — never parsed
/// as a truncated prefix — and a later entry that does fit
/// still launches. The same entry reached via two IDs (the
/// exact derived ID and the basename fallback can name one
/// entry), or through symlink/hardlink aliases of one file,
/// is read once, in first-match order; a repeat could only
/// decline again, or it would already have launched.
#[cfg(target_os = "linux")]
fn first_usable_associated_launch(
    desktop_paths: &[std::path::PathBuf],
    associated_target: Option<&AssociatedTarget>,
    extra: &[String],
    cwd: &std::path::Path,
    path_var: Option<&std::ffi::OsStr>,
) -> Option<AssociatedLaunch> {
    let mut remaining = DESKTOP_ASSOCIATION_MAX_TOTAL_BYTES;
    first_usable_associated_launch_with_budget(
        desktop_paths,
        associated_target,
        extra,
        cwd,
        path_var,
        &mut remaining,
    )
}

/// [`first_usable_associated_launch`] against a caller-owned
/// remaining byte budget, so a resolution whose
/// `mimeapps.list` probes already spent part of the total
/// charges its candidate entry reads against what is left.
#[cfg(target_os = "linux")]
fn first_usable_associated_launch_with_budget(
    desktop_paths: &[std::path::PathBuf],
    associated_target: Option<&AssociatedTarget>,
    extra: &[String],
    cwd: &std::path::Path,
    path_var: Option<&std::ffi::OsStr>,
    remaining: &mut usize,
) -> Option<AssociatedLaunch> {
    let mut seen: std::collections::HashSet<&std::path::Path> = std::collections::HashSet::new();
    let mut seen_identities: std::collections::HashSet<(u64, u64)> =
        std::collections::HashSet::new();
    desktop_paths.iter().find_map(|desktop_path| {
        if !seen.insert(desktop_path.as_path()) {
            return None;
        }
        associated_launch_from_entry(
            desktop_path,
            associated_target,
            extra,
            cwd,
            path_var,
            remaining,
            &mut seen_identities,
        )
    })
}

#[cfg(target_os = "linux")]
fn associated_launch_from_entry(
    desktop_path: &std::path::Path,
    associated_target: Option<&AssociatedTarget>,
    extra: &[String],
    cwd: &std::path::Path,
    path_var: Option<&std::ffi::OsStr>,
    entry_budget: &mut usize,
    seen_identities: &mut std::collections::HashSet<(u64, u64)>,
) -> Option<AssociatedLaunch> {
    let AssociatedLaunch {
        mut argv,
        working_dir,
    } = desktop_entry_launch_with_budget(
        desktop_path,
        associated_target,
        extra,
        cwd,
        path_var,
        entry_budget,
        seen_identities,
    )?;
    argv[0] = resolve_associated_program(std::path::Path::new(&argv[0]), cwd, path_var)?;
    // `Exec=env VAR=… app %f`: the real program sits behind the
    // assignments. Absolutise it too — left bare, `env` resolves
    // it against whatever `PATH` survives elevation (`pkexec`
    // sanitises it), so a user-local app that opens fine
    // unprivileged died elevated, extra arguments and all. An
    // `env` option (`-i`, `-u NAME`, `--`) is left untouched:
    // parsing past it faithfully is `env`'s job, and the plain
    // resolution above already covers the common shape.
    if std::path::Path::new(&argv[0])
        .file_name()
        .is_some_and(|name| name == "env")
    {
        let inner = argv[1..].iter().position(|token| {
            let token = token.to_string_lossy();
            !token.split_once('=').is_some_and(|(name, _)| {
                !name.is_empty()
                    && name
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                    && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            })
        });
        if let Some(offset) = inner {
            let index = offset + 1;
            if !argv[index].to_string_lossy().starts_with('-') {
                argv[index] =
                    resolve_associated_program(std::path::Path::new(&argv[index]), cwd, path_var)?;
            }
        }
    }
    Some(AssociatedLaunch { argv, working_dir })
}

/// Absolutise an associated application's program token and
/// confirm it is an executable regular file. A bare name (the
/// common `Exec=code %F` shape) resolves through `PATH` the way
/// the shell/`xdg-open` would; a relative `PATH` entry is then
/// absolutised against the cwd so neither `pkexec` nor a later
/// `PATH` change can redirect it. `None` — the caller falls
/// back to `xdg-open`, dropping the extra arguments with a
/// warning — when the association is stale: a missing or
/// non-executable absolute program used to be handed to the
/// spawn (or `pkexec`) verbatim and fail the whole open, where
/// the fallback at least opens the document.
#[cfg(target_os = "linux")]
fn resolve_associated_program(
    program: &std::path::Path,
    cwd: &std::path::Path,
    path_var: Option<&std::ffi::OsStr>,
) -> Option<std::ffi::OsString> {
    use std::os::unix::fs::PermissionsExt;
    let is_executable_file = |p: &std::path::Path| {
        std::fs::metadata(p)
            .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    };
    let resolved = if program.is_absolute() {
        program.to_path_buf()
    } else if program.components().count() > 1 {
        cwd.join(program)
    } else {
        path_var.and_then(|v| {
            bounded_path_dirs(v)
                .into_iter()
                .map(|dir| dir.join(program))
                .find(|candidate| is_executable_file(candidate))
        })?
    };
    let resolved = if resolved.is_absolute() {
        resolved
    } else {
        cwd.join(resolved)
    };
    is_executable_file(&resolved).then(|| resolved.into_os_string())
}

/// The scheme of a URL target (`https://…`, `mailto:…`) the plan
/// kept verbatim, mirroring `open_file_plan`'s scheme test; `None`
/// for anything path-shaped. The `://` form must count too, or a
/// URL carrying extra arguments never resolves its scheme handler
/// and the arguments are dropped with the `xdg-open` fallback.
#[cfg(target_os = "linux")]
fn scheme_target(target: &std::path::Path) -> Option<String> {
    if target.is_absolute() {
        return None;
    }
    let text = target.to_str()?;
    crate::macro_path::url_scheme(text).map(|scheme| scheme.to_ascii_lowercase())
}

/// `file://` URI for an absolute path, percent-encoding every
/// byte outside the URI path-safe set so a `#`, `?`, space or
/// non-UTF-8 byte in the name cannot truncate or split it.
#[cfg(target_os = "linux")]
fn file_uri(path: &std::path::Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let mut uri = String::from("file://");
    for &byte in path.as_os_str().as_bytes() {
        if byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'-' | b'.'
                    | b'_'
                    | b'~'
                    | b'/'
                    | b':'
                    | b'@'
                    | b'!'
                    | b'$'
                    | b'&'
                    | b'\''
                    | b'('
                    | b')'
                    | b'*'
                    | b'+'
                    | b','
                    | b';'
                    | b'='
            )
        {
            uri.push(byte as char);
        } else {
            uri.push_str(&format!("%{byte:02X}"));
        }
    }
    uri
}

/// Run `xdg-mime query …` and return its first output line.
/// Bounded: a wedged query must not hang playback, so it is
/// killed after a few seconds and treated as no association.
/// Stdout is drained on a thread from spawn and collected
/// incrementally: reading it only after exit deadlocked a
/// chatty helper on a full pipe until the deadline, and a
/// grandchild inheriting stdout (a backgrounded sleeper in a
/// wrapper script) held the post-exit read to EOF open long
/// past the deadline, unresponsive to stop. Only the first
/// line is ever used, so retention is capped and the rest is
/// drained and discarded; collecting after exit is bounded by
/// a short grace, after which the line already received (if
/// any) stands.
#[cfg(target_os = "linux")]
fn xdg_mime_query(args: &[&str], is_stopped: &dyn Fn() -> bool) -> Option<String> {
    xdg_mime_query_with("xdg-mime", args, is_stopped)
}

#[cfg(target_os = "linux")]
fn xdg_mime_query_with(
    program: &str,
    args: &[&str],
    is_stopped: &dyn Fn() -> bool,
) -> Option<String> {
    let mut child = std::process::Command::new(program)
        .arg("query")
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    // Drain stdout from spawn, forwarding only the first
    // `RETAIN` bytes (the answer is one short line) and
    // discarding the rest so a chatty helper cannot block on
    // a full pipe or make us retain its whole output.
    const RETAIN: usize = 8192;
    let stdout_rx = child.stdout.take().map(|mut stdout| {
        let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
        std::thread::spawn(move || {
            use std::io::Read as _;
            let mut retained = 0usize;
            let mut buf = [0u8; 4096];
            loop {
                match stdout.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if retained < RETAIN {
                            let keep = n.min(RETAIN - retained);
                            retained += keep;
                            if tx.send(buf[..keep].to_vec()).is_err() {
                                // Receiver gone (query abandoned):
                                // keep draining silently so the
                                // helper never blocks on us.
                                retained = RETAIN;
                            }
                        }
                    }
                }
            }
        });
        rx
    });
    let mut out: Vec<u8> = Vec::new();
    let mut collect = |out: &mut Vec<u8>| {
        if let Some(rx) = &stdout_rx {
            while let Ok(chunk) = rx.try_recv() {
                out.extend_from_slice(&chunk);
            }
        }
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        collect(&mut out);
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return None;
                }
                // Bounded grace for output still in flight: a
                // complete first line needs no wait, EOF ends
                // it at once, and a grandchild holding the pipe
                // open cannot stretch it past the grace (or a
                // stop). Whatever arrived by then is the answer.
                let grace_deadline =
                    std::time::Instant::now() + std::time::Duration::from_millis(500);
                loop {
                    collect(&mut out);
                    if out.contains(&b'\n') {
                        break;
                    }
                    let Some(rx) = &stdout_rx else { break };
                    match rx.recv_timeout(std::time::Duration::from_millis(10)) {
                        Ok(chunk) => out.extend_from_slice(&chunk),
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                            if is_stopped() {
                                return None;
                            }
                            if std::time::Instant::now() >= grace_deadline {
                                break;
                            }
                        }
                    }
                }
                let text = String::from_utf8_lossy(&out);
                let line = text.lines().next()?.trim();
                return (!line.is_empty()).then(|| line.to_string());
            }
            Ok(None) => {
                // A wedged query is ours to kill (it launches
                // nothing), so stop abandons it at once instead
                // of holding playback for the full bound.
                if is_stopped() || std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(_) => return None,
        }
    }
}

/// Upper bound on unique `$XDG_DATA_DIRS`/`$XDG_CONFIG_DIRS`
/// directories honoured by one association lookup. Real values
/// hold a handful of entries (system, Flatpak, Snap, a Nix/Guix
/// profile); 64 is generous headroom, matching the portal probe
/// budget in the UI crate.
#[cfg(target_os = "linux")]
const XDG_DIRS_MAX_DIRS: usize = 64;

/// Upper bound on total list entries scanned (duplicates and
/// relative entries included) while collecting the honoured
/// directories, so a duplicate flood cannot stall the scan
/// itself.
#[cfg(target_os = "linux")]
const XDG_DIRS_MAX_ENTRIES: usize = 4096;

/// Identity (`st_dev`, `st_ino`) of the directory or file
/// `path` resolves to, following symlinks; `None` when it
/// cannot be stat'ed (missing, dangling link, inaccessible
/// parent). Two paths with one identity are aliases of the
/// same directory — a symlinked XDG dir, a bind mount, an
/// `applications/` linked from another data dir — so probing
/// both can only repeat the first probe's verdict.
#[cfg(target_os = "linux")]
fn path_identity(path: &std::path::Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt as _;
    let metadata = std::fs::metadata(path).ok()?;
    Some((metadata.dev(), metadata.ino()))
}

/// Assemble an XDG directory list in precedence order: the
/// per-user directory first (always retained, however long the
/// list), then the honoured entries of the colon list, or the
/// spec `defaults` when the list is unset/empty. Relative
/// entries are invalid per spec and skipped. Every directory
/// returned is probed synchronously during OPEN FILE playback —
/// stat'ed for a desktop entry, scanned for one, and read for
/// `mimeapps.list` — so the honoured entries are bounded
/// ([`XDG_DIRS_MAX_DIRS`] unique, [`XDG_DIRS_MAX_ENTRIES`]
/// scanned): a huge list value must not stall playback probing
/// dir after dir. Entries past the caps are dropped (the
/// association simply is not found there, the same verdict as
/// the entry being absent); duplicate entries — real values
/// repeat the per-user and system dirs — never change a
/// first-match verdict, so they are dropped without consuming
/// the unique budget. The same goes for symlink/bind-mount
/// aliases of a directory already listed (see
/// [`path_identity`]): kept, each alias re-scanned the same
/// `applications/` and re-probed the same `mimeapps.list`
/// files, charging the shared scan budget per alias until a
/// scan-only entry in a later, distinct directory dropped
/// out. The first occurrence keeps its precedence; a
/// directory that cannot be stat'ed has no identity to alias
/// and is kept as before.
#[cfg(target_os = "linux")]
fn xdg_dirs_from(
    home_dir: Option<std::path::PathBuf>,
    list: Option<&std::ffi::OsStr>,
    defaults: &[&str],
) -> Vec<std::path::PathBuf> {
    let mut dirs: Vec<std::path::PathBuf> = Vec::new();
    let mut seen_identities: std::collections::HashSet<(u64, u64)> =
        std::collections::HashSet::new();
    if let Some(dir) = home_dir {
        if let Some(identity) = path_identity(&dir) {
            seen_identities.insert(identity);
        }
        dirs.push(dir);
    }
    // Whether `dir` is a repeat — exact, or an alias of a
    // directory already kept. Exact repeats are judged first,
    // without a stat, so a duplicate flood costs no probes.
    let mut is_repeat = |dir: &std::path::Path, dirs: &[std::path::PathBuf]| {
        if dirs.iter().any(|kept| kept == dir) {
            return true;
        }
        match path_identity(dir) {
            Some(identity) => !seen_identities.insert(identity),
            None => false,
        }
    };
    match list {
        Some(value) if !value.is_empty() => {
            let mut added = 0;
            for dir in std::env::split_paths(value).take(XDG_DIRS_MAX_ENTRIES) {
                if added >= XDG_DIRS_MAX_DIRS {
                    break;
                }
                if dir.is_absolute() && !is_repeat(&dir, &dirs) {
                    dirs.push(dir);
                    added += 1;
                }
            }
        }
        _ => {
            for default in defaults {
                let dir = std::path::PathBuf::from(default);
                if !is_repeat(&dir, &dirs) {
                    dirs.push(dir);
                }
            }
        }
    }
    dirs
}

/// XDG data directories in association precedence order
/// (`$XDG_DATA_HOME`, then `$XDG_DATA_DIRS`), spec defaults when
/// unset; relative entries are invalid per spec and skipped.
#[cfg(target_os = "linux")]
fn xdg_data_dirs() -> Vec<std::path::PathBuf> {
    let data_home = std::env::var_os("XDG_DATA_HOME")
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| {
            std::env::var_os("HOME")
                .map(|home| std::path::PathBuf::from(home).join(".local/share"))
                .filter(|p| p.is_absolute())
        });
    xdg_dirs_from(
        data_home,
        std::env::var_os("XDG_DATA_DIRS").as_deref(),
        &["/usr/local/share", "/usr/share"],
    )
}

/// XDG config directories in association precedence order
/// (`$XDG_CONFIG_HOME`, then `$XDG_CONFIG_DIRS`), spec defaults
/// when unset; relative entries are invalid per spec and
/// skipped.
#[cfg(target_os = "linux")]
fn xdg_config_dirs() -> Vec<std::path::PathBuf> {
    let config_home = std::env::var_os("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| {
            std::env::var_os("HOME")
                .map(|home| std::path::PathBuf::from(home).join(".config"))
                .filter(|p| p.is_absolute())
        });
    xdg_dirs_from(
        config_home,
        std::env::var_os("XDG_CONFIG_DIRS").as_deref(),
        &["/etc/xdg"],
    )
}

/// Upper bound on desktop-specific `mimeapps.list` prefixes
/// honoured from `$XDG_CURRENT_DESKTOP`. Real values name one
/// desktop, occasionally two (`ubuntu:GNOME`); each prefix
/// multiplies the files probed per directory, so 16 is generous
/// headroom.
#[cfg(target_os = "linux")]
const DESKTOP_PREFIXES_MAX: usize = 16;

/// Desktop-specific `mimeapps.list` prefixes from an
/// `$XDG_CURRENT_DESKTOP` value (`gnome-`, `kde-`, …), in
/// listed order, duplicates dropped. Anything that could
/// escape the directory it prefixes a file in is skipped rather
/// than joined into a path, and the honoured prefixes are
/// bounded ([`DESKTOP_PREFIXES_MAX`]) so a huge value cannot
/// multiply the association lookup's file probes without end.
#[cfg(target_os = "linux")]
fn desktop_prefixes_from(value: &str) -> Vec<String> {
    let mut prefixes: Vec<String> = Vec::new();
    for desktop in value.split(':').take(XDG_DIRS_MAX_ENTRIES) {
        if prefixes.len() >= DESKTOP_PREFIXES_MAX {
            break;
        }
        let desktop = desktop.trim().to_ascii_lowercase();
        if desktop.is_empty()
            || !desktop
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            continue;
        }
        let prefix = format!("{desktop}-");
        if !prefixes.contains(&prefix) {
            prefixes.push(prefix);
        }
    }
    prefixes
}

/// Desktop-specific `mimeapps.list` prefixes from
/// `$XDG_CURRENT_DESKTOP`; see [`desktop_prefixes_from`].
#[cfg(target_os = "linux")]
fn current_desktop_prefixes() -> Vec<String> {
    desktop_prefixes_from(&std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default())
}

/// `mimeapps.list` files in the precedence order `xdg-mime`
/// reads them: each config directory (desktop-specific file
/// before the plain one), then each data directory's
/// `applications/` subdirectory the same way. A directory
/// already listed — the same path, or a symlink/bind-mount
/// alias of it (a config directory that is also a data
/// directory's `applications/`, an aliased config dir) — is
/// probed once, at its first occurrence: its files are the
/// same files, so a repeat could only re-probe them (the
/// reads themselves already dedupe by file identity; this
/// keeps the per-prefix open probes from multiplying too).
#[cfg(target_os = "linux")]
fn mimeapps_list_files(
    config_dirs: &[std::path::PathBuf],
    data_dirs: &[std::path::PathBuf],
    desktop_prefixes: &[String],
) -> Vec<std::path::PathBuf> {
    let mut files = Vec::new();
    let mut seen_dirs: Vec<std::path::PathBuf> = Vec::new();
    let mut seen_identities: std::collections::HashSet<(u64, u64)> =
        std::collections::HashSet::new();
    let mut push_dir = |dir: &std::path::Path| {
        if seen_dirs.iter().any(|seen| seen == dir) {
            return;
        }
        if let Some(identity) = path_identity(dir) {
            if !seen_identities.insert(identity) {
                return;
            }
        }
        seen_dirs.push(dir.to_path_buf());
        for prefix in desktop_prefixes {
            files.push(dir.join(format!("{prefix}mimeapps.list")));
        }
        files.push(dir.join("mimeapps.list"));
    };
    for dir in config_dirs {
        push_dir(dir);
    }
    for dir in data_dirs {
        push_dir(&dir.join("applications"));
    }
    files
}

/// Upper bound on one desktop-association text file
/// (`mimeapps.list` or a `.desktop` entry) read during OPEN
/// FILE playback. Real files are kilobytes; 1 MB is generous
/// headroom.
#[cfg(target_os = "linux")]
const DESKTOP_ASSOCIATION_MAX_FILE_BYTES: u64 = 1_000_000;

/// Read a desktop-association text file (`mimeapps.list` or a
/// `.desktop` entry) with the bound playback needs: only a
/// regular file within the cap is read, so a FIFO/device at the
/// path cannot block the open/read indefinitely or stream
/// without end (a FIFO reports metadata length 0, so a length
/// check alone does not stop it), and an oversized entry is
/// declined/skipped instead of loaded whole. The open is
/// non-blocking and the opened fd is judged regular/within-cap
/// before any byte is read, so an entry swapped for a FIFO or
/// device (or a symlink to one) between any earlier check and
/// this open cannot park playback in a blocking open — judging
/// the path's metadata first and opening after left exactly
/// that window. The cap is also re-checked on the bytes
/// actually read, so a file growing after the fd check still
/// declines. Non-UTF-8 declines like the plain
/// `read_to_string` this replaces.
#[cfg(target_os = "linux")]
fn read_desktop_association_text(path: &std::path::Path) -> Option<String> {
    read_desktop_association_text_capped(path, DESKTOP_ASSOCIATION_MAX_FILE_BYTES).0
}

/// [`read_desktop_association_text`] against a caller-owned
/// byte cap, also reporting how many bytes were actually read
/// so a caller probing many files can charge them against one
/// shared budget (see [`added_association_ids`]). A file the
/// fd metadata already judges oversized/non-regular is
/// declined before any byte is read and charges nothing, so
/// later, smaller files can still be tried; bytes read from a
/// file that then declines (grew past the cap, non-UTF-8,
/// read error) are charged, so the shared total stays honest.
#[cfg(target_os = "linux")]
fn read_desktop_association_text_capped(
    path: &std::path::Path,
    max_bytes: u64,
) -> (Option<String>, usize) {
    read_desktop_association_text_capped_seen(path, max_bytes, None)
}

/// [`read_desktop_association_text_capped`] with alias
/// dedupe: when `seen` is given, the opened file's identity
/// (`st_dev`, `st_ino` from the fd, so the file actually
/// opened is judged, not a path checked earlier) is recorded
/// in it, and a later probe of the same underlying file —
/// the same path again, or a symlink/hardlink alias of it
/// (a symlinked config/data directory, an entry installed
/// under several names) — declines without reading or
/// charging the shared budget again. The first attempt's
/// verdict stands for its aliases: the contents are the
/// same file's, and the cap a caller passes only shrinks as
/// its budget is spent, so an alias could only decline the
/// same way or re-read the same bytes. A path that cannot
/// be opened records no identity and declines as before.
/// Callers keep one `seen` set per resolution phase: the
/// same file probed as a `mimeapps.list` and later as a
/// candidate entry is parsed differently in each phase, so
/// it is read once per phase, not once overall.
#[cfg(target_os = "linux")]
fn read_desktop_association_text_capped_seen(
    path: &std::path::Path,
    max_bytes: u64,
    seen: Option<&mut std::collections::HashSet<(u64, u64)>>,
) -> (Option<String>, usize) {
    use std::io::Read as _;
    use std::os::unix::fs::MetadataExt as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).custom_flags(libc::O_NONBLOCK);
    let Ok(file) = opts.open(path) else {
        return (None, 0);
    };
    let Ok(metadata) = file.metadata() else {
        return (None, 0);
    };
    if let Some(seen) = seen {
        if !seen.insert((metadata.dev(), metadata.ino())) {
            return (None, 0);
        }
    }
    if !metadata.is_file() || metadata.len() > max_bytes {
        return (None, 0);
    }
    let mut bytes = Vec::new();
    let read = file.take(max_bytes + 1).read_to_end(&mut bytes);
    let charged = bytes.len();
    if read.is_err() || bytes.len() as u64 > max_bytes {
        return (None, charged);
    }
    (String::from_utf8(bytes).ok(), charged)
}

/// Upper bound on total desktop-association bytes — every
/// `mimeapps.list` probed plus every candidate `.desktop`
/// entry read — by one OPEN FILE association resolution,
/// shared across both phases in precedence order (lists
/// first, then entries; see [`added_association_ids`] and
/// [`first_usable_associated_launch`]). One resolution probes
/// up to ~2210 list files (65 config + 65 data directories,
/// each with up to 16 desktop-specific prefixes plus the
/// plain file) and tries up to 16 `[Added Associations]`
/// candidates, so the per-file cap alone allowed gigabytes
/// of reading/parsing per open from just-under-cap files,
/// and a separate budget per phase still allowed ~8 MB
/// aggregate. Real resolutions read a handful of
/// kilobyte-sized files; 4 MB is generous headroom (four
/// per-file-maximum files).
#[cfg(target_os = "linux")]
const DESKTOP_ASSOCIATION_MAX_TOTAL_BYTES: usize = 4_000_000;

/// Desktop-file IDs associated with `mime` under
/// `[Added Associations]`, in file precedence then listed
/// order, duplicates and path-shaped IDs dropped. Bounded:
/// an oversized list file is skipped, the bytes read across
/// every probed list share the resolution's one budget
/// ([`DESKTOP_ASSOCIATION_MAX_TOTAL_BYTES`]), the same file probed
/// twice — the same path (a config directory that is also a
/// data directory's `applications/`) or a symlink/hardlink
/// alias of it — is read once, and at most a handful of
/// candidates are ever tried, so pathological
/// `mimeapps.list` files cannot stall playback. A list that
/// no longer fits the remaining budget is skipped whole —
/// never parsed as a truncated prefix — and a later list
/// that does fit still contributes; candidates past the
/// budget simply drop out, to the `xdg-open` fallback.
/// `[Removed Associations]` is deliberately not subtracted:
/// it removes an entry's own `MimeType=` association, and an
/// explicitly added association stands (the desktop's own
/// lookup behaves the same way).
#[cfg(target_os = "linux")]
fn added_association_ids(mime: &str, files: &[std::path::PathBuf]) -> Vec<String> {
    let mut remaining = DESKTOP_ASSOCIATION_MAX_TOTAL_BYTES;
    added_association_ids_with_budget(mime, files, &mut remaining)
}

/// [`added_association_ids`] against a caller-owned remaining
/// byte budget: the list reads charge against it, and what
/// remains is left for the resolution's candidate entry
/// reads (see [`first_usable_associated_launch_with_budget`]).
#[cfg(target_os = "linux")]
fn added_association_ids_with_budget(
    mime: &str,
    files: &[std::path::PathBuf],
    remaining: &mut usize,
) -> Vec<String> {
    const MAX_CANDIDATES: usize = 16;
    let mut ids: Vec<String> = Vec::new();
    let mut seen_files: std::collections::HashSet<&std::path::Path> =
        std::collections::HashSet::new();
    let mut seen_identities: std::collections::HashSet<(u64, u64)> =
        std::collections::HashSet::new();
    for file in files {
        if *remaining == 0 {
            break;
        }
        if !seen_files.insert(file.as_path()) {
            continue;
        }
        let cap = (DESKTOP_ASSOCIATION_MAX_FILE_BYTES as usize).min(*remaining) as u64;
        let (contents, charged) =
            read_desktop_association_text_capped_seen(file, cap, Some(&mut seen_identities));
        *remaining = remaining.saturating_sub(charged);
        let Some(contents) = contents else {
            continue;
        };
        let mut in_added = false;
        for line in contents.lines() {
            let line = line.trim();
            if line.starts_with('[') {
                in_added = line == "[Added Associations]";
                continue;
            }
            if !in_added || line.starts_with('#') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            if key.trim() != mime {
                continue;
            }
            for id in value.split(';').map(str::trim) {
                if id.ends_with(".desktop")
                    && !id.contains('/')
                    && !id.contains('\\')
                    && !ids.iter().any(|seen| seen == id)
                {
                    ids.push(id.to_string());
                    if ids.len() >= MAX_CANDIDATES {
                        return ids;
                    }
                }
            }
        }
    }
    ids
}

/// Upper bound on directory entries examined by one OPEN
/// FILE association resolution, shared across every candidate
/// ID it tries (see [`desktop_candidate_paths`]) and every
/// root and subdirectory a lookup recurses into. Real
/// applications directories hold at most a few thousand
/// entries in total (system, flatpak
/// exports and per-user combined); 16384 is generous headroom
/// while keeping a huge or hostile directory — millions of
/// entries, or a slow filesystem — from stalling OPEN playback
/// enumerating, sorting and stat-ing all of them.
#[cfg(target_os = "linux")]
const DESKTOP_FILE_SCAN_MAX_ENTRIES: usize = 16384;

/// Locate desktop file `id` under `<data-dir>/applications/`
/// (then the legacy `<data-dir>/applnk/`, which `xdg-mime`
/// still validates a default association against), honouring
/// the spec's subdirectory mapping (an entry at
/// `applications/foo/bar.desktop` has ID `foo-bar.desktop`).
/// `xdg-mime`'s own fallback scan reports only the basename
/// (`bar.desktop`) for such an entry, and `xdg-open` finds it
/// by recursing into subdirectories; a basename match in a
/// subdirectory is therefore accepted too, after any exact ID
/// match in the same directory. The id comes from `xdg-mime`
/// or `mimeapps.list`; anything path-shaped is rejected
/// rather than followed outside the applications dirs. The
/// recursive scan is bounded by the caller's remaining scan
/// budget (see [`find_desktop_file_in`]); the direct-ID check
/// in each root is a single stat and is never budgeted away,
/// so the common association still resolves however large a
/// sibling directory grows, and however much of a shared
/// candidate budget earlier IDs spent.
#[cfg(target_os = "linux")]
fn find_desktop_file(id: &str, data_dirs: &[std::path::PathBuf]) -> Option<std::path::PathBuf> {
    let mut budget = DESKTOP_FILE_SCAN_MAX_ENTRIES;
    find_desktop_file_with_budget(id, data_dirs, &mut budget)
}

/// [`find_desktop_file`] against a caller-owned remaining
/// scan `budget`, so one resolution trying several candidate
/// IDs shares a single allowance across all of them. A root
/// that is an alias of one already tried in this lookup —
/// an aliased data directory, or an `applications/` (or
/// `applnk/`) linked from another data dir — is skipped:
/// its direct entry and scan verdicts are the first root's,
/// and re-scanning it charged the shared budget again per
/// alias, starving scan-only entries in later, distinct
/// directories. First-match precedence is unchanged, as the
/// entry is reported through the first root naming it.
/// Subdirectory aliases inside a root are handled one level
/// down, in [`find_desktop_file_in`]: unlike a root alias
/// they name entries under a different derived ID, so they
/// are walked, not skipped, but from a cached listing that
/// does not re-charge the scan budget.
#[cfg(target_os = "linux")]
fn find_desktop_file_with_budget(
    id: &str,
    data_dirs: &[std::path::PathBuf],
    budget: &mut usize,
) -> Option<std::path::PathBuf> {
    if !id.ends_with(".desktop") || id.contains('/') || id.contains('\\') {
        return None;
    }
    let mut seen_roots: std::collections::HashSet<(u64, u64)> = std::collections::HashSet::new();
    let mut cache = DesktopScanCache::new();
    for dir in data_dirs {
        for subdir in ["applications", "applnk"] {
            let root = dir.join(subdir);
            if let Some(identity) = path_identity(&root) {
                if !seen_roots.insert(identity) {
                    continue;
                }
            }
            let direct = root.join(id);
            if direct.is_file() {
                return Some(direct);
            }
            let mut basename_match = None;
            if let Some(found) =
                find_desktop_file_in(&root, &root, id, 0, &mut basename_match, budget, &mut cache)
            {
                return Some(found);
            }
            if let Some(found) = basename_match {
                return Some(found);
            }
        }
    }
    None
}

/// Directory listings already examined by one desktop-file
/// lookup, keyed by physical identity ([`path_identity`]),
/// with each entry's name and directory-ness in sorted
/// order. A symlinked subdirectory inside an `applications/`
/// root — or a cycle back to an ancestor — reaches a
/// directory already listed under another prefix: its
/// entries still derive different IDs there
/// (`alias-foo.desktop` is a distinct entry from
/// `real-foo.desktop`, and the first prefix in sorted order
/// wins the basename fallback), so the repeat visit is
/// walked under its own prefix, but from this cache rather
/// than re-enumerating the directory and re-charging the
/// shared scan budget per alias until scan-only entries in
/// later, distinct directories starved. Repeat walks are
/// not free, though: a directory full of aliases of itself
/// would otherwise multiply the walk combinatorially within
/// the depth cap, so cached entries examined charge a
/// separate repeat allowance of the same size as the scan
/// budget. Exhausting it skips further repeat visits whole
/// (never a sorted prefix of one) but leaves the scan
/// budget for distinct directories untouched, so an alias
/// flood can no longer starve them; only an exact or
/// basename match reachable solely through a late alias of
/// a large directory can still drop out, as it did when the
/// aliases spent the scan budget itself.
#[cfg(target_os = "linux")]
struct DesktopScanCache {
    listings: std::collections::HashMap<(u64, u64), std::rc::Rc<Vec<(std::ffi::OsString, bool)>>>,
    repeat_remaining: usize,
}

#[cfg(target_os = "linux")]
impl DesktopScanCache {
    fn new() -> Self {
        Self {
            listings: std::collections::HashMap::new(),
            repeat_remaining: DESKTOP_FILE_SCAN_MAX_ENTRIES,
        }
    }
}

/// Recursive arm of [`find_desktop_file`]: returns an exact
/// derived-ID match at once, and records the first (in sorted
/// order, like the shell glob `xdg-open` recurses with)
/// subdirectory basename match in `basename_match` for the
/// caller to use only when no exact match exists.
///
/// `budget` is the lookup's remaining entry allowance, shared
/// across the whole recursion and every root the caller tries,
/// so breadth cannot multiply past the cap one subdirectory at
/// a time. A directory whose entries exceed the remaining
/// budget is skipped whole — rather than scanned up to the
/// budget — so the verdict never depends on `read_dir` order,
/// and the budget is spent: later roots still get their
/// direct-ID check, but no further scan of a directory not
/// already listed. Error entries count toward the budget, so
/// a directory yielding endless errors is bounded too.
/// Entries already collected from an ancestor directory are
/// still examined after a subdirectory exhausts the budget.
/// A directory already listed in this lookup (a symlinked
/// subdirectory alias, a cycle) is re-walked from `cache`
/// under its new prefix without charging `budget` again;
/// see [`DesktopScanCache`].
#[cfg(target_os = "linux")]
fn find_desktop_file_in(
    root: &std::path::Path,
    dir: &std::path::Path,
    id: &str,
    depth: usize,
    basename_match: &mut Option<std::path::PathBuf>,
    budget: &mut usize,
    cache: &mut DesktopScanCache,
) -> Option<std::path::PathBuf> {
    if depth > 4 {
        return None;
    }
    let identity = path_identity(dir);
    let listing = match identity.and_then(|identity| cache.listings.get(&identity).cloned()) {
        Some(listing) => {
            if listing.len() > cache.repeat_remaining {
                cache.repeat_remaining = 0;
                return None;
            }
            cache.repeat_remaining -= listing.len();
            listing
        }
        None => {
            if *budget == 0 {
                return None;
            }
            // One unreadable subdirectory must not abort the
            // whole search: the association may live in a
            // sibling, and missing it drops the macro's extra
            // arguments to the `xdg-open` fallback. The empty
            // listing is cached, so aliases of the unreadable
            // directory do not each re-attempt the open.
            let Ok(entries) = std::fs::read_dir(dir) else {
                if let Some(identity) = identity {
                    cache
                        .listings
                        .insert(identity, std::rc::Rc::new(Vec::new()));
                }
                return None;
            };
            let mut paths: Vec<std::path::PathBuf> = Vec::new();
            let mut seen = 0;
            // One entry past the remaining budget distinguishes
            // "exactly budget" from "oversized" without
            // enumerating the rest of the directory.
            for entry in entries.take(*budget + 1) {
                seen += 1;
                if seen > *budget {
                    *budget = 0;
                    return None;
                }
                if let Ok(entry) = entry {
                    paths.push(entry.path());
                }
            }
            *budget -= seen;
            paths.sort();
            let listing = std::rc::Rc::new(
                paths
                    .iter()
                    .filter_map(|path| {
                        path.file_name()
                            .map(|name| (name.to_os_string(), path.is_dir()))
                    })
                    .collect::<Vec<_>>(),
            );
            if let Some(identity) = identity {
                cache
                    .listings
                    .insert(identity, std::rc::Rc::clone(&listing));
            }
            listing
        }
    };
    for (name, is_dir) in listing.iter() {
        let path = dir.join(name);
        if *is_dir {
            if let Some(found) =
                find_desktop_file_in(root, &path, id, depth + 1, basename_match, budget, cache)
            {
                return Some(found);
            }
        } else if path.extension().is_some_and(|e| e == "desktop") {
            let Some(derived) = path
                .strip_prefix(root)
                .ok()
                .map(|rel| rel.to_string_lossy().replace('/', "-"))
            else {
                continue;
            };
            if derived == id {
                return Some(path);
            }
            if basename_match.is_none() && path.file_name().is_some_and(|name| name == id) {
                *basename_match = Some(path);
            }
        }
    }
    None
}

/// Build the launch from a desktop entry: the argv from its
/// `Exec=` line, honouring the entry's `TryExec=` guard and
/// `Path=` working directory (both plain keyfile strings, like
/// `Name`/`Icon`). A guard that does not resolve to an
/// executable file — absolute, relative to `cwd` (or joined onto
/// a `PATH` directory), or a bare name searched in `PATH`, the
/// places the desktop looks — means the entry is not installed:
/// it declines with a log line naming the guard instead of
/// launching the program anyway. A `Path=` naming an existing
/// directory (relative taken against `cwd`) becomes the launch
/// working directory; one naming anything else declines the
/// same way rather than launching in the wrong directory. An
/// empty or unreadable (invalid-escape) `Path=`/`TryExec=` value
/// configures nothing, matching the desktop's own parser.
/// In the `Exec=` line, unquoted field codes expand to `target` (`%f`/`%F` path,
/// `%u`/`%U` URI, `%i` icon, `%c` name, `%k` entry location;
/// deprecated codes vanish), while a code inside a quoted
/// argument stays literal and places nothing — the spec says
/// field codes must not be used there, and expanding one would
/// hand the program the document where it asked for the literal
/// text. `%%` alone collapses to a literal percent either way,
/// which is how a quoted path containing `%f` is written. A
/// target with no unquoted file/URI code to land in is appended
/// so the document still opens, and the macro's extra arguments
/// follow it — except before a `--` operand separator guarding
/// the document (`Exec=player -- %U`), where appending them
/// after the document would hand them to the program as
/// further file operands instead of options (see
/// [`desktop_extra_arguments_insert_at`]). `None` for an entry
/// that cannot be launched
/// this way (no `Exec=`, `Terminal=true`, `Hidden=true`, an
/// unquoted field code where the program belongs, a stale
/// `TryExec=` guard, an unusable `Path=`) — the caller falls
/// back to `xdg-open`, which applies the same guard/directory
/// rules itself and reports the failure there.
#[cfg(target_os = "linux")]
fn desktop_entry_launch(
    desktop_path: &std::path::Path,
    target: Option<&AssociatedTarget>,
    extra: &[String],
    cwd: &std::path::Path,
    path_var: Option<&std::ffi::OsStr>,
) -> Option<AssociatedLaunch> {
    let contents = read_desktop_association_text(desktop_path)?;
    desktop_entry_launch_from_contents(&contents, desktop_path, target, extra, cwd, path_var)
}

/// [`desktop_entry_launch`] against a caller-owned remaining
/// byte budget shared across one resolution's candidates
/// (see [`first_usable_associated_launch`]): the entry read
/// is capped at what remains, charged by bytes actually
/// read, and an entry that no longer fits declines whole
/// before any byte is read, so a later, smaller candidate
/// can still be tried. `seen_identities` carries the
/// candidates already attempted, so an alias of one of them
/// declines without a second read (see
/// [`read_desktop_association_text_capped_seen`]).
#[cfg(target_os = "linux")]
fn desktop_entry_launch_with_budget(
    desktop_path: &std::path::Path,
    target: Option<&AssociatedTarget>,
    extra: &[String],
    cwd: &std::path::Path,
    path_var: Option<&std::ffi::OsStr>,
    remaining: &mut usize,
    seen_identities: &mut std::collections::HashSet<(u64, u64)>,
) -> Option<AssociatedLaunch> {
    let cap = (DESKTOP_ASSOCIATION_MAX_FILE_BYTES as usize).min(*remaining) as u64;
    let (contents, charged) =
        read_desktop_association_text_capped_seen(desktop_path, cap, Some(seen_identities));
    *remaining = remaining.saturating_sub(charged);
    let contents = contents?;
    desktop_entry_launch_from_contents(&contents, desktop_path, target, extra, cwd, path_var)
}

#[cfg(target_os = "linux")]
fn desktop_entry_launch_from_contents(
    contents: &str,
    desktop_path: &std::path::Path,
    target: Option<&AssociatedTarget>,
    extra: &[String],
    cwd: &std::path::Path,
    path_var: Option<&std::ffi::OsStr>,
) -> Option<AssociatedLaunch> {
    use std::ffi::OsString;
    let mut in_entry = false;
    let (mut exec, mut name, mut icon) = (None, None, None);
    let (mut try_exec, mut path) = (None, None);
    let (mut terminal, mut hidden) = (false, false);
    for line in contents.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_entry || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        match key.trim() {
            "Exec" => exec = Some(value.trim().to_string()),
            // Name/Icon are plain keyfile strings: undo the
            // string escapes once, so `%c`/`%i` expand to the
            // value the desktop shows. An invalid escape makes
            // that one key unreadable, not the whole entry.
            "Name" => name = desktop_string_unescape(value.trim()),
            "Icon" => icon = desktop_string_unescape(value.trim()),
            // `TryExec`/`Path` are plain path strings: no
            // quoting or argument layer, spaces stay literal,
            // and an empty value configures nothing.
            "TryExec" => try_exec = desktop_string_unescape(value.trim()).filter(|v| !v.is_empty()),
            "Path" => path = desktop_string_unescape(value.trim()).filter(|v| !v.is_empty()),
            "Terminal" => terminal = value.trim() == "true",
            "Hidden" => hidden = value.trim() == "true",
            _ => {}
        }
    }
    if terminal || hidden {
        return None;
    }
    if let Some(guard) = &try_exec {
        if !try_exec_found(std::path::Path::new(guard), cwd, path_var) {
            crate::err_line!(
                "openrecorder: warning: {}",
                bounded_warning_line(&format!(
                    "associated application {} not launched: its TryExec guard \
                     {guard} was not found as an executable",
                    desktop_path.display()
                ))
            );
            return None;
        }
    }
    let working_dir = match &path {
        None => None,
        Some(dir) => {
            let dir = std::path::Path::new(dir);
            let candidate = if dir.is_absolute() {
                dir.to_path_buf()
            } else {
                cwd.join(dir)
            };
            if !candidate.is_dir() {
                crate::err_line!(
                    "openrecorder: warning: {}",
                    bounded_warning_line(&format!(
                        "associated application {} not launched: its Path \
                         working directory {} is not an existing directory",
                        desktop_path.display(),
                        candidate.display()
                    ))
                );
                return None;
            }
            Some(candidate)
        }
    };
    let tokens = tokenize_desktop_exec(&exec?)?;
    if tokens.is_empty() || has_file_field_code(&tokens[0]) {
        return None;
    }
    let mut argv: Vec<OsString> = Vec::new();
    let mut target_placed = false;
    for token in &tokens {
        // Whole-token codes count only unquoted: `"%f"` is the
        // literal text, `"%i"` no `--icon` pair, `"%d"` not a
        // deprecated code to remove.
        match token.unquoted_text().as_deref() {
            Some("%f" | "%F") => {
                target_placed = true;
                if let Some(target) = target {
                    argv.push(target.file.clone());
                }
            }
            Some("%u" | "%U") => {
                target_placed = true;
                if let Some(target) = target {
                    argv.push(OsString::from(target.uri.as_str()));
                }
            }
            Some("%i") => {
                if let Some(icon) = &icon {
                    argv.push(OsString::from("--icon"));
                    argv.push(OsString::from(icon.as_str()));
                }
            }
            Some("%d" | "%D" | "%n" | "%N" | "%v" | "%m") => {}
            _ => {
                let (expanded, placed) = expand_desktop_token(
                    token,
                    target,
                    name.as_deref(),
                    icon.as_deref(),
                    desktop_path,
                );
                target_placed |= placed;
                if !expanded.is_empty() || !token.starts_with_percent() {
                    argv.push(OsString::from(expanded));
                }
            }
        }
    }
    if argv.is_empty() {
        return None;
    }
    if let Some(target) = target {
        if !target_placed {
            argv.push(target.file.clone());
        }
    }
    let insert_at = desktop_extra_arguments_insert_at(&argv);
    argv.splice(
        insert_at..insert_at,
        extra.iter().map(|arg| OsString::from(arg.as_str())),
    );
    Some(AssociatedLaunch { argv, working_dir })
}

/// Where the macro's extra arguments land in an associated
/// application's argv: at the end, unless the entry guards its
/// file operand with a `--` separator (`Exec=player -- %U`,
/// the common media-player shape). Appended after the
/// document, an extra `--fullscreen` sits past that separator,
/// where the program parses it as another file operand
/// instead of an option; inserted before the separator it
/// reaches the program as the option the macro authored.
/// Quoting the separator in the entry changes nothing the
/// program receives, so any standalone `--` token counts. Two
/// prefixes own their separator instead: an `env` prefix
/// (`Exec=env -- player %f` — inserting there would hand the
/// macro's option to `env` as the program to run, so the
/// search starts after the program behind the assignments and
/// `env` options), and a shell `-c` form (`Exec=sh -c '…' --
/// %f`, where the separator is the script's `$0` and inserting
/// before it would shift every positional parameter). Both
/// keep the append-at-end order.
#[cfg(target_os = "linux")]
fn desktop_extra_arguments_insert_at(argv: &[std::ffi::OsString]) -> usize {
    let program = std::path::Path::new(&argv[0])
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut start = 1;
    if program == "env" {
        // Skip the assignment/option prefix and the program
        // behind it; only a separator after that program is
        // the program's own.
        let mut i = 1;
        while i < argv.len() {
            let token = argv[i].to_string_lossy();
            if token == "--" {
                i += 1;
                break;
            }
            let is_assignment = token.split_once('=').is_some_and(|(name, _)| {
                !name.is_empty()
                    && name
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                    && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            });
            if is_assignment
                || matches!(
                    token.as_ref(),
                    "-i" | "--ignore-environment" | "-0" | "--null" | "-v" | "--debug"
                )
                || token.starts_with("--unset=")
                || token.starts_with("--chdir=")
            {
                i += 1;
            } else if matches!(token.as_ref(), "-u" | "--unset" | "-C" | "--chdir") {
                i += 2;
            } else {
                break;
            }
        }
        start = (i + 1).min(argv.len());
    }
    if matches!(program.as_str(), "sh" | "bash" | "dash" | "zsh" | "ksh") {
        let separator = argv.iter().position(|arg| arg == "--");
        let command_string = argv[1..].iter().position(|arg| {
            let token = arg.to_string_lossy();
            token.len() > 1
                && token.starts_with('-')
                && !token.starts_with("--")
                && token[1..].contains('c')
        });
        if let (Some(separator), Some(command)) = (separator, command_string) {
            if command + 1 < separator {
                return argv.len();
            }
        }
    }
    argv[start..]
        .iter()
        .position(|arg| arg == "--")
        .map(|offset| start + offset)
        .unwrap_or(argv.len())
}

/// Whether a desktop entry's `TryExec=` guard resolves to an
/// executable file where the desktop looks: an absolute guard
/// as itself, a bare name searched in `PATH`, and a relative
/// guard with a slash taken against the working directory and
/// then joined onto each `PATH` directory. The first two (and
/// the working-directory arm of the third) are exactly
/// [`resolve_associated_program`]'s resolution; only the
/// `PATH`-join arm is extra.
#[cfg(target_os = "linux")]
fn try_exec_found(
    guard: &std::path::Path,
    cwd: &std::path::Path,
    path_var: Option<&std::ffi::OsStr>,
) -> bool {
    use std::os::unix::fs::PermissionsExt;
    if resolve_associated_program(guard, cwd, path_var).is_some() {
        return true;
    }
    if guard.is_absolute() || guard.components().count() <= 1 {
        return false;
    }
    path_var.is_some_and(|v| {
        bounded_path_dirs(v).into_iter().any(|dir| {
            let candidate = dir.join(guard);
            let candidate = if candidate.is_absolute() {
                candidate
            } else {
                cwd.join(candidate)
            };
            std::fs::metadata(&candidate)
                .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
                .unwrap_or(false)
        })
    })
}

/// Expand the unquoted field codes embedded in one `Exec=`
/// token (`--file=%f`); returns the token and whether an
/// unquoted file/URI code was present. A code counts only when
/// both its characters are unquoted — a quoted code, or one
/// split across the quote boundary, stays literal, as do
/// unknown codes. `%%` collapses to one percent quoted or not.
#[cfg(target_os = "linux")]
fn expand_desktop_token(
    token: &DesktopExecToken,
    target: Option<&AssociatedTarget>,
    name: Option<&str>,
    icon: Option<&str>,
    desktop_path: &std::path::Path,
) -> (String, bool) {
    let mut out = String::new();
    let mut placed = false;
    let mut index = 0;
    while index < token.chars.len() {
        let (c, quoted) = token.chars[index];
        if c != '%' {
            out.push(c);
            index += 1;
            continue;
        }
        let Some(&(code, code_quoted)) = token.chars.get(index + 1) else {
            out.push('%');
            break;
        };
        index += 2;
        if code == '%' {
            out.push('%');
            continue;
        }
        if quoted || code_quoted {
            out.push('%');
            out.push(code);
            continue;
        }
        match code {
            'f' | 'F' => {
                placed = true;
                if let Some(target) = target {
                    out.push_str(&target.file.to_string_lossy());
                }
            }
            'u' | 'U' => {
                placed = true;
                if let Some(target) = target {
                    out.push_str(&target.uri);
                }
            }
            'i' => out.push_str(icon.unwrap_or_default()),
            'c' => out.push_str(name.unwrap_or_default()),
            'k' => out.push_str(&desktop_path.to_string_lossy()),
            'd' | 'D' | 'n' | 'N' | 'v' | 'm' => {}
            other => {
                out.push('%');
                out.push(other);
            }
        }
    }
    (out, placed)
}

/// Undo the desktop-entry string escapes (the keyfile layer
/// every string value passes through): `\s` is a space, `\n`,
/// `\t` and `\r` the control characters, `\\` one backslash.
/// Any other escape — `\"`, `\$`, a trailing backslash — is
/// invalid in the file and makes the value unreadable (`None`),
/// matching how the desktop's own keyfile parser rejects it.
#[cfg(target_os = "linux")]
fn desktop_string_unescape(value: &str) -> Option<String> {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next()? {
            's' => out.push(' '),
            'n' => out.push('\n'),
            't' => out.push('\t'),
            'r' => out.push('\r'),
            '\\' => out.push('\\'),
            _ => return None,
        }
    }
    Some(out)
}

/// Whether one `Exec=` token carries an unquoted file/URI
/// field code (`%f`/`%F`/`%u`/`%U`). A quoted code is literal
/// text, and `%%` is a literal percent, so a program path
/// containing `%f` — written `%%f` or quoted — is not a field
/// code and must not decline the entry.
#[cfg(target_os = "linux")]
fn has_file_field_code(token: &DesktopExecToken) -> bool {
    let mut index = 0;
    while index < token.chars.len() {
        let (c, quoted) = token.chars[index];
        if c != '%' {
            index += 1;
            continue;
        }
        let Some(&(code, code_quoted)) = token.chars.get(index + 1) else {
            break;
        };
        index += 2;
        if !quoted && !code_quoted && matches!(code, 'f' | 'F' | 'u' | 'U') {
            return true;
        }
    }
    false
}

/// One `Exec=` argument with the quotedness of each character
/// kept: field-code expansion needs it, since a code inside a
/// quoted argument (or split across the quote boundary) stays
/// literal while an unquoted one expands.
#[cfg(target_os = "linux")]
struct DesktopExecToken {
    /// `(character, was inside double quotes)` per character,
    /// quote delimiters and escape backslashes already undone.
    chars: Vec<(char, bool)>,
}

#[cfg(target_os = "linux")]
impl DesktopExecToken {
    fn text(&self) -> String {
        self.chars.iter().map(|&(c, _)| c).collect()
    }

    /// The token text when no character was quoted, else
    /// `None`: whole-token field codes (`%f`, `%i`, the
    /// deprecated set) count only in that form.
    fn unquoted_text(&self) -> Option<String> {
        self.chars
            .iter()
            .all(|&(_, quoted)| !quoted)
            .then(|| self.text())
    }

    fn starts_with_percent(&self) -> bool {
        self.chars.first().is_some_and(|&(c, _)| c == '%')
    }
}

/// Split a desktop entry `Exec=` value into argv tokens per the
/// Desktop Entry Specification, undoing both escape layers in
/// order: first the keyfile string escapes
/// ([`desktop_string_unescape`]), then the Exec quoting rule —
/// whitespace separates arguments, double quotes group, and
/// inside quotes a backslash escapes only `"`, `` ` ``, `$`
/// and `\` (before any other character both stay literal).
/// That is why a literal backslash in a quoted argument is
/// four backslashes in the file and `\\"` in the file is a
/// literal quote, not the end of the quoted argument. Outside
/// quotes the spec defines no escaping (a backslash there is a
/// reserved character that should have been quoted), so it
/// stays literal rather than eating the next character the way
/// a shell would; single quotes likewise group nothing. Each
/// character keeps whether it was quoted, for field-code
/// expansion. `None` for a value that cannot be read
/// faithfully: an invalid keyfile escape or an unterminated
/// quote.
#[cfg(target_os = "linux")]
fn tokenize_desktop_exec(exec: &str) -> Option<Vec<DesktopExecToken>> {
    let exec = desktop_string_unescape(exec)?;
    let mut tokens = Vec::new();
    let mut current: Vec<(char, bool)> = Vec::new();
    let mut in_quotes = false;
    let mut started = false;
    let mut chars = exec.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                in_quotes = !in_quotes;
                started = true;
            }
            '\\' if in_quotes => {
                started = true;
                match chars.next() {
                    Some(next @ ('"' | '`' | '$' | '\\')) => current.push((next, true)),
                    Some(next) => {
                        current.push(('\\', true));
                        current.push((next, true));
                    }
                    None => return None,
                }
            }
            c if matches!(c, ' ' | '\t' | '\n' | '\r') && !in_quotes => {
                if started {
                    tokens.push(DesktopExecToken {
                        chars: std::mem::take(&mut current),
                    });
                    started = false;
                }
            }
            c => {
                started = true;
                current.push((c, in_quotes));
            }
        }
    }
    if in_quotes {
        return None;
    }
    if started {
        tokens.push(DesktopExecToken { chars: current });
    }
    Some(tokens)
}

/// Whether an executable file can only run via a shell: no `#!`
/// line and no binary format the kernel (or a `binfmt_misc`
/// handler) would accept, so a direct `execve` is ENOEXEC. The
/// elevated arm needs this up front — it cannot retry after
/// `pkexec` fails — and the unprivileged ENOEXEC retry needs it
/// to tell a text script from a binary the kernel rejected. A
/// file with a NUL byte in its head is treated
/// as a binary and left for the kernel/`binfmt_misc`; an
/// unreadable or missing file is left alone too (the launch
/// reports that failure itself).
///
/// Only a regular file is probed. Every caller confirms one
/// first (the launch plan, the associated-program resolver, a
/// spawn that just failed ENOEXEC), but the program can be
/// swapped between that check and this probe — a sync tool or
/// cleanup replacing it mid-launch — and a plain blocking open
/// of a swapped-in FIFO/device (or a symlink to one) would park
/// playback forever, with no stop flag polled here. The open is
/// non-blocking so even a swap landing between any metadata
/// check and the open cannot park it, and the opened fd is
/// judged regular before any byte is read, like the settings
/// store's in-place backup source. A symlink to a regular file
/// still qualifies, as before.
#[cfg(target_os = "linux")]
fn needs_shell_interpreter(program: &std::path::Path) -> bool {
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

/// Argv for the ENOEXEC fallback: `/bin/sh <program> <args…>`, so
/// the script path becomes `$0` and the macro's arguments survive
/// as `$1…` exactly as a shell launch would pass them.
#[cfg(target_os = "linux")]
fn enoexec_shell_argv(argv: &[std::ffi::OsString]) -> Vec<std::ffi::OsString> {
    let mut shell_argv = Vec::with_capacity(argv.len() + 1);
    shell_argv.push(std::ffi::OsString::from("/bin/sh"));
    shell_argv.extend(argv.iter().cloned());
    shell_argv
}

/// Spawn `argv` detached (own session, stdio on `/dev/null`,
/// `working_dir` entered first when given) and return
/// immediately; a reaper thread waits on the child so it does
/// not linger as a zombie, but playback neither blocks on it
/// nor ever kills it.
#[cfg(target_os = "linux")]
fn spawn_detached_reaped(
    argv: &[std::ffi::OsString],
    working_dir: Option<&std::path::Path>,
) -> Result<(), std::io::Error> {
    let pid = spawn_detached_posix(argv, working_dir)?;
    reap_detached(pid, None);
    Ok(())
}

/// Like [`spawn_detached_reaped`], for the `pkexec` wrapper: an
/// exit status that means elevation never happened (see
/// [`elevated_launch_failure_warning`]) is reported through the
/// pending-warning queue — stderr plus the GUI dialog queue,
/// naming the target — instead of a bare stderr line the GUI app
/// never shows. The checked launch already returned `Ok` by then
/// (`pkexec` stays alive for the program's lifetime), so this is
/// the only surface a declined auth prompt gets, matching the
/// Windows/macOS arms where the declined prompt is an `Err` the
/// caller logs and queues.
#[cfg(target_os = "linux")]
fn spawn_detached_elevated(
    argv: &[std::ffi::OsString],
    working_dir: Option<&std::path::Path>,
    path: &str,
) -> Result<(), std::io::Error> {
    let pid = spawn_detached_posix(argv, working_dir)?;
    reap_detached(pid, Some(path.to_string()));
    Ok(())
}

/// Reap a detached child on a thread, reporting a `pkexec`
/// elevation failure (see [`spawn_detached_elevated`]) when
/// `elevated_path` names the target.
#[cfg(target_os = "linux")]
fn reap_detached(pid: libc::pid_t, elevated_path: Option<String>) {
    std::thread::spawn(move || {
        let mut status: libc::c_int = 0;
        // SAFETY: `pid` is our spawned child and `status` is a
        // valid out-pointer; EINTR simply retries the wait.
        let waited = loop {
            let rc = unsafe { libc::waitpid(pid, &mut status, 0) };
            if rc >= 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                break rc;
            }
        };
        if waited >= 0 {
            if let Some(path) = &elevated_path {
                let code = if libc::WIFEXITED(status) {
                    Some(libc::WEXITSTATUS(status))
                } else {
                    None
                };
                if let Some(warning) = elevated_launch_failure_warning(path, code) {
                    super::linux::warn_pending_once("open-file-elevated-failed", &warning);
                }
            }
        }
    });
}

/// Spawn `argv` in its own session with stdio on `/dev/null`
/// via `posix_spawnp` (a slash-free program name — `pkexec` —
/// resolves through `PATH`, like `Command` did), returning the
/// child pid. `Command` with a `pre_exec` setsid cannot be used
/// here: that forces the standard library's fork path, whose
/// child silently retries an `ENOEXEC` exec through `/bin/sh`,
/// so a binary the kernel rejects (wrong architecture, foreign
/// format) was shell-parsed and reported as a successful
/// launch. `posix_spawnp` reports the exec failure itself,
/// which is what lets the caller tell a shebang-less text
/// script (retry through `/bin/sh`) from a binary (surface the
/// failure) and keeps a `binfmt_misc` handler's verdict final.
#[cfg(target_os = "linux")]
fn spawn_detached_posix(
    argv: &[std::ffi::OsString],
    working_dir: Option<&std::path::Path>,
) -> Result<libc::pid_t, std::io::Error> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    extern "C" {
        static environ: *mut *mut libc::c_char;
    }
    let nul_error = || {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "launch argument contains a NUL character",
        )
    };
    if argv.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "launch argv is empty",
        ));
    }
    let c_argv: Vec<CString> = argv
        .iter()
        .map(|arg| CString::new(arg.as_bytes()))
        .collect::<Result<_, _>>()
        .map_err(|_| nul_error())?;
    let c_working_dir = working_dir
        .map(|dir| CString::new(dir.as_os_str().as_bytes()))
        .transpose()
        .map_err(|_| nul_error())?;
    let mut argv_ptrs: Vec<*mut libc::c_char> = c_argv
        .iter()
        .map(|arg| arg.as_ptr() as *mut libc::c_char)
        .collect();
    argv_ptrs.push(std::ptr::null_mut());
    // SAFETY: every pointer handed to libc below outlives the
    // call (`c_argv`/`argv_ptrs`/`c_working_dir` are owned here,
    // `environ` is the process environment), the attr/actions
    // objects are initialised before use and destroyed on every
    // path after, and a nonzero return is the errno itself.
    unsafe {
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
        let mut rc = libc::posix_spawnattr_setflags(attr.as_mut_ptr(), libc::POSIX_SPAWN_SETSID);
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
            if let Some(dir) = &c_working_dir {
                rc = libc::posix_spawn_file_actions_addchdir_np(actions.as_mut_ptr(), dir.as_ptr());
            }
        }
        let mut pid: libc::pid_t = 0;
        if rc == 0 {
            rc = libc::posix_spawnp(
                &mut pid,
                argv_ptrs[0],
                actions.as_ptr(),
                attr.as_ptr(),
                argv_ptrs.as_ptr(),
                environ,
            );
        }
        libc::posix_spawn_file_actions_destroy(actions.as_mut_ptr());
        libc::posix_spawnattr_destroy(attr.as_mut_ptr());
        if rc != 0 {
            return Err(std::io::Error::from_raw_os_error(rc));
        }
        Ok(pid)
    }
}

/// The warning for a finished `pkexec` wrapper, or `None` when it
/// launched. `pkexec` reserves 126 for a dismissed authentication
/// dialog and 127 for not-authorized / an error obtaining
/// authorization; every other status is the launched program's
/// own exit code propagated back, which is not a launch failure
/// (the unprivileged detached launch reports none either) and
/// must not pop a warning — possibly long after playback ended.
/// A program that itself exits 126/127 is indistinguishable and
/// gets the warning; the wording names the status so that case
/// stays diagnosable.
#[cfg(target_os = "linux")]
fn elevated_launch_failure_warning(path: &str, code: Option<i32>) -> Option<String> {
    let detail = match code {
        Some(126) => {
            "pkexec exited with status 126 (the administrator \
                      authorization dialog was dismissed)"
        }
        Some(127) => {
            "pkexec exited with status 127 (administrator \
                      authorization could not be obtained, or an error occurred)"
        }
        _ => return None,
    };
    Some(format!(
        "openrecorder: warning: could not open {path} as administrator: \
         {detail}, so it was not launched"
    ))
}

/// Detach a launched child from the recorder: own session and
/// stdio on `/dev/null`. Without this the program (or the
/// `xdg-open` launcher, whose app inherits both) stays in the
/// recorder's session with the recorder's fds — a terminal
/// Ctrl-C / SIGHUP aimed at a `--play` run kills the program the
/// macro just opened, a program reading stdin steals the
/// playback prompt's input, and one holding the recorder's
/// stdout pipe keeps a piped `--play` from seeing EOF until it
/// exits. The other backends' shell launch detaches the same
/// way; a launch failure still surfaces through the exit status
/// the callers already check.
#[cfg(target_os = "linux")]
fn detach_launched_child(cmd: &mut std::process::Command) {
    use std::os::unix::process::CommandExt as _;
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    // SAFETY: setsid in the forked child before exec.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
}

/// Run a *launcher* (`xdg-open`): wait up to `timeout` so an
/// immediate launch failure (no handler, missing file) surfaces as
/// `Err` — a nonzero exit is a failure, not a success. A launcher
/// still running at the deadline has presumably handed off to a
/// foreground app: detach a reaper and report `Ok` rather than
/// killing the app the user just opened.
#[cfg(target_os = "linux")]
fn run_launcher(cmd: std::process::Command, timeout: std::time::Duration) -> Result<(), String> {
    run_launcher_stoppable(cmd, timeout, &|| false)
}

/// [`run_launcher`] polling the playback stop flag: a stop landing
/// while the launcher is still dispatching abandons the wait at
/// once (same detach-a-reaper, never-kill outcome as the deadline)
/// instead of holding the playback worker for the full bound —
/// the launch already happened and cannot be unlaunched, but
/// playback must finish promptly. A stop already set at entry
/// spawns nothing.
#[cfg(target_os = "linux")]
fn run_launcher_stoppable(
    mut cmd: std::process::Command,
    timeout: std::time::Duration,
    is_stopped: &dyn Fn() -> bool,
) -> Result<(), String> {
    if is_stopped() {
        return Ok(());
    }
    detach_launched_child(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => {
                return Err(format!("launcher exited with {status}"));
            }
            Ok(None) if !is_stopped() && std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Ok(None) => {
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
                return Ok(());
            }
            Err(e) => return Err(e.to_string()),
        }
    }
}

/// One `/proc` scan: the names that could be read, plus the first
/// failure that makes the list incomplete, if any. A scan failure
/// must never read as "no processes": an unreadable or missing
/// `/proc`, an entry that cannot be read, another user's `comm`
/// refused under restricted visibility, or a `hidepid` mount hiding
/// other users' processes entirely all mean a not-found answer
/// cannot be trusted. Callers shape the failure per surface (see
/// the `linux_process_exists*_from` helpers and the picker legs).
#[cfg(target_os = "linux")]
pub(super) struct LinuxProcessEnumeration {
    pub(super) names: Vec<String>,
    pub(super) failure: Option<String>,
}

/// Scan the real `/proc`. See [`linux_process_enumeration_in`].
#[cfg(target_os = "linux")]
pub(super) fn linux_process_enumeration() -> LinuxProcessEnumeration {
    linux_process_enumeration_in(std::path::Path::new("/proc"))
}

/// Playback form of [`linux_process_enumeration`]: a stop
/// landing during the scan abandons it at the next entry
/// instead of reading `comm`/`stat`/`exe` for every remaining
/// pid first (IF PROCESS EXISTS on a huge process list: the
/// stop hotkey otherwise appeared dead until the scan
/// finished). The names collected so far travel with any
/// failure already noted; the caller checks the stop flag
/// and reports no verdict for the abandoned scan.
#[cfg(target_os = "linux")]
pub(super) fn linux_process_enumeration_stoppable(
    is_stopped: &dyn Fn() -> bool,
) -> LinuxProcessEnumeration {
    linux_process_enumeration_in_stoppable(std::path::Path::new("/proc"), is_stopped)
}

/// `/proc/<pid>/comm` names under `root` — the closest Linux
/// analogue of an exe basename with no extension. Entries that
/// vanish mid-scan are skipped silently (their `comm` read reports
/// not-found); any other read failure is recorded in
/// [`LinuxProcessEnumeration::failure`] while the names already
/// collected are kept, so a match found before a partway failure
/// still counts. `comm` is kernel-truncated to 15 bytes, so a
/// long-named binary (`verylongprocessname123`) used to appear —
/// and only match — as its 15-byte prefix; when the
/// `/proc/<pid>/exe` basename proves the truncation (comm is
/// exactly its first 15 bytes) the full basename is reported
/// instead. The prefix proof keeps interpreter/script semantics
/// intact: a process whose comm was set independently (script
/// name, `prctl` rename) still reports comm unless it is precisely
/// a truncated exe name.
#[cfg(target_os = "linux")]
fn linux_process_enumeration_in(root: &std::path::Path) -> LinuxProcessEnumeration {
    linux_process_enumeration_in_stoppable(root, &|| false)
}

#[cfg(target_os = "linux")]
fn linux_process_enumeration_in_stoppable(
    root: &std::path::Path,
    is_stopped: &dyn Fn() -> bool,
) -> LinuxProcessEnumeration {
    let mut failure: Option<String> = None;
    let mut note_failure = |detail: String| {
        if failure.is_none() {
            failure = Some(detail);
        }
    };
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(e) => {
            return LinuxProcessEnumeration {
                names: Vec::new(),
                failure: Some(format!("reading {} failed: {e}", root.display())),
            };
        }
    };
    let mut names = Vec::new();
    for entry in entries {
        // Stop landed during the scan: abandon it (see
        // `linux_process_enumeration_stoppable`) instead of
        // reading the rest of the process list.
        if is_stopped() {
            return LinuxProcessEnumeration { names, failure };
        }
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                note_failure(format!(
                    "reading an entry in {} failed: {e}",
                    root.display()
                ));
                continue;
            }
        };
        let pid = entry.file_name();
        let pid = pid.to_string_lossy();
        if pid.is_empty() || !pid.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let comm = match std::fs::read(root.join(&*pid).join("comm")) {
            Ok(comm) => comm,
            // Vanished between listing and reading: a normal race,
            // not an incomplete scan.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                note_failure(format!("reading {}/{pid}/comm failed: {e}", root.display()));
                continue;
            }
        };
        // A zombie/dead process has exited — only its exit status
        // lingers until the parent reaps it, but `comm` stays
        // readable, so without this check `WAIT FOR PROCESS ...
        // disappear` hangs until the parent wait()s (never, for a
        // long-running parent that doesn't reap). An unreadable
        // stat keeps the process: dropping a live one on a
        // transient read failure is the worse error.
        if let Ok(stat) = std::fs::read(root.join(&*pid).join("stat")) {
            if linux_process_state_is_dead(&stat) {
                continue;
            }
        }
        let exe = std::fs::read_link(root.join(&*pid).join("exe")).ok();
        if let Some(name) = linux_process_name(&comm, exe.as_deref()) {
            names.push(name);
        }
    }
    if failure.is_none() && !is_stopped() {
        // A `hidepid` mount can hide other users' pid directories
        // from the listing itself, leaving no read error to record
        // above; the mount options are the only evidence the scan
        // is incomplete.
        if let Ok(mounts) = std::fs::read_to_string(root.join("mounts")) {
            let (euid, groups) = linux_euid_and_groups();
            failure = linux_proc_hidepid_restriction(&mounts, root, euid, &groups);
        }
    }
    LinuxProcessEnumeration { names, failure }
}

/// Effective uid plus effective/supplementary gids, for the
/// `hidepid` gid-exception check.
#[cfg(target_os = "linux")]
fn linux_euid_and_groups() -> (u32, Vec<u32>) {
    // SAFETY: geteuid/getegid/getgroups have no preconditions; the
    // getgroups buffer is sized from a first sizing call and only
    // the returned count is read back.
    unsafe {
        let euid = libc::geteuid();
        let mut groups = vec![libc::getegid()];
        let count = libc::getgroups(0, std::ptr::null_mut());
        if count > 0 {
            let mut buf = vec![0 as libc::gid_t; count as usize];
            let filled = libc::getgroups(count, buf.as_mut_ptr());
            if filled > 0 {
                groups.extend_from_slice(&buf[..filled as usize]);
            }
        }
        (euid, groups)
    }
}

/// Detail text when the proc mount at `root` restricts process
/// visibility for this user: a `hidepid` value above 0 hides other
/// users' processes (from access, and at 2+ from the listing too),
/// unless the caller is root or in the mount's `gid` exception
/// group. Pure over the mounts text so it is testable without a
/// restricted mount. `None` when visibility is unrestricted or no
/// proc mount at `root` is listed.
#[cfg(target_os = "linux")]
fn linux_proc_hidepid_restriction(
    mounts: &str,
    root: &std::path::Path,
    euid: u32,
    groups: &[u32],
) -> Option<String> {
    if euid == 0 {
        return None;
    }
    let root = root.to_string_lossy();
    for line in mounts.lines() {
        let mut fields = line.split_whitespace();
        let (_source, mountpoint, fstype, options) = (
            fields.next()?,
            fields.next()?,
            fields.next()?,
            fields.next()?,
        );
        if fstype != "proc" || mountpoint != root {
            continue;
        }
        let mut hidepid: Option<&str> = None;
        let mut gid_exception: Option<u32> = None;
        for option in options.split(',') {
            if let Some(value) = option.strip_prefix("hidepid=") {
                hidepid = Some(value);
            } else if let Some(value) = option.strip_prefix("gid=") {
                gid_exception = value.parse().ok();
            }
        }
        let hidepid = hidepid?;
        if matches!(hidepid, "0" | "off") {
            return None;
        }
        if gid_exception.is_some_and(|gid| groups.contains(&gid)) {
            return None;
        }
        return Some(format!(
            "{} is mounted with hidepid={hidepid}, so other users' \
             processes are hidden from this scan",
            root
        ));
    }
    None
}

/// Command-error text for a failed `/proc` scan during a lookup of
/// `searched`: the scan detail alone does not say which process
/// was being checked, and the failure must read as neither a plain
/// "process not found" nor an invalid pattern — IF PROCESS EXISTS
/// reports only the checked matcher's `None` as an invalid regular
/// expression, so a scan failure has to travel as this throw
/// instead of collapsing into that `None`.
#[cfg(target_os = "linux")]
pub(super) fn linux_process_enumeration_failure(searched: Option<&str>, detail: &str) -> String {
    match searched {
        Some(name) => format!(
            "could not check whether process {name:?} exists: the process \
             list could not be enumerated ({detail}) — this is not a \
             \"process not found\" result"
        ),
        None => format!(
            "the process list could not be enumerated ({detail}) — this \
             is not a \"process not found\" result"
        ),
    }
}

/// Warn-once `(key, message)` for the edit-dialog process-picker
/// list when the `/proc` scan fails or is partial: the names that
/// could be read plus this warning instead of a silently empty or
/// incomplete list that looks like the whole machine.
#[cfg(target_os = "linux")]
pub(super) fn linux_process_list_enumeration_failure(detail: &str) -> (&'static str, String) {
    (
        "linux-process-list-unavailable",
        format!(
            "the process list is unavailable ({detail}) — process-picker \
             lists may be incomplete, so type the process name by hand"
        ),
    )
}

/// Dedup key for the IF/WAIT FOR PROCESS partial-scan warning
/// (see [`linux_process_match_partial_enumeration_warning`]).
#[cfg(target_os = "linux")]
pub(super) const LINUX_PROCESS_PARTIAL_ENUMERATION_KEY: &str = "linux-process-partial-enumeration";

/// Every warn-once key for a failed `/proc` enumeration
/// (picker list and playback partial match): they scan the
/// same process list, so a clean scan on either surface ends
/// the failure episode for both. Re-arming only the surface's
/// own key left the other latched — a clean picker scan after
/// a playback failure meant the next playback failure stayed
/// silent (and vice versa).
#[cfg(target_os = "linux")]
pub(super) const LINUX_PROCESS_ENUMERATION_WARNING_KEYS: [&str; 2] = [
    "linux-process-list-unavailable",
    LINUX_PROCESS_PARTIAL_ENUMERATION_KEY,
];

/// Warn-once `(key, message)` for a process match collected
/// before the `/proc` scan failed partway: the match proves
/// existence, but the rest of the process list was never seen,
/// so acting on it must not be silent.
#[cfg(target_os = "linux")]
pub(super) fn linux_process_match_partial_enumeration_warning(
    searched: &str,
    detail: &str,
) -> (&'static str, String) {
    (
        LINUX_PROCESS_PARTIAL_ENUMERATION_KEY,
        format!(
            "process {searched:?} matched a process already found, but \
             scanning the process list failed partway ({detail}) — \
             the rest of the process list was not seen"
        ),
    )
}

/// A clean scan ends the failure episode: re-arm the
/// partial-scan warning on both surfaces (the headless/Test
/// stderr dedup and, via `rearm`, the GUI host gate), so a
/// later partway failure warns again instead of staying
/// suppressed for the host/process lifetime. Repeats without
/// an intervening clean scan (WAIT polls) still warn once.
#[cfg(target_os = "linux")]
fn linux_rearm_process_partial_enumeration_warning(
    rearm: super::windows_pure::PartialEnumerationRearm<'_>,
) {
    super::windows_pure::rearm_partial_enumeration_warning(
        LINUX_PROCESS_PARTIAL_ENUMERATION_KEY,
        rearm,
    );
}

/// Unchecked lookup (WAIT FOR PROCESS polls this) over one scan: a
/// match collected before a partway failure still counts, with a
/// warn-once naming the searched process; no match plus a
/// failure panics naming it instead of reporting a not-found
/// the scan cannot support.
#[cfg(target_os = "linux")]
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn linux_process_exists_from(
    enumeration: LinuxProcessEnumeration,
    searched: &str,
    treat_as_regex: bool,
    warn: Option<&dyn Fn(&str, String)>,
    rearm: super::windows_pure::PartialEnumerationRearm<'_>,
) -> bool {
    linux_process_exists_from_stoppable(enumeration, searched, treat_as_regex, warn, rearm, &|| {
        false
    })
}

/// Stoppable form of [`linux_process_exists_from`]: a stop
/// landing during the `/proc` scan or the candidate scan
/// abandons the WAIT FOR PROCESS poll with `false` and no
/// verdict — the scan-failure panic, the partway-match
/// warning and the clean-scan re-arm are all suppressed for
/// the abort the user asked for. The poll loop re-checks
/// the stop flag and ends the wait.
#[cfg(target_os = "linux")]
pub(super) fn linux_process_exists_from_stoppable(
    enumeration: LinuxProcessEnumeration,
    searched: &str,
    treat_as_regex: bool,
    warn: Option<&dyn Fn(&str, String)>,
    rearm: super::windows_pure::PartialEnumerationRearm<'_>,
    is_stopped: &dyn Fn() -> bool,
) -> bool {
    if is_stopped() {
        return false;
    }
    let LinuxProcessEnumeration { names, failure } = enumeration;
    if failure.is_none() {
        linux_rearm_process_partial_enumeration_warning(rearm);
    }
    if let Some(detail) = &failure {
        if names.is_empty() {
            panic!(
                "{}",
                linux_process_enumeration_failure(Some(searched), detail)
            );
        }
    }
    let found = crate::backends::process_match::process_name_matches_warned_stoppable(
        &names,
        searched,
        treat_as_regex,
        warn,
        is_stopped,
    );
    if is_stopped() {
        return false;
    }
    match (found, failure) {
        (true, Some(detail)) => {
            let (key, msg) = linux_process_match_partial_enumeration_warning(searched, &detail);
            super::windows_pure::warn_partial_enumeration(warn, key, msg);
            true
        }
        (false, Some(detail)) => {
            panic!(
                "{}",
                linux_process_enumeration_failure(Some(searched), &detail)
            )
        }
        (found, None) => found,
    }
}

/// Test-button checked lookup over one scan: `None` is
/// could-not-determine — an invalid pattern, or a failed/partial
/// scan with no match — distinct from a clean not-found
/// `Some(false)` and from a match collected before a partway
/// failure, `Some(true)` with a warn-once naming the process.
/// The Test surface passes no GUI sink (the warning keeps the
/// deduplicated stderr log) but still passes `rearm`, so a
/// clean Test scan re-arms the GUI gate too and neither surface
/// leaves the other's warning latched.
#[cfg(target_os = "linux")]
pub(super) fn linux_process_exists_checked_from(
    enumeration: LinuxProcessEnumeration,
    searched: &str,
    treat_as_regex: bool,
    warn: Option<&dyn Fn(&str, String)>,
    rearm: super::windows_pure::PartialEnumerationRearm<'_>,
) -> Option<bool> {
    let LinuxProcessEnumeration { names, failure } = enumeration;
    if failure.is_none() {
        linux_rearm_process_partial_enumeration_warning(rearm);
    }
    if failure.is_some() && names.is_empty() {
        return None;
    }
    match crate::backends::process_match::process_name_matches_checked_warned(
        &names,
        searched,
        treat_as_regex,
        warn,
    ) {
        Some(true) => {
            if let Some(detail) = &failure {
                let (key, msg) = linux_process_match_partial_enumeration_warning(searched, detail);
                super::windows_pure::warn_partial_enumeration(warn, key, msg);
            }
            Some(true)
        }
        Some(false) if failure.is_some() => None,
        result => result,
    }
}

/// IF PROCESS EXISTS playback lookup over one scan: `None` means
/// an unevaluatable pattern only. A failed/partial scan with no
/// match panics naming the searched process, so the playback
/// error reports the real cause instead of blaming the pattern,
/// and never as a silent not-found. A match collected before a
/// partway failure is `Some(true)` with a warn-once naming the
/// process. Production playback goes through the stoppable
/// form below; this plain form remains the test seam.
#[cfg(target_os = "linux")]
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn linux_process_exists_checked_playback_from(
    enumeration: LinuxProcessEnumeration,
    searched: &str,
    treat_as_regex: bool,
    warn: Option<&dyn Fn(&str, String)>,
    rearm: super::windows_pure::PartialEnumerationRearm<'_>,
) -> Option<bool> {
    linux_process_exists_checked_playback_from_stoppable(
        enumeration,
        searched,
        treat_as_regex,
        warn,
        rearm,
        &|| false,
    )
}

/// Stoppable form of [`linux_process_exists_checked_playback_from`]:
/// a stop landing during the `/proc` scan or the candidate
/// scan abandons the check with `Some(false)` and no verdict
/// — the scan-failure panic, the partway-match warning and
/// the clean-scan re-arm are all suppressed for the abort
/// the user asked for (an abandoned scan proves nothing
/// about recovery, so it must not re-arm either). The
/// command layer re-checks the stop flag and applies no
/// branch jump.
#[cfg(target_os = "linux")]
pub(super) fn linux_process_exists_checked_playback_from_stoppable(
    enumeration: LinuxProcessEnumeration,
    searched: &str,
    treat_as_regex: bool,
    warn: Option<&dyn Fn(&str, String)>,
    rearm: super::windows_pure::PartialEnumerationRearm<'_>,
    is_stopped: &dyn Fn() -> bool,
) -> Option<bool> {
    if is_stopped() {
        return Some(false);
    }
    let LinuxProcessEnumeration { names, failure } = enumeration;
    if failure.is_none() {
        linux_rearm_process_partial_enumeration_warning(rearm);
    }
    if let Some(detail) = &failure {
        if names.is_empty() {
            panic!(
                "{}",
                linux_process_enumeration_failure(Some(searched), detail)
            );
        }
    }
    let result = crate::backends::process_match::process_name_matches_checked_warned_stoppable(
        &names,
        searched,
        treat_as_regex,
        warn,
        is_stopped,
    );
    if is_stopped() {
        return Some(false);
    }
    match result {
        Some(true) => {
            if let Some(detail) = &failure {
                let (key, msg) = linux_process_match_partial_enumeration_warning(searched, detail);
                super::windows_pure::warn_partial_enumeration(warn, key, msg);
            }
            Some(true)
        }
        Some(false) => {
            if let Some(detail) = &failure {
                panic!(
                    "{}",
                    linux_process_enumeration_failure(Some(searched), detail)
                );
            }
            Some(false)
        }
        result => result,
    }
}

/// One process name from its raw `comm` bytes (newline-terminated,
/// possibly truncated mid-UTF-8 at 15 bytes) and optional exe path.
/// See [`linux_process_enumeration_in`] for the truncation-proof rule.
#[cfg(target_os = "linux")]
fn linux_process_name(comm: &[u8], exe: Option<&std::path::Path>) -> Option<String> {
    // `/proc/<pid>/comm` is the exact name plus ONE trailing newline.
    // Strip only that newline: spaces (or a trailing newline) inside
    // the name itself are part of the name — trimming made
    // `IF PROCESS EXISTS "my app "` miss its process.
    let comm = comm.strip_suffix(b"\n").unwrap_or(comm);
    if comm.is_empty() {
        return None;
    }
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
    Some(String::from_utf8_lossy(comm).into_owned())
}

/// True when `/proc/<pid>/stat` reports an exited process: state `Z`
/// (zombie) or `X`/`x` (dead). The state field follows the LAST `)` —
/// the parenthesised comm before it may contain spaces and parens.
/// Unparseable input is not dead (keep the process; see caller).
#[cfg(target_os = "linux")]
fn linux_process_state_is_dead(stat: &[u8]) -> bool {
    let Some(close) = stat.iter().rposition(|b| *b == b')') else {
        return false;
    };
    let rest = &stat[close + 1..];
    let rest = rest.strip_prefix(b" ").unwrap_or(rest);
    matches!(rest.first(), Some(b'Z' | b'X' | b'x'))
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

    /// `ShowMessage(text) => Console.WriteLine(text)`. The text
    /// is macro-authored message content, printed verbatim by
    /// design (stdout parity, like the GUI dialog) — unlike
    /// warning lines, which bound/escape untrusted subjects.
    fn show_message(&self, text: &str) {
        // `Console.WriteLine` -> stdout, not stderr.
        crate::out_line!("{text}");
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
        if message_needs_stderr_echo(terminal_stdin(), std::io::stdout().is_terminal()) {
            crate::err_line!("{text}");
        }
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

    /// `PromptForm` Integer mode — on a terminal read lines until
    /// a valid count (0..=100000, like the specified
    /// `NumericUpDown`); empty / EOF / non-TTY keeps
    /// `default_value`, an invalid count re-prompts.
    fn prompt_int(&self, text: &str, default_value: i32) -> i32 {
        if !terminal_stdin() {
            return default_value;
        }
        let stdin = std::io::stdin();
        let mut lock = stdin.lock();
        prompt_int_from(&mut lock, text, default_value)
    }

    /// `RunOnUiThread(action) => action()` — there is no UI thread.
    fn run_on_ui_thread(&self, action: Box<dyn FnOnce() + Send>) {
        action();
    }

    // `pause_playback` / `resume_playback` / `pause_play_wait_for_user`
    // / `resume_play_wait_for_user` stay trait-default no-ops.
    fn pause_playback(&mut self) {}

    /// On a terminal, `PAUSE PLAYBACK` waits for Enter here (the
    /// modal-dialog analogue, like MESSAGE BOX above) and playback
    /// then continues. Without a terminal nobody can answer, so
    /// report unhandled: the engine parks paused and the playback
    /// hotkey (registered on a desktop) resumes it.
    fn pause_playback_handled(&mut self) -> bool {
        if !terminal_stdin() {
            return false;
        }
        let stdin = std::io::stdin();
        let mut lock = stdin.lock();
        pause_until_enter(&mut lock)
    }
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

    /// Regression: `PAUSE PLAYBACK` in a terminal `--play` run hung
    /// silently forever — no prompt, Enter presses went nowhere, and
    /// only the desktop pause hotkey could resume. The terminal host
    /// now blocks on Enter itself and reports the pause satisfied.
    #[test]
    fn pause_until_enter_consumes_a_line_and_reports_handled() {
        let mut input: &[u8] = b"\nrest";
        assert!(pause_until_enter(&mut input));
        assert_eq!(input, b"rest", "exactly one line is consumed");
        // EOF (Ctrl+D) dismisses like a closed dialog, never wedges.
        let mut empty: &[u8] = b"";
        assert!(pause_until_enter(&mut empty));
    }

    #[test]
    fn read_prompt_line_survives_broken_stderr() {
        struct FailingWriter;
        impl Write for FailingWriter {
            fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "closed",
                ))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "closed",
                ))
            }
        }
        let mut input: &[u8] = b"y\n";
        assert_eq!(
            read_prompt_line_to("q? ", &mut input, &mut FailingWriter).as_deref(),
            Some("y"),
            "unwritable prompt must not panic or eat the answer"
        );
    }

    #[test]
    fn message_stderr_echo_only_when_stdout_redirected() {
        // Terminal user, stdout to a log: echo or they dismiss blind.
        assert!(message_needs_stderr_echo(true, false));
        // Both on the terminal: the stdout print is already visible.
        assert!(!message_needs_stderr_echo(true, true));
        // Automation: never blocks, never echoes.
        assert!(!message_needs_stderr_echo(false, false));
        assert!(!message_needs_stderr_echo(false, true));
    }

    #[test]
    fn prompt_int_parsing_and_clamping() {
        assert_eq!(parse_prompt_int("42", 7), Some(42));
        // Explicit 0 is deliberate: zero repeats, skip the loop.
        assert_eq!(parse_prompt_int("0", 7), Some(0));
        // Empty line keeps the default (NumericUpDown keeps Value).
        assert_eq!(parse_prompt_int("", 7), Some(7));
        assert_eq!(parse_prompt_int("   ", 7), Some(7));
        // PromptForm NumericUpDown range 0..=100000.
        assert_eq!(parse_prompt_int("100001", 7), Some(100_000));
        // A typed negative or fraction truncating to 0 must not
        // silently become the deliberate 0 repeats — invalid, so
        // the terminal prompt asks again (GUI/runner reject too).
        for bad in ["-5", "-1", "0.5", "-0.5", "5-"] {
            assert_eq!(parse_prompt_int(bad, 7), None, "input {bad:?}");
        }
        // Same text grammar as the GUI prompt's numeric field:
        // thousands separators, a fractional part (truncated toward
        // zero) and magnitudes past i32 all parse and clamp — a
        // REPEAT count typed the same way must resolve the same in
        // the GUI, the compiled runner and this terminal prompt.
        assert_eq!(parse_prompt_int("1,000", 7), Some(1_000));
        assert_eq!(parse_prompt_int("2.9", 7), Some(2));
        assert_eq!(parse_prompt_int("9999999999", 7), Some(100_000));
        assert_eq!(parse_prompt_int("99999999999999999999", 7), Some(100_000));
        // Past the numeric field's decimal range the text is invalid
        // and the prompt asks again, like the GUI.
        assert_eq!(parse_prompt_int("79228162514264337593543950336", 7), None);
        assert_eq!(parse_prompt_int("abc", 7), None);
        assert_eq!(parse_prompt_int("12x", 7), None);
        assert_eq!(parse_prompt_int("1e3", 7), None);
    }

    #[test]
    fn prompt_int_reprompts_until_valid_count() {
        // Invalid counts ask again instead of becoming 0 repeats;
        // the first valid count wins.
        let mut input: &[u8] = b"-5\n0.5\nabc\n3\n";
        assert_eq!(prompt_int_from(&mut input, "count?", 1), 3);
        // Explicit 0 still means zero repeats.
        let mut input: &[u8] = b"0\n";
        assert_eq!(prompt_int_from(&mut input, "count?", 1), 0);
        // Empty line and EOF (even after an invalid count) keep
        // the default, like a dismissed dialog.
        let mut input: &[u8] = b"\n";
        assert_eq!(prompt_int_from(&mut input, "count?", 1), 1);
        let mut input: &[u8] = b"-5\n";
        assert_eq!(prompt_int_from(&mut input, "count?", 1), 1);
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

    /// Regression: `read_prompt_line` retained the whole stdin line
    /// via `read_line` with no cap, so a huge/hostile line at a
    /// headless prompt (MESSAGE BOX / IF MESSAGE / SET CLIPBOARD /
    /// REPEAT) was held whole in memory before any caller parsing
    /// or clamping. Retained bytes are now capped at 1 MiB and the
    /// remainder of the line is drained, so the next prompt reads
    /// the next line, not the tail of the oversized one.
    #[test]
    fn read_prompt_line_caps_oversized_line_and_drains_remainder() {
        const CAP: usize = 1024 * 1024;
        let mut data = vec![b'x'; 2 * CAP];
        data.extend_from_slice(b"\nnext\n");
        let mut input: &[u8] = &data;
        let line = read_prompt_line("q? ", &mut input).expect("oversized line answers");
        assert_eq!(line.len(), CAP, "retained bytes are capped");
        assert!(line.bytes().all(|b| b == b'x'));
        assert_eq!(
            read_prompt_line("q? ", &mut input).as_deref(),
            Some("next"),
            "remainder of the oversized line is drained, not re-read"
        );
        // A CRLF ending just inside the cap still strips the CR.
        let mut data = vec![b'x'; CAP - 1];
        data.extend_from_slice(b"\r\ny\n");
        let mut input: &[u8] = &data;
        let line = read_prompt_line("q? ", &mut input).expect("line answers");
        assert_eq!(line.len(), CAP - 1);
        assert_eq!(read_prompt_line("q? ", &mut input).as_deref(), Some("y"));
        // Truncation landing mid-character drops the partial char
        // instead of failing the whole answer as invalid UTF-8.
        let mut data = "€".repeat(CAP).into_bytes();
        data.extend_from_slice(b"\nz\n");
        let mut input: &[u8] = &data;
        let line = read_prompt_line("q? ", &mut input).expect("line answers");
        assert!(line.len() <= CAP && line.chars().all(|c| c == '€'));
        assert_eq!(read_prompt_line("q? ", &mut input).as_deref(), Some("z"));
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
        // Never blocked anything, so the release is a confirmed
        // no-op — cleanup must not retain a phantom block.
        assert!(host.block_input(false));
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
        // comm is the exact process name: leading/trailing spaces are
        // part of it (exe basename / prctl name), not padding to trim.
        // Trimming made `IF PROCESS EXISTS "my app "` miss and dropped
        // an all-spaces name from the scan entirely.
        assert_eq!(
            linux_process_name(b"my app \n", None).as_deref(),
            Some("my app ")
        );
        assert_eq!(linux_process_name(b"  \n", None).as_deref(), Some("  "));
    }

    /// Fake proc root for the enumeration tests: unique per test
    /// (tests run in parallel), removed on drop.
    #[cfg(target_os = "linux")]
    struct FakeProcRoot(std::path::PathBuf);

    #[cfg(target_os = "linux")]
    impl FakeProcRoot {
        fn new(tag: &str) -> Self {
            let root = std::env::temp_dir().join(format!(
                "openrecorder-fake-proc-{tag}-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&root).unwrap();
            Self(root)
        }

        fn add_process(&self, pid: &str, comm: &str) {
            let dir = self.0.join(pid);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("comm"), format!("{comm}\n")).unwrap();
        }
    }

    #[cfg(target_os = "linux")]
    impl Drop for FakeProcRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Panic message of a lookup that must throw, for asserting it
    /// names the searched process and the scan failure.
    #[cfg(target_os = "linux")]
    fn linux_lookup_panic_message(run: impl FnOnce()) -> String {
        let payload = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run))
            .expect_err("lookup must panic on a failed scan");
        payload
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
            .unwrap_or_default()
    }

    /// Regression: an unreadable/missing `/proc` used to scan as an
    /// empty list, so every lookup read as a plain not-found (and
    /// the picker as a machine with no processes). The failure is
    /// now distinct on every surface: playback lookups throw
    /// naming the searched process, the Test-button variant is
    /// could-not-determine, and neither reads as an invalid
    /// pattern.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_missing_proc_is_enumeration_failure_not_not_found() {
        let root = FakeProcRoot::new("missing");
        let missing = root.0.join("no-such-proc");
        let enumeration = linux_process_enumeration_in(&missing);
        assert!(enumeration.names.is_empty());
        let detail = enumeration.failure.clone().expect("scan failure recorded");
        assert!(detail.contains("no-such-proc"), "{detail}");

        // Test-button variant: could-not-determine, not Some(false).
        assert_eq!(
            linux_process_exists_checked_from(
                linux_process_enumeration_in(&missing),
                "sleep",
                false,
                None,
                None
            ),
            None
        );
        // Playback checked variant: throws naming the process; the
        // `None` invalid-pattern signal is not used for this.
        let msg = linux_lookup_panic_message(|| {
            let _ = linux_process_exists_checked_playback_from(
                linux_process_enumeration_in(&missing),
                "sleep",
                false,
                None,
                None,
            );
        });
        assert!(msg.contains("\"sleep\""), "{msg}");
        assert!(msg.contains("could not be enumerated"), "{msg}");
        assert!(msg.contains("not a \"process not found\""), "{msg}");
        assert!(!msg.contains("regular expression"), "{msg}");
        // Unchecked lookup (WAIT FOR PROCESS): same throw.
        let msg = linux_lookup_panic_message(|| {
            let _ = linux_process_exists_from(
                linux_process_enumeration_in(&missing),
                "sleep",
                false,
                None,
                None,
            );
        });
        assert!(msg.contains("\"sleep\""), "{msg}");
        // Picker warning: own key, names the failure, says the
        // list may be incomplete instead of silently empty.
        let (key, msg) = linux_process_list_enumeration_failure(&detail);
        assert_eq!(key, "linux-process-list-unavailable");
        assert!(msg.contains("no-such-proc"), "{msg}");
        assert!(msg.contains("may be incomplete"), "{msg}");
    }

    /// A partway failure (one process's `comm` unreadable, as
    /// restricted visibility causes for other users' processes)
    /// keeps the names already collected: a match among them still
    /// counts, a no-match is could-not-determine / a throw rather
    /// than a trusted not-found, and an invalid pattern stays the
    /// pattern error. A pid that merely vanished mid-scan (no
    /// `comm`) is a normal race and records no failure.
    /// A stop landing during the `/proc` scan must abandon it
    /// instead of reading every remaining pid first (IF
    /// PROCESS EXISTS on a huge process list: the command's
    /// entry check cannot help once the scan has started).
    /// The abandoned scan reports no verdict through the
    /// checked-playback helper — in particular no scan-failure
    /// panic when a partway failure was already noted.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_proc_scan_abandons_on_stop() {
        let root = FakeProcRoot::new("stop-scan");
        for pid in 100..116 {
            root.add_process(&pid.to_string(), &format!("proc{pid}"));
        }
        // Unstopped, the whole list is collected.
        assert_eq!(linux_process_enumeration_in(&root.0).names.len(), 16);
        // Stop flips after the first poll: the scan abandons
        // before collecting the rest, whatever order
        // `read_dir` yields the entries in.
        let polls = std::cell::Cell::new(0usize);
        let stopped_mid_scan = || {
            polls.set(polls.get() + 1);
            polls.get() > 1
        };
        let enumeration = linux_process_enumeration_in_stoppable(&root.0, &stopped_mid_scan);
        assert!(
            enumeration.names.len() < 16,
            "stop during the /proc scan must abandon it: {:?}",
            enumeration.names
        );
        // Already stopped: nothing is read.
        let enumeration = linux_process_enumeration_in_stoppable(&root.0, &|| true);
        assert!(enumeration.names.is_empty());
        // The checked-playback helper over an abandoned scan
        // (partway failure noted, no match collected) returns
        // no verdict instead of panicking with the scan
        // failure for the abort the user asked for.
        let abandoned = LinuxProcessEnumeration {
            names: Vec::new(),
            failure: Some("reading /proc/222/comm failed: denied".to_string()),
        };
        assert_eq!(
            linux_process_exists_checked_playback_from_stoppable(
                abandoned,
                "alpha",
                false,
                None,
                None,
                &|| true,
            ),
            Some(false)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_partial_proc_scan_keeps_matches_and_flags_no_match() {
        let root = FakeProcRoot::new("partial");
        root.add_process("111", "alpha");
        // Unreadable comm: a directory where the file belongs
        // (permission bits would not refuse the test runner).
        std::fs::create_dir_all(root.0.join("222").join("comm")).unwrap();
        // Vanished mid-scan: pid directory without comm.
        std::fs::create_dir_all(root.0.join("333")).unwrap();
        // Non-pid entries are not processes.
        std::fs::write(root.0.join("uptime"), "1.0 2.0\n").unwrap();

        let enumeration = linux_process_enumeration_in(&root.0);
        assert_eq!(enumeration.names, ["alpha"]);
        let detail = enumeration.failure.expect("partial failure recorded");
        assert!(detail.contains("222/comm"), "{detail}");

        // Match collected before the failure still counts.
        assert!(linux_process_exists_from(
            linux_process_enumeration_in(&root.0),
            "alpha",
            false,
            None,
            None
        ));
        assert_eq!(
            linux_process_exists_checked_playback_from(
                linux_process_enumeration_in(&root.0),
                "alpha",
                false,
                None,
                None
            ),
            Some(true)
        );
        // No match on a partial scan: not a trusted not-found.
        assert_eq!(
            linux_process_exists_checked_from(
                linux_process_enumeration_in(&root.0),
                "beta",
                false,
                None,
                None
            ),
            None
        );
        let msg = linux_lookup_panic_message(|| {
            let _ = linux_process_exists_checked_playback_from(
                linux_process_enumeration_in(&root.0),
                "beta",
                false,
                None,
                None,
            );
        });
        assert!(msg.contains("\"beta\""), "{msg}");
        // Invalid pattern on a partial scan stays the pattern
        // error (`None`), not the enumeration throw.
        assert_eq!(
            linux_process_exists_checked_playback_from(
                linux_process_enumeration_in(&root.0),
                "([",
                true,
                None,
                None
            ),
            None
        );

        // Clean scan (vanished pid only): no failure, plain
        // not-found and invalid-pattern answers unchanged.
        let clean = FakeProcRoot::new("clean");
        clean.add_process("111", "alpha");
        std::fs::create_dir_all(clean.0.join("333")).unwrap();
        let enumeration = linux_process_enumeration_in(&clean.0);
        assert_eq!(enumeration.names, ["alpha"]);
        assert_eq!(enumeration.failure, None);
        assert_eq!(
            linux_process_exists_checked_playback_from(
                linux_process_enumeration_in(&clean.0),
                "beta",
                false,
                None,
                None
            ),
            Some(false)
        );
        assert_eq!(
            linux_process_exists_checked_playback_from(
                linux_process_enumeration_in(&clean.0),
                "([",
                true,
                None,
                None
            ),
            None
        );
    }

    /// A match collected before a partway `/proc` failure still
    /// counts, but acting on it must not be silent: the rest of
    /// the process list was never seen. Every lookup shape warns
    /// once naming the searched process (GUI sink here; the
    /// headless/Test shapes share the stderr dedup), repeats
    /// without an intervening clean scan stay deduplicated, and
    /// a clean scan re-arms so the next partial failure warns
    /// again as a new occurrence.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_partial_proc_match_warns_once_and_rearms_after_clean_scan() {
        use crate::host::{WarningClaim, WarningGate};
        let partial = || LinuxProcessEnumeration {
            names: vec!["alpha".to_string()],
            failure: Some("reading /proc/222/comm failed: Permission denied".to_string()),
        };
        let clean = || LinuxProcessEnumeration {
            names: vec!["alpha".to_string()],
            failure: None,
        };
        let gate = std::cell::RefCell::new(WarningGate::default());
        let claims = std::cell::RefCell::new(Vec::new());
        let messages = std::cell::RefCell::new(Vec::new());
        let sink = |key: &str, msg: String| {
            claims.borrow_mut().push(gate.borrow_mut().claim(key, &msg));
            messages.borrow_mut().push((key.to_string(), msg));
        };
        let rearm = |key: &str| gate.borrow_mut().forget_key(key);

        // WAIT shape: match counts, warning claimed once.
        assert!(linux_process_exists_from(
            partial(),
            "alpha",
            false,
            Some(&sink),
            Some(&rearm)
        ));
        // IF playback shape, same episode: duplicate, no re-warn.
        assert_eq!(
            linux_process_exists_checked_playback_from(
                partial(),
                "alpha",
                false,
                Some(&sink),
                Some(&rearm)
            ),
            Some(true)
        );
        assert_eq!(
            *claims.borrow(),
            vec![
                WarningClaim::Show { occurrence: 1 },
                WarningClaim::Duplicate,
            ]
        );
        let (key, msg) = messages.borrow()[0].clone();
        assert_eq!(key, "linux-process-partial-enumeration");
        assert!(msg.contains("\"alpha\""), "{msg}");
        assert!(msg.contains("/proc/222/comm"), "{msg}");
        assert!(msg.contains("not seen"), "{msg}");

        // A clean scan ends the episode; the next partial
        // failure warns again. The clean scan here goes through
        // the Test shape (no GUI sink, re-arm only), so neither
        // surface leaves the other's warning latched.
        assert_eq!(
            linux_process_exists_checked_from(clean(), "alpha", false, None, Some(&rearm)),
            Some(true)
        );
        assert!(linux_process_exists_from(
            partial(),
            "alpha",
            false,
            Some(&sink),
            Some(&rearm)
        ));
        assert_eq!(
            claims.borrow().last(),
            Some(&WarningClaim::Show { occurrence: 2 })
        );

        // The Test shape's own partial match is `Some(true)`,
        // not could-not-determine, and a different searched
        // process is its own warning identity.
        assert_eq!(
            linux_process_exists_checked_from(partial(), "alpha", false, Some(&sink), Some(&rearm)),
            Some(true)
        );
        assert_eq!(claims.borrow().last(), Some(&WarningClaim::Duplicate));
        let partial_beta = LinuxProcessEnumeration {
            names: vec!["beta".to_string()],
            failure: Some("reading /proc/222/comm failed: Permission denied".to_string()),
        };
        assert!(linux_process_exists_from(
            partial_beta,
            "beta",
            false,
            Some(&sink),
            Some(&rearm)
        ));
        assert_eq!(
            claims.borrow().last(),
            Some(&WarningClaim::Show { occurrence: 1 })
        );
        assert!(messages.borrow().last().unwrap().1.contains("\"beta\""));
    }

    /// `hidepid` hides other users' processes with no read error
    /// to record (at 2+ they leave the listing entirely), so the
    /// mount options decide whether the scan is complete — except
    /// for root and the mount's gid exception group.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_hidepid_mount_restricts_enumeration() {
        let root = std::path::Path::new("/proc");
        let mounts = "proc /proc proc rw,nosuid,nodev,noexec,relatime,hidepid=2,gid=1001 0 0\n";
        let detail = linux_proc_hidepid_restriction(mounts, root, 1000, &[1000])
            .expect("hidepid=2 restricts a non-member user");
        assert!(detail.contains("hidepid=2"), "{detail}");
        // Root and gid-exception members see every process.
        assert_eq!(linux_proc_hidepid_restriction(mounts, root, 0, &[0]), None);
        assert_eq!(
            linux_proc_hidepid_restriction(mounts, root, 1000, &[1000, 1001]),
            None
        );
        // hidepid off/0 and other mounts do not restrict.
        for mounts in [
            "proc /proc proc rw,relatime 0 0\n",
            "proc /proc proc rw,hidepid=0 0 0\n",
            "proc /proc proc rw,hidepid=off 0 0\n",
            "proc /proc/sys proc rw,hidepid=2 0 0\n",
            "sysfs /sys sysfs rw,hidepid=2 0 0\n",
        ] {
            assert_eq!(
                linux_proc_hidepid_restriction(mounts, root, 1000, &[1000]),
                None,
                "{mounts}"
            );
        }
        // hidepid=1 (access hidden, listing kept) restricts too;
        // the unreadable comm reads usually record it first.
        let mounts = "proc /proc proc rw,hidepid=1 0 0\n";
        assert!(linux_proc_hidepid_restriction(mounts, root, 1000, &[1000]).is_some());
    }

    /// A zombie has exited — only its exit status lingers until the
    /// parent reaps it. Counting it as existing makes
    /// `WAIT FOR PROCESS ... disappear` hang (timeout 0) whenever the
    /// parent is a long-running app that never wait()s.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_process_state_dead_only_for_zombie_and_dead() {
        // comm in parens may itself contain spaces and parens; the
        // state field follows the LAST ')'.
        assert!(linux_process_state_is_dead(
            b"35436 (python3) Z 35432 35432 0"
        ));
        assert!(linux_process_state_is_dead(b"12 (a) b) X 1 2 3"));
        assert!(!linux_process_state_is_dead(b"12 (sleep) S 1 2 3"));
        assert!(!linux_process_state_is_dead(b"12 (weird ) name) R 1"));
        assert!(!linux_process_state_is_dead(b"garbage"));
        assert!(!linux_process_state_is_dead(b""));
    }

    /// OPEN FILE launches a program the way the shell does: playback
    /// continues at once and the launched program keeps running (it
    /// must not be waited on, let alone killed, by the launcher).
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_open_file_does_not_block_on_or_kill_the_program() {
        use std::os::unix::fs::PermissionsExt;
        let dir =
            std::env::temp_dir().join(format!("openrecorder-open-file-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let pid_file = dir.join("pid");
        let script = dir.join("long-running.sh");
        std::fs::write(
            &script,
            format!("#!/bin/sh\necho $$ > {}\nsleep 30\n", pid_file.display()),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let host = HeadlessHost::new_without_backend_warning();
        let started = std::time::Instant::now();
        host.open_file(script.to_str().unwrap(), "", false);
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "open_file blocked playback for {elapsed:?}"
        );
        // The program is still alive after open_file returns.
        let mut pid = String::new();
        for _ in 0..100 {
            if let Ok(s) = std::fs::read_to_string(&pid_file) {
                if !s.trim().is_empty() {
                    pid = s.trim().to_string();
                    break;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(!pid.is_empty(), "launched program never started");
        assert!(
            std::path::Path::new(&format!("/proc/{pid}")).exists(),
            "launched program (pid {pid}) was killed by the launcher"
        );
        let _ = std::process::Command::new("kill").arg(&pid).status();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression: a launched program (and the `xdg-open`
    /// launcher, whose app inherits its session/fds) used to stay
    /// in the recorder's session with the recorder's stdio: a
    /// terminal Ctrl-C / SIGHUP aimed at a `--play` run killed the
    /// program the macro had just opened, a program reading stdin
    /// stole the playback prompt's input, and one holding the
    /// recorder's stdout pipe kept `openrecorder --play … | tee`
    /// from seeing EOF until it exited. The launch is detached:
    /// own session, stdio on `/dev/null`, like the other
    /// backends' shell launch.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_open_file_launches_detached_from_recorder_session_and_stdio() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "openrecorder-open-file-detached-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Records pid, session id and the three stdio targets.
        let probe = |out: &std::path::Path| {
            format!(
                "printf '%s\\n%s\\n%s\\n%s\\n%s\\n' \"$$\" \
                 \"$(awk '{{print $6}}' /proc/$$/stat)\" \
                 \"$(readlink /proc/$$/fd/0)\" \"$(readlink /proc/$$/fd/1)\" \
                 \"$(readlink /proc/$$/fd/2)\" > {}",
                out.display()
            )
        };
        let wait_lines = |out: &std::path::Path| -> Vec<String> {
            for _ in 0..100 {
                if let Ok(s) = std::fs::read_to_string(out) {
                    let lines: Vec<String> = s.lines().map(str::to_string).collect();
                    if lines.len() == 5 {
                        return lines;
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            panic!("launched probe never reported to {}", out.display());
        };
        let assert_detached = |lines: &[String], what: &str| {
            assert_eq!(lines[0], lines[1], "{what} is not its own session leader");
            assert_eq!(
                &lines[2..],
                ["/dev/null", "/dev/null", "/dev/null"],
                "{what} inherited the recorder's stdio"
            );
        };

        // Direct program arm.
        let out = dir.join("program");
        let script = dir.join("probe.sh");
        std::fs::write(&script, format!("#!/bin/sh\n{}\n", probe(&out))).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let host = HeadlessHost::new_without_backend_warning();
        host.open_file_checked(script.to_str().unwrap(), "", false)
            .unwrap();
        assert_detached(&wait_lines(&out), "launched program");

        // Launcher arm (`xdg-open` stand-in).
        let out = dir.join("launcher");
        let mut launcher = std::process::Command::new("/bin/sh");
        launcher.args(["-c", &probe(&out)]);
        run_launcher(launcher, std::time::Duration::from_secs(5)).unwrap();
        assert_detached(&wait_lines(&out), "launcher");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// UI Test launch / edit-in-editor: a missing target (or no
    /// associated app) must surface as `Err` from
    /// `open_file_checked`, not silent success — `xdg-open` exits
    /// nonzero for it. Playback keeps unchecked `open_file`.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_open_file_checked_reports_missing_target() {
        let host = HeadlessHost::new_without_backend_warning();
        let missing = std::env::temp_dir().join(format!(
            "openrecorder-no-such-file-{}.txt",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&missing);
        assert!(
            host.open_file_checked(missing.to_str().unwrap(), "", false)
                .is_err(),
            "missing target must not report a successful launch"
        );
    }

    /// Regression: a NUL in the OPEN FILE path or arguments (both
    /// middle fields, so a hand-edited macro round-trips one into
    /// playback) reached the spawn APIs, which reject it with a
    /// bare OS error here and truncate to the prefix at the
    /// Windows shell. The checked launch refuses it up front with
    /// a message naming the field, so playback queues that
    /// warning and Test launch shows it; nothing launches.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_open_file_checked_rejects_nul_in_path_or_arguments() {
        let host = HeadlessHost::new_without_backend_warning();
        let err = host
            .open_file_checked("/bin/true\0evil", "", true)
            .expect_err("NUL path must not launch its prefix");
        assert_eq!(err, "the path contains a NUL character");
        let err = host
            .open_file_checked("/bin/true", "--flag\0evil", false)
            .expect_err("NUL arguments must not launch truncated");
        assert_eq!(err, "the arguments contain a NUL character");
    }

    /// Regression: an empty `OPEN FILE` target (a hand-edited
    /// macro's empty middle field, a whitespace/quoted-empty paste
    /// spelling, or a spelling that expands to nothing) planned
    /// as a direct launch of `""`. Unprivileged that failed at
    /// spawn with a bare OS error, but elevated it spawned
    /// `pkexec` and reported a successful checked launch for a
    /// target that cannot exist — Test launch showed success and
    /// playback queued no warning. The checked launch must
    /// refuse it up front, like a NUL, before any launcher or
    /// elevation prompt.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_open_file_checked_rejects_empty_target() {
        let host = HeadlessHost::new_without_backend_warning();
        for path in ["", "   ", "\"\"", " \"  \" "] {
            for admin in [false, true] {
                let err = host
                    .open_file_checked(path, "--flag", admin)
                    .expect_err("empty target must not launch");
                assert_eq!(err, "the path is empty", "{path:?} admin={admin}");
            }
        }
        // A spelling that only becomes empty after environment
        // expansion is the same unlaunchable target.
        std::env::set_var("OPENRECORDER_EMPTY_TARGET_TEST", "");
        let err = host
            .open_file_checked("$OPENRECORDER_EMPTY_TARGET_TEST", "", true)
            .expect_err("target expanding to empty must not launch");
        std::env::set_var("OPENRECORDER_EMPTY_TARGET_TEST", "   ");
        let err_spaces = host
            .open_file_checked("$OPENRECORDER_EMPTY_TARGET_TEST", "", true)
            .expect_err("target expanding to whitespace must not launch");
        std::env::remove_var("OPENRECORDER_EMPTY_TARGET_TEST");
        assert_eq!(err, "the path is empty");
        assert_eq!(err_spaces, "the path is empty");
    }

    /// Regression: an empty `OPEN WEBSITE` target reached
    /// `xdg-open` as `""` and failed as a generic launcher exit,
    /// indistinguishable from a missing handler; a spelling
    /// expanding to nothing did the same. Refuse it up front
    /// with a message naming the problem, like `OPEN FILE`.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_open_url_checked_rejects_empty_target() {
        let host = HeadlessHost::new_without_backend_warning();
        for url in ["", "   ", "\"\""] {
            let err = host
                .open_url_checked(url)
                .expect_err("empty address must not launch");
            assert_eq!(err, "the address is empty", "{url:?}");
        }
        std::env::set_var("OPENRECORDER_EMPTY_ADDRESS_TEST", "");
        let err = host
            .open_url_checked("$OPENRECORDER_EMPTY_ADDRESS_TEST")
            .expect_err("address expanding to empty must not launch");
        std::env::remove_var("OPENRECORDER_EMPTY_ADDRESS_TEST");
        assert_eq!(err, "the address is empty");
    }

    /// Regression: an executable script without a shebang fails
    /// direct exec with ENOEXEC; the old fallback handed it to
    /// `xdg-open` and silently dropped the macro's arguments. It
    /// must run via `/bin/sh` with the arguments intact, like a
    /// shell launch.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_open_file_enoexec_script_runs_via_sh_with_arguments() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "openrecorder-open-file-enoexec-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("args");
        let script = dir.join("no-shebang");
        // No `#!` line: direct exec is ENOEXEC, /bin/sh runs it.
        std::fs::write(
            &script,
            format!("printf '%s|%s' \"$1\" \"$2\" > {}\n", out.display()),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let host = HeadlessHost::new_without_backend_warning();
        host.open_file_checked(script.to_str().unwrap(), "alpha \"beta gamma\"", false)
            .unwrap();
        let mut got = String::new();
        for _ in 0..100 {
            if let Ok(s) = std::fs::read_to_string(&out) {
                if !s.is_empty() {
                    got = s;
                    break;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(got, "alpha|beta gamma");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression: a program whose spawn fails for a reason
    /// other than ENOEXEC (here a shebang naming a missing
    /// interpreter) fell back to `xdg-open <program>`, which
    /// opened it in an editor / associated app, silently
    /// dropped the macro's arguments, and reported success.
    /// With arguments the failure must surface as `Err` —
    /// `xdg-open` has no way to forward them — so the checked
    /// caller shows an error and playback queues the GUI
    /// warning instead of carrying on as if the program ran.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_open_file_spawn_failure_with_arguments_is_not_xdg_open_fallback() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "openrecorder-open-file-bad-interpreter-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("bad-interpreter");
        std::fs::write(
            &script,
            "#!/nonexistent/openrecorder-test-interpreter\necho unreachable\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let host = HeadlessHost::new_without_backend_warning();
        let err = host
            .open_file_checked(script.to_str().unwrap(), "--flag value", false)
            .expect_err("spawn failure with arguments must not report success");
        assert!(
            err.contains("would drop its arguments"),
            "error must name the dropped arguments: {err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression: a binary the kernel cannot execute (a
    /// wrong-architecture or foreign-format program, a corrupted
    /// download) also fails direct exec with ENOEXEC, and it was
    /// handed to `/bin/sh` to parse as shell text (the detached
    /// spawn's setsid `pre_exec` put `Command` on the standard
    /// library's fork path, whose child retries ENOEXEC through
    /// the shell before the explicit script retry could judge
    /// it). The shell spawn succeeded, its errors went
    /// to the detached child's `/dev/null`, and the checked
    /// launch reported success while nothing ran. Only a text
    /// script may take the `/bin/sh` retry (the elevated arm
    /// already gates on that); a binary must surface like any
    /// other spawn failure.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_open_file_enoexec_binary_is_not_run_via_sh() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "openrecorder-open-file-enoexec-binary-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("shell-ran");
        let program = dir.join("foreign-binary");
        // Binary head (NUL bytes, no `#!`): direct exec is
        // ENOEXEC, and the trailing line is what a shell parse
        // would go on to execute.
        let mut bytes = b"\x00\x01\x02\x03\x00\x00\x00\x00".to_vec();
        bytes.extend_from_slice(format!("\ntouch {}\n", out.display()).as_bytes());
        std::fs::write(&program, bytes).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();

        let host = HeadlessHost::new_without_backend_warning();
        let err = host
            .open_file_checked(program.to_str().unwrap(), "--flag value", false)
            .expect_err("a binary the kernel rejects must not report a successful launch");
        assert!(
            err.contains("would drop its arguments"),
            "error must name the dropped arguments: {err}"
        );
        // The associated-application arm (no `xdg-open` fallback)
        // reports the same failure instead of shell-parsing it.
        let argv = vec![
            program.clone().into_os_string(),
            std::ffi::OsString::from("--flag"),
        ];
        assert!(
            spawn_open_file_direct(&argv, None, false, &|| false).is_err(),
            "associated binary launch failure must surface"
        );
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(!out.exists(), "the binary was parsed as a shell script");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression: the shell-interpreter probe opened the program
    /// with a plain blocking `File::open`. Every caller confirms a
    /// regular executable first (the launch plan, the associated
    /// program resolver, a spawn that just failed ENOEXEC), but a
    /// program swapped for a FIFO or device between that check and
    /// the probe — a sync tool or cleanup replacing the file
    /// mid-launch — parked playback in the open forever, with no
    /// stop flag polled on that path. A non-regular program must
    /// decline at once, like a missing or unreadable one, while
    /// regular scripts keep their verdicts.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_shell_interpreter_probe_declines_non_regular_program() {
        use std::os::unix::ffi::OsStrExt;
        let dir = std::env::temp_dir().join(format!(
            "openrecorder-shell-probe-non-regular-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let fifo = dir.join("swapped-in-fifo");
        let c_path = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o755) }, 0);
        assert!(
            !needs_shell_interpreter(&fifo),
            "FIFO program must decline instead of blocking the open"
        );
        let device = dir.join("device-link");
        std::os::unix::fs::symlink("/dev/zero", &device).unwrap();
        assert!(
            !needs_shell_interpreter(&device),
            "device program must decline instead of being read"
        );

        // Regular files keep the probe's verdicts.
        let script = dir.join("no-shebang");
        std::fs::write(&script, "echo hi\n").unwrap();
        assert!(needs_shell_interpreter(&script));
        let shebang = dir.join("with-shebang");
        std::fs::write(&shebang, "#!/bin/sh\necho hi\n").unwrap();
        assert!(!needs_shell_interpreter(&shebang));
        let binary = dir.join("binary");
        std::fs::write(&binary, b"\x7fELF\0\0\0\0").unwrap();
        assert!(!needs_shell_interpreter(&binary));
        assert!(!needs_shell_interpreter(&dir.join("missing")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// OPEN FILE resolution: programs run directly, documents /
    /// folders / `.desktop` entries go to the associated app, and a
    /// bare name resolves in the working directory before `PATH`.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_open_file_plan_distinguishes_programs_from_documents() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "openrecorder-open-file-plan-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("docs")).unwrap();
        let write = |name: &str, mode: u32| {
            let p = dir.join(name);
            std::fs::write(&p, "x").unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
            p
        };
        let program = write("tool.sh", 0o755);
        let document = write("notes.txt", 0o644);
        let desktop = write("app.desktop", 0o755);
        let path_var = std::ffi::OsString::from("/usr/bin:/bin");

        assert_eq!(
            open_file_plan(program.to_str().unwrap(), &dir, Some(&path_var)),
            OpenFilePlan::Direct(program.clone())
        );
        assert_eq!(
            open_file_plan(document.to_str().unwrap(), &dir, Some(&path_var)),
            OpenFilePlan::XdgOpen(document.clone())
        );
        assert_eq!(
            open_file_plan(desktop.to_str().unwrap(), &dir, Some(&path_var)),
            OpenFilePlan::XdgOpen(desktop)
        );
        assert_eq!(
            open_file_plan(dir.join("docs").to_str().unwrap(), &dir, Some(&path_var)),
            OpenFilePlan::XdgOpen(dir.join("docs"))
        );
        // Bare document name sitting in the working directory.
        assert_eq!(
            open_file_plan("notes.txt", &dir, Some(&path_var)),
            OpenFilePlan::XdgOpen(document)
        );
        // Bare program name found in PATH runs directly, resolved to
        // its full path (pkexec requires an absolute program).
        let resolved = match open_file_plan("sh", &dir, Some(&path_var)) {
            OpenFilePlan::Direct(p) => p,
            other => panic!("expected Direct, got {other:?}"),
        };
        assert!(resolved.is_absolute(), "{resolved:?}");
        assert_eq!(resolved.file_name().unwrap(), "sh");
        // Relative path with a separator resolves against the cwd.
        assert_eq!(
            open_file_plan("./tool.sh", &dir, Some(&path_var)),
            OpenFilePlan::Direct(dir.join("./tool.sh"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression: `xdg-open` parses every `-*` argument as an option
    /// (it has no `--` end-of-options support), so a dash-leading
    /// relative target must reach it as an absolute path — a real
    /// `-notes.txt` in the working directory opens, and a missing
    /// one reports as a missing file instead of a launcher syntax
    /// error. The same absolutising covers the elevated
    /// `pkexec xdg-open <target>` argv.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_open_file_plan_absolutizes_dash_leading_relative_targets() {
        use std::ffi::OsString;
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "openrecorder-open-dash-plan-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("-notes.txt"), "x").unwrap();
        let tool = dir.join("-tool.sh");
        std::fs::write(&tool, "x").unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path_var = std::ffi::OsString::from("/usr/bin:/bin");

        // Existing dash-leading document / program in the cwd.
        assert_eq!(
            open_file_plan("-notes.txt", &dir, Some(&path_var)),
            OpenFilePlan::XdgOpen(dir.join("-notes.txt"))
        );
        assert_eq!(
            open_file_plan("-tool.sh", &dir, Some(&path_var)),
            OpenFilePlan::Direct(dir.join("-tool.sh"))
        );
        // Missing bare names (dash-leading or not) are absolutised
        // against the cwd instead of being handed to `xdg-open`
        // verbatim, where `-missing.txt` is a syntax error.
        assert_eq!(
            open_file_plan("-missing.txt", &dir, Some(&path_var)),
            OpenFilePlan::XdgOpen(dir.join("-missing.txt"))
        );
        assert_eq!(
            open_file_plan("missing.txt", &dir, Some(&path_var)),
            OpenFilePlan::XdgOpen(dir.join("missing.txt"))
        );
        // A bare scheme target stays verbatim so `xdg-open` still
        // dispatches it to the scheme handler.
        assert_eq!(
            open_file_plan("mailto:someone@example.com", &dir, Some(&path_var)),
            OpenFilePlan::XdgOpen(std::path::PathBuf::from("mailto:someone@example.com"))
        );
        // Regression: a hierarchical URL took the separator branch
        // and was absolutised against the cwd (`$cwd/https:/…`),
        // so `OPEN FILE https://…` reported a missing local file
        // instead of dispatching to the scheme handler like the
        // Windows/macOS arms. It stays verbatim, and the scheme
        // resolves for associated-app argument forwarding.
        for url in [
            "https://example.com/path?q=1",
            "file:///tmp/notes.txt",
            "ftp://example.com/file",
        ] {
            assert_eq!(
                open_file_plan(url, &dir, Some(&path_var)),
                OpenFilePlan::XdgOpen(std::path::PathBuf::from(url)),
                "{url}"
            );
        }
        assert_eq!(
            scheme_target(std::path::Path::new("https://example.com/path")),
            Some("https".to_string())
        );
        assert_eq!(
            scheme_target(std::path::Path::new("mailto:someone@example.com")),
            Some("mailto".to_string())
        );
        // Regression: an opaque URL with a slash but no query (or
        // only a fragment) took the separator branch and
        // absolutised against the cwd instead of dispatching to
        // its scheme handler. It stays verbatim, and the scheme
        // resolves for associated-app argument forwarding. A real
        // colon-named file in the cwd still wins over dispatch.
        for url in ["custom:open/item", "custom:open/item#section"] {
            assert_eq!(
                open_file_plan(url, &dir, Some(&path_var)),
                OpenFilePlan::XdgOpen(std::path::PathBuf::from(url)),
                "{url}"
            );
        }
        assert_eq!(
            scheme_target(std::path::Path::new("custom:open/item")),
            Some("custom".to_string())
        );
        std::fs::create_dir_all(dir.join("custom:open")).unwrap();
        std::fs::write(dir.join("custom:open").join("item"), "x").unwrap();
        assert_eq!(
            open_file_plan("custom:open/item", &dir, Some(&path_var)),
            OpenFilePlan::XdgOpen(dir.join("custom:open/item"))
        );
        // A drive-letter spelling is a path, not a scheme: it
        // absolutises (and reports missing) instead of dispatching
        // to a `c` scheme handler.
        assert_eq!(
            open_file_plan("C:/tools/app.exe", &dir, Some(&path_var)),
            OpenFilePlan::XdgOpen(dir.join("C:/tools/app.exe"))
        );
        assert_eq!(scheme_target(&dir.join("C:/tools/app.exe")), None);
        // The elevated argv carries the absolute target too, so
        // neither `pkexec` nor `xdg-open` sees an option.
        let missing = open_file_plan("-missing.txt", &dir, Some(&path_var));
        assert_eq!(
            open_file_launch(&missing, "", true, None),
            OpenFileLaunch::Elevated {
                argv: vec![
                    OsString::from("pkexec"),
                    OsString::from("--keep-cwd"),
                    OsString::from("xdg-open"),
                    dir.join("-missing.txt").into_os_string(),
                ],
                working_dir: None,
            }
        );
        assert_eq!(
            open_file_launch(&missing, "", false, None),
            OpenFileLaunch::XdgOpen(vec![
                OsString::from("xdg-open"),
                dir.join("-missing.txt").into_os_string(),
            ])
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression: OPEN WEBSITE with a dash-leading target that is
    /// not an existing file (`-foo`, `--help`) used to be passed
    /// verbatim to `xdg-open`, which parses it as an option and
    /// fails with a syntax error. The checked form must reject it
    /// with a clear error without invoking the launcher at all.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_open_url_checked_rejects_dash_target_that_is_not_a_file() {
        let host = HeadlessHost::new_without_backend_warning();
        for url in ["-foo", "--help"] {
            let err = host
                .open_url_checked(url)
                .expect_err("dash-leading non-file URL must be rejected");
            assert!(
                err.contains("starts with '-'"),
                "{url}: error must explain the dash target, got: {err}"
            );
        }
    }

    /// `run_as_admin` elevates through `pkexec` for both programs
    /// and documents — it must never silently launch unprivileged
    /// (the old behaviour: the flag was ignored on Linux). The
    /// argv carries `--keep-cwd`: without it `pkexec` runs the
    /// program in the target user's home directory, so relative
    /// argument paths resolved against `/root` instead of the
    /// working directory every other launch arm uses.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_open_file_admin_launch_uses_pkexec() {
        use std::ffi::OsString;
        let program = OpenFilePlan::Direct(std::path::PathBuf::from("/opt/my app/tool"));
        assert_eq!(
            open_file_launch(&program, "--flag \"a b\"", true, None),
            OpenFileLaunch::Elevated {
                argv: vec![
                    OsString::from("pkexec"),
                    OsString::from("--keep-cwd"),
                    OsString::from("/opt/my app/tool"),
                    OsString::from("--flag"),
                    OsString::from("a b"),
                ],
                working_dir: None,
            }
        );
        assert_eq!(
            open_file_launch(&program, "--flag", false, None),
            OpenFileLaunch::Direct(vec![
                OsString::from("/opt/my app/tool"),
                OsString::from("--flag"),
            ])
        );
        let document = OpenFilePlan::XdgOpen(std::path::PathBuf::from("/home/u/notes.txt"));
        // No associated app resolved: the `xdg-open` fallback
        // still elevates, and the extra arguments are dropped
        // there (the caller warns about that) rather than appended —
        // `xdg-open` rejects them as a syntax error.
        assert_eq!(
            open_file_launch(&document, "--ignored", true, None),
            OpenFileLaunch::Elevated {
                argv: vec![
                    OsString::from("pkexec"),
                    OsString::from("--keep-cwd"),
                    OsString::from("xdg-open"),
                    OsString::from("/home/u/notes.txt"),
                ],
                working_dir: None,
            }
        );
        assert_eq!(
            open_file_launch(&document, "", false, None),
            OpenFileLaunch::XdgOpen(vec![
                OsString::from("xdg-open"),
                OsString::from("/home/u/notes.txt"),
            ])
        );
    }

    /// Regression: a declined `pkexec` auth prompt (status 126)
    /// or a not-authorized/error elevation (127) reached only a
    /// stderr line that named no target — invisible in the GUI
    /// app, whose checked launch had already returned `Ok` —
    /// while playback carried on as if the program had opened,
    /// unlike the Windows/macOS arms where the declined prompt
    /// is queued for the GUI. The reaper now queues this warning
    /// (stderr plus GUI) naming the target. The launched
    /// program's own nonzero exit is not a launch failure and
    /// stays silent, like the unprivileged detached launch.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_elevated_launch_failure_warning_names_target_only_for_pkexec_codes() {
        for code in [126, 127] {
            let warning = elevated_launch_failure_warning("/opt/my app/tool", Some(code))
                .expect("pkexec elevation failure must warn");
            assert!(
                warning.contains("could not open /opt/my app/tool as administrator")
                    && warning.contains(&format!("status {code}")),
                "warning must name the target and status: {warning}"
            );
        }
        for code in [Some(0), Some(1), Some(2), None] {
            assert_eq!(
                elevated_launch_failure_warning("/opt/my app/tool", code),
                None,
                "the program's own exit ({code:?}) is not a launch failure"
            );
        }
    }

    /// Regression: an elevated document open dropped the macro's
    /// extra arguments — the launch was `pkexec xdg-open
    /// <document>` whatever the arguments said. With the
    /// associated app resolved, both the elevated and the plain
    /// launch carry the arguments verbatim (dash-leading and
    /// quoted alike) as separate argv entries after the document.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_open_file_document_arguments_reach_associated_app() {
        use std::ffi::OsString;
        let document = OpenFilePlan::XdgOpen(std::path::PathBuf::from("/home/u/-notes.txt"));
        let associated = || {
            Some(AssociatedLaunch {
                argv: vec![
                    OsString::from("/usr/bin/editor"),
                    OsString::from("/home/u/-notes.txt"),
                    OsString::from("--line"),
                    OsString::from("42"),
                    OsString::from("a b"),
                ],
                working_dir: None,
            })
        };
        assert_eq!(
            open_file_launch(&document, "--line 42 \"a b\"", true, associated()),
            OpenFileLaunch::Elevated {
                argv: vec![
                    OsString::from("pkexec"),
                    OsString::from("--keep-cwd"),
                    OsString::from("/usr/bin/editor"),
                    OsString::from("/home/u/-notes.txt"),
                    OsString::from("--line"),
                    OsString::from("42"),
                    OsString::from("a b"),
                ],
                working_dir: None,
            }
        );
        assert_eq!(
            open_file_launch(&document, "--line 42 \"a b\"", false, associated()),
            OpenFileLaunch::Associated(AssociatedLaunch {
                argv: vec![
                    OsString::from("/usr/bin/editor"),
                    OsString::from("/home/u/-notes.txt"),
                    OsString::from("--line"),
                    OsString::from("42"),
                    OsString::from("a b"),
                ],
                working_dir: None,
            })
        );
        // A shebang-less associated script routes through
        // `/bin/sh` under `pkexec`, arguments intact, exactly
        // like an elevated direct program.
        let dir = std::env::temp_dir().join(format!(
            "openrecorder-associated-enoexec-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("editor-script");
        std::fs::write(&script, b"echo \"$@\"\n").unwrap();
        assert_eq!(
            open_file_launch(
                &document,
                "--line 42",
                true,
                Some(AssociatedLaunch {
                    argv: vec![
                        script.clone().into_os_string(),
                        OsString::from("/home/u/-notes.txt"),
                        OsString::from("--line"),
                        OsString::from("42"),
                    ],
                    working_dir: None,
                }),
            ),
            OpenFileLaunch::Elevated {
                argv: vec![
                    OsString::from("pkexec"),
                    OsString::from("--keep-cwd"),
                    OsString::from("/bin/sh"),
                    script.into_os_string(),
                    OsString::from("/home/u/-notes.txt"),
                    OsString::from("--line"),
                    OsString::from("42"),
                ],
                working_dir: None,
            }
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_xdg_mime_query_grandchild_holding_stdout_does_not_hang() {
        // A query helper that prints its answer, backgrounds a
        // sleeper inheriting stdout, and exits 0: reading stdout
        // to EOF after the exit blocks until the sleeper ends
        // (here 30s), past the query deadline and unresponsive
        // to stop. The answer already printed must come back
        // promptly instead.
        let dir = std::env::temp_dir().join(format!(
            "openrecorder-xdg-mime-grandchild-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("xdg-mime");
        std::fs::write(&script, "#!/bin/sh\necho text/plain\nsleep 30 &\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let started = std::time::Instant::now();
        let got = xdg_mime_query_with(script.to_str().unwrap(), &["filetype", "x.txt"], &|| false);
        let elapsed = started.elapsed();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(got.as_deref(), Some("text/plain"));
        assert!(
            elapsed < std::time::Duration::from_secs(10),
            "query took {elapsed:?}"
        );
    }

    /// The associated-app argv is built from the desktop entry's
    /// `Exec=` field codes, with the macro's extra arguments
    /// appended after the substituted document; entries that
    /// cannot be launched faithfully decline so the caller falls
    /// back to `xdg-open`.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_desktop_entry_launch_expands_field_codes_and_appends_arguments() {
        use std::ffi::OsString;
        let dir =
            std::env::temp_dir().join(format!("openrecorder-desktop-entry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("share/applications/foo")).unwrap();
        let write_entry = |rel: &str, body: &str| {
            let path = dir.join(rel);
            std::fs::write(&path, body).unwrap();
            path
        };
        let target = AssociatedTarget {
            file: OsString::from("/home/u/my notes #1.txt"),
            uri: file_uri(std::path::Path::new("/home/u/my notes #1.txt")),
        };
        let extra = vec!["--line".to_string(), "42".to_string()];

        // %f substitution, quoted Exec token, extra args last.
        let editor = write_entry(
            "share/applications/editor.desktop",
            "[Desktop Entry]\nName=Editor\nExec=/usr/bin/editor --title \"My Editor\" %f\n",
        );
        assert_eq!(
            desktop_entry_launch(
                &editor,
                Some(&target),
                &extra,
                std::path::Path::new("/"),
                None
            )
            .map(|launch| launch.argv),
            Some(vec![
                OsString::from("/usr/bin/editor"),
                OsString::from("--title"),
                OsString::from("My Editor"),
                OsString::from("/home/u/my notes #1.txt"),
                OsString::from("--line"),
                OsString::from("42"),
            ])
        );
        // %U gets the percent-encoded file URI, never the raw path.
        let browser = write_entry(
            "share/applications/browser.desktop",
            "[Desktop Entry]\nExec=browser %U\n",
        );
        assert_eq!(
            desktop_entry_launch(
                &browser,
                Some(&target),
                &extra,
                std::path::Path::new("/"),
                None
            )
            .map(|launch| launch.argv),
            Some(vec![
                OsString::from("browser"),
                OsString::from("file:///home/u/my%20notes%20%231.txt"),
                OsString::from("--line"),
                OsString::from("42"),
            ])
        );
        // No file/URI code: the document is appended before the
        // extra arguments so it still opens.
        let viewer = write_entry(
            "share/applications/viewer.desktop",
            "[Desktop Entry]\nExec=viewer --fullscreen\n",
        );
        assert_eq!(
            desktop_entry_launch(
                &viewer,
                Some(&target),
                &extra,
                std::path::Path::new("/"),
                None
            )
            .map(|launch| launch.argv),
            Some(vec![
                OsString::from("viewer"),
                OsString::from("--fullscreen"),
                OsString::from("/home/u/my notes #1.txt"),
                OsString::from("--line"),
                OsString::from("42"),
            ])
        );
        // A `.desktop` target itself: no document to substitute,
        // the field code vanishes and the arguments still land.
        assert_eq!(
            desktop_entry_launch(&editor, None, &extra, std::path::Path::new("/"), None)
                .map(|launch| launch.argv),
            Some(vec![
                OsString::from("/usr/bin/editor"),
                OsString::from("--title"),
                OsString::from("My Editor"),
                OsString::from("--line"),
                OsString::from("42"),
            ])
        );
        // Terminal/Hidden/no-Exec entries decline (xdg-open
        // fallback), as does a field code in program position.
        for (rel, body) in [
            (
                "share/applications/term.desktop",
                "[Desktop Entry]\nExec=vim %f\nTerminal=true\n",
            ),
            (
                "share/applications/hidden.desktop",
                "[Desktop Entry]\nExec=vim %f\nHidden=true\n",
            ),
            (
                "share/applications/noexec.desktop",
                "[Desktop Entry]\nName=NoExec\nDBusActivatable=true\n",
            ),
            (
                "share/applications/bad.desktop",
                "[Desktop Entry]\nExec=%f --flag\n",
            ),
        ] {
            let path = write_entry(rel, body);
            assert_eq!(
                desktop_entry_launch(
                    &path,
                    Some(&target),
                    &extra,
                    std::path::Path::new("/"),
                    None
                )
                .map(|launch| launch.argv),
                None,
                "{rel} must decline"
            );
        }
        // Desktop-file lookup: direct ID and the subdirectory
        // ID mapping, with path-shaped IDs rejected.
        let nested = write_entry(
            "share/applications/foo/bar.desktop",
            "[Desktop Entry]\nExec=bar %f\n",
        );
        let data_dirs = vec![dir.join("share")];
        assert_eq!(
            find_desktop_file("editor.desktop", &data_dirs),
            Some(editor.clone())
        );
        assert_eq!(
            find_desktop_file("foo-bar.desktop", &data_dirs),
            Some(nested)
        );
        assert_eq!(find_desktop_file("../editor.desktop", &data_dirs), None);
        assert_eq!(find_desktop_file("missing.desktop", &data_dirs), None);

        // End to end without `xdg-mime`: a `.desktop` target with
        // arguments resolves to its own Exec, program
        // absolutised for `pkexec`; a missing document declines.
        // The program must be a real executable (a stale absolute
        // `Exec=` declines below), so point the entry at a script
        // in the temp dir instead of a system editor that may not
        // exist on the test machine.
        use std::os::unix::fs::PermissionsExt;
        let editor_bin = dir.join("editor-bin");
        std::fs::write(&editor_bin, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&editor_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let runnable = write_entry(
            "share/applications/runnable.desktop",
            &format!(
                "[Desktop Entry]\nExec={} --title \"My Editor\" %f\n",
                editor_bin.display()
            ),
        );
        let cwd = dir.clone();
        assert_eq!(
            associated_document_argv(&runnable, "--line 42", &cwd, None),
            Some(AssociatedLaunch {
                argv: vec![
                    editor_bin.clone().into_os_string(),
                    OsString::from("--title"),
                    OsString::from("My Editor"),
                    OsString::from("--line"),
                    OsString::from("42"),
                ],
                working_dir: None,
            })
        );
        // A stale association (absolute program gone, or present
        // but not executable) declines so the caller falls back
        // to `xdg-open` instead of failing the whole open at
        // spawn/`pkexec` time.
        let stale = write_entry(
            "share/applications/stale.desktop",
            "[Desktop Entry]\nExec=/nonexistent/openrecorder-editor %f\n",
        );
        assert_eq!(
            associated_document_argv(&stale, "--line 42", &cwd, None),
            None
        );
        let not_executable = dir.join("not-executable");
        std::fs::write(&not_executable, b"plain text\n").unwrap();
        let noexec = write_entry(
            "share/applications/noexec-bin.desktop",
            &format!("[Desktop Entry]\nExec={} %f\n", not_executable.display()),
        );
        assert_eq!(
            associated_document_argv(&noexec, "--line 42", &cwd, None),
            None
        );
        // `Exec=env VAR=… app`: the program behind the assignments
        // is absolutised through `PATH` as well, or `env` would
        // resolve it against the sanitised `PATH` under `pkexec`
        // and a user-local app would die elevated.
        let env_bin_dir = dir.join("bin");
        std::fs::create_dir_all(&env_bin_dir).unwrap();
        let env_app = env_bin_dir.join("my-editor");
        std::fs::write(&env_app, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&env_app, std::fs::Permissions::from_mode(0o755)).unwrap();
        let env_entry = write_entry(
            "share/applications/env.desktop",
            "[Desktop Entry]\nExec=env FOO=1 my-editor %f\n",
        );
        let env_path = std::env::join_paths([
            env_bin_dir.as_path(),
            std::path::Path::new("/usr/bin"),
            std::path::Path::new("/bin"),
        ])
        .unwrap();
        let env_argv =
            associated_document_argv(&env_entry, "--line 42", &cwd, Some(env_path.as_os_str()))
                .expect("env-prefixed association resolves")
                .argv;
        assert_eq!(
            std::path::Path::new(&env_argv[0])
                .file_name()
                .map(|n| n.to_string_lossy().into_owned()),
            Some("env".to_string())
        );
        assert_eq!(env_argv[1], OsString::from("FOO=1"));
        assert_eq!(env_argv[2], env_app.into_os_string());
        assert_eq!(env_argv[3], OsString::from("--line"));
        assert_eq!(env_argv[4], OsString::from("42"));
        assert_eq!(
            associated_document_argv(&dir.join("missing.txt"), "--line 42", &cwd, None),
            None
        );
        // No extra arguments: never resolve, `xdg-open` keeps
        // the plain document open exactly as before.
        assert_eq!(associated_document_argv(&editor, "  ", &cwd, None), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression: an associated entry that guards its file
    /// operand with a `--` separator (`Exec=player -- %U`, the
    /// common media-player shape) received the macro's extra
    /// arguments appended after the document — past the
    /// separator, where the program parses them as further file
    /// operands instead of options, so `OPEN FILE clip.mp4 :
    /// --fullscreen` tried to play a file literally named
    /// `--fullscreen`. The extra arguments belong before that
    /// separator — quoted in the entry or not, the program
    /// receives the same `--` token either way. A separator
    /// belonging to an `env` prefix is not the program's, so
    /// the append-at-end order stands there.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_desktop_entry_arguments_precede_the_operand_separator() {
        use std::ffi::OsString;
        let dir = std::env::temp_dir().join(format!(
            "openrecorder-desktop-separator-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = AssociatedTarget {
            file: OsString::from("/home/u/clip.mp4"),
            uri: file_uri(std::path::Path::new("/home/u/clip.mp4")),
        };
        let extra = vec!["--fullscreen".to_string()];
        let launch = |name: &str, exec: &str| {
            let path = dir.join(name);
            std::fs::write(&path, format!("[Desktop Entry]\nExec={exec}\n")).unwrap();
            desktop_entry_launch(
                &path,
                Some(&target),
                &extra,
                std::path::Path::new("/"),
                None,
            )
            .map(|launch| launch.argv)
        };
        // Separator before the URI code: options land before it.
        assert_eq!(
            launch("player.desktop", "player --mode=gui -- %U"),
            Some(vec![
                OsString::from("player"),
                OsString::from("--mode=gui"),
                OsString::from("--fullscreen"),
                OsString::from("--"),
                OsString::from("file:///home/u/clip.mp4"),
            ])
        );
        // Separator with no field code: the document is appended
        // after it, the options still before it.
        assert_eq!(
            launch("viewer.desktop", "viewer --"),
            Some(vec![
                OsString::from("viewer"),
                OsString::from("--fullscreen"),
                OsString::from("--"),
                OsString::from("/home/u/clip.mp4"),
            ])
        );
        // Quoting the separator in the entry changes nothing
        // the program receives: it is still the separator.
        assert_eq!(
            launch("quoted.desktop", "viewer \"--\" %f"),
            Some(vec![
                OsString::from("viewer"),
                OsString::from("--fullscreen"),
                OsString::from("--"),
                OsString::from("/home/u/clip.mp4"),
            ])
        );
        // An `env` prefix: the program's own separator still
        // takes the extra arguments before it, while `env`'s
        // separator (ending its option/assignment prefix) does
        // not — inserting there would hand the option to `env`
        // as the program to run.
        assert_eq!(
            launch("env-player.desktop", "env FOO=1 player -- %U"),
            Some(vec![
                OsString::from("env"),
                OsString::from("FOO=1"),
                OsString::from("player"),
                OsString::from("--fullscreen"),
                OsString::from("--"),
                OsString::from("file:///home/u/clip.mp4"),
            ])
        );
        assert_eq!(
            launch("env-separator.desktop", "env -- player %f"),
            Some(vec![
                OsString::from("env"),
                OsString::from("--"),
                OsString::from("player"),
                OsString::from("/home/u/clip.mp4"),
                OsString::from("--fullscreen"),
            ])
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression: a document whose association `xdg-mime`
    /// could not resolve dropped the macro's extra arguments
    /// even when a handler existed. Its fallback scan reports
    /// only the basename for a subdirectory entry
    /// (`foo/bar.desktop` comes back as `bar.desktop`), an
    /// application associated only under
    /// `[Added Associations]` is never reported at all, and a
    /// legacy `applnk/` entry it validates was not searched.
    /// All three now resolve with the arguments intact, while
    /// a resolved-but-stale default still declines instead of
    /// being swapped for another application.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_unresolved_association_wider_lookup_keeps_arguments() {
        use std::ffi::OsString;
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "openrecorder-unresolved-association-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let share = dir.join("share");
        let config = dir.join("config");
        for sub in [
            "share/applications/foo",
            "share/applications/baz",
            "share/applnk",
            "config",
        ] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
        }
        let editor_bin = dir.join("editor-bin");
        std::fs::write(&editor_bin, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&editor_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let write_entry = |rel: &str, exec: &str| {
            let path = dir.join(rel);
            std::fs::write(
                &path,
                format!("[Desktop Entry]\nName=Editor\nExec={exec} %f\n"),
            )
            .unwrap();
            path
        };
        let nested = write_entry(
            "share/applications/foo/bar.desktop",
            &editor_bin.display().to_string(),
        );
        let data_dirs = vec![share.clone()];
        // Basename reported for a subdirectory entry resolves;
        // the exact derived ID still wins over a same-named
        // basename elsewhere, and a direct entry wins over both.
        assert_eq!(find_desktop_file("bar.desktop", &data_dirs), Some(nested));
        write_entry(
            "share/applications/baz/foo-bar.desktop",
            &editor_bin.display().to_string(),
        );
        assert_eq!(
            find_desktop_file("foo-bar.desktop", &data_dirs),
            Some(dir.join("share/applications/foo/bar.desktop"))
        );
        let direct = write_entry(
            "share/applications/bar.desktop",
            &editor_bin.display().to_string(),
        );
        assert_eq!(find_desktop_file("bar.desktop", &data_dirs), Some(direct));
        std::fs::remove_file(dir.join("share/applications/bar.desktop")).unwrap();
        // Legacy applnk entry, direct and in a subdirectory.
        let legacy = write_entry(
            "share/applnk/legacy.desktop",
            &editor_bin.display().to_string(),
        );
        assert_eq!(
            find_desktop_file("legacy.desktop", &data_dirs),
            Some(legacy)
        );

        // Added Associations: precedence order across files,
        // desktop-specific file first, duplicates and
        // path-shaped IDs dropped, other sections/types ignored.
        std::fs::write(
            config.join("gnome-mimeapps.list"),
            "[Added Associations]\n\
             application/x-test=first.desktop;../escape.desktop;\n\
             text/plain=other.desktop;\n",
        )
        .unwrap();
        std::fs::write(
            config.join("mimeapps.list"),
            "[Default Applications]\n\
             application/x-test=default.desktop;\n\
             [Added Associations]\n\
             application/x-test=first.desktop;second.desktop;\n",
        )
        .unwrap();
        std::fs::write(
            share.join("applications/mimeapps.list"),
            "[Added Associations]\napplication/x-test=third.desktop;\n",
        )
        .unwrap();
        let files = mimeapps_list_files(
            std::slice::from_ref(&config),
            &data_dirs,
            &["gnome-".to_string()],
        );
        assert_eq!(
            added_association_ids("application/x-test", &files),
            vec![
                "first.desktop".to_string(),
                "second.desktop".to_string(),
                "third.desktop".to_string(),
            ]
        );
        assert!(added_association_ids("application/x-absent", &files).is_empty());

        // Candidate order: an unusable added association is
        // skipped for the next one, arguments intact; a lone
        // stale candidate (the resolved default) declines.
        let stale = write_entry(
            "share/applications/stale.desktop",
            "/nonexistent/openrecorder-editor",
        );
        let good = write_entry(
            "share/applications/good.desktop",
            &editor_bin.display().to_string(),
        );
        let target = AssociatedTarget {
            file: OsString::from("/home/u/notes.txt"),
            uri: file_uri(std::path::Path::new("/home/u/notes.txt")),
        };
        let extra = vec!["--line".to_string(), "42".to_string()];
        assert_eq!(
            first_usable_associated_launch(
                &[stale.clone(), good],
                Some(&target),
                &extra,
                &dir,
                None,
            )
            .map(|launch| launch.argv),
            Some(vec![
                editor_bin.clone().into_os_string(),
                OsString::from("/home/u/notes.txt"),
                OsString::from("--line"),
                OsString::from("42"),
            ])
        );
        assert_eq!(
            first_usable_associated_launch(&[stale], Some(&target), &extra, &dir, None),
            None
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression: the recursive desktop-file scan enumerated,
    /// collected and sorted every entry of an applications
    /// directory (and recursed into every subdirectory), so a
    /// huge or hostile `applications/` — millions of entries, or
    /// a slow filesystem — stalled OPEN playback unboundedly
    /// while resolving the association. The scan is now bounded
    /// by a shared entry budget: an oversized directory is
    /// skipped whole (never a `read_dir`-order-dependent
    /// prefix), while the direct-ID check in every root and
    /// normal-sized nested lookups keep working.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_desktop_file_scan_is_bounded() {
        let dir = std::env::temp_dir().join(format!(
            "openrecorder-desktop-scan-bound-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let huge_apps = dir.join("huge/share/applications");
        std::fs::create_dir_all(huge_apps.join("aaa")).unwrap();
        std::fs::write(huge_apps.join("aaa/bar.desktop"), b"[Desktop Entry]\n").unwrap();
        // Comfortably past the scan budget: the nested entry must
        // not be reached by enumerating all of these.
        for i in 0..20_000 {
            std::fs::File::create(huge_apps.join(format!("filler-{i}"))).unwrap();
        }
        let huge = vec![dir.join("huge/share")];
        assert_eq!(find_desktop_file("aaa-bar.desktop", &huge), None);
        assert_eq!(find_desktop_file("bar.desktop", &huge), None);
        // The direct-ID check is not part of the scan budget, in
        // the oversized root or in a later root.
        let direct = huge_apps.join("direct.desktop");
        std::fs::write(&direct, b"[Desktop Entry]\n").unwrap();
        assert_eq!(find_desktop_file("direct.desktop", &huge), Some(direct));
        let other_apps = dir.join("other/share/applications");
        std::fs::create_dir_all(&other_apps).unwrap();
        let other = other_apps.join("bar.desktop");
        std::fs::write(&other, b"[Desktop Entry]\n").unwrap();
        assert_eq!(
            find_desktop_file(
                "bar.desktop",
                &[dir.join("huge/share"), dir.join("other/share")]
            ),
            Some(other)
        );
        // A normal-sized nested lookup is unchanged.
        let small_apps = dir.join("small/share/applications");
        std::fs::create_dir_all(small_apps.join("foo")).unwrap();
        let nested = small_apps.join("foo/bar.desktop");
        std::fs::write(&nested, b"[Desktop Entry]\n").unwrap();
        assert_eq!(
            find_desktop_file("foo-bar.desktop", &[dir.join("small/share")]),
            Some(nested)
        );
        // The budget is shared across subdirectories, not reset
        // per directory: root (a, b) + a (2 fillers) + b
        // (bar.desktop) is exactly 5 entries, so a budget of 5
        // reaches the entry and anything less does not, however
        // the shortfall falls.
        let tree = dir.join("tree/applications");
        std::fs::create_dir_all(tree.join("a")).unwrap();
        std::fs::create_dir_all(tree.join("b")).unwrap();
        std::fs::write(tree.join("a/filler-1"), b"").unwrap();
        std::fs::write(tree.join("a/filler-2"), b"").unwrap();
        let tree_entry = tree.join("b/bar.desktop");
        std::fs::write(&tree_entry, b"[Desktop Entry]\n").unwrap();
        for (budget, expected) in [(5, Some(tree_entry.clone())), (4, None), (3, None)] {
            let mut remaining = budget;
            let mut basename_match = None;
            assert_eq!(
                find_desktop_file_in(
                    &tree,
                    &tree,
                    "b-bar.desktop",
                    0,
                    &mut basename_match,
                    &mut remaining,
                    &mut DesktopScanCache::new()
                ),
                expected,
                "budget {budget}"
            );
            assert_eq!(basename_match, None, "budget {budget}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression: the scan budget above was per candidate ID,
    /// so `[Added Associations]` could multiply it by the
    /// candidate cap (16 fresh 16384-entry scans of the same
    /// applications directories, re-enumerating, sorting and
    /// stat-ing them for every stale ID) and stall OPEN
    /// playback. One resolution now shares one budget across
    /// every candidate, in listed order; a direct-ID entry
    /// still resolves after the budget is spent, exactly as it
    /// does within a single lookup.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_desktop_candidate_scan_budget_is_shared_across_ids() {
        let dir = std::env::temp_dir().join(format!(
            "openrecorder-desktop-candidate-budget-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let apps = dir.join("share/applications");
        std::fs::create_dir_all(apps.join("foo")).unwrap();
        let nested = apps.join("foo/bar.desktop");
        std::fs::write(&nested, b"[Desktop Entry]\n").unwrap();
        let direct = apps.join("direct.desktop");
        std::fs::write(&direct, b"[Desktop Entry]\n").unwrap();
        // Each missing-ID scan examines ~1200 entries, so the
        // 14 stale IDs below spend the shared 16384-entry
        // budget between them; with a fresh budget per ID the
        // nested candidate after them was still reached by
        // scanning the same directory yet again.
        for i in 0..1_200 {
            std::fs::File::create(apps.join(format!("filler-{i}"))).unwrap();
        }
        let data_dirs = vec![dir.join("share")];
        let ids = |names: &[&str]| {
            names
                .iter()
                .map(|name| name.to_string())
                .collect::<Vec<_>>()
        };
        // Within the budget, candidate order and verdicts are
        // unchanged: nested exact-ID match, then direct entry.
        assert_eq!(
            desktop_candidate_paths(
                &ids(&["foo-bar.desktop", "direct.desktop"]),
                &data_dirs,
                DESKTOP_FILE_SCAN_MAX_ENTRIES,
            ),
            vec![nested, direct.clone()]
        );
        // The candidate cap's worth of IDs: stale ones first,
        // then a scan-only nested entry, then a direct entry.
        // The shared budget is spent by the stale scans, so
        // the nested entry is no longer reached — but the
        // direct-ID check is never budgeted away.
        let mut flood: Vec<String> = (0..14).map(|i| format!("missing-{i}.desktop")).collect();
        flood.push("foo-bar.desktop".to_string());
        flood.push("direct.desktop".to_string());
        assert_eq!(
            desktop_candidate_paths(&flood, &data_dirs, DESKTOP_FILE_SCAN_MAX_ENTRIES),
            vec![direct]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression: XDG directory lists were deduplicated by path
    /// string only, so symlink aliases of one data/config
    /// directory (a symlinked `$XDG_DATA_HOME` repeated in
    /// `$XDG_DATA_DIRS`, `/usr/share` reached through a link, an
    /// `applications/` subdirectory linked from another data
    /// dir) each re-probed the same directory: the same
    /// `applications/` was re-scanned per alias, charging the
    /// shared scan budget again each time until a scan-only
    /// entry in a later, distinct directory dropped out to the
    /// `xdg-open` fallback (dropping the macro's arguments),
    /// and the same `mimeapps.list` files were re-probed per
    /// alias. Aliases of one directory now resolve once, at
    /// their first (highest-precedence) occurrence; an entry
    /// reached only through an alias still resolves.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_xdg_dir_aliases_do_not_multiply_association_probes() {
        let dir =
            std::env::temp_dir().join(format!("openrecorder-xdg-dir-alias-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let share = dir.join("share");
        let apps = share.join("applications");
        std::fs::create_dir_all(&apps).unwrap();
        for i in 0..8 {
            std::fs::File::create(apps.join(format!("filler-{i}"))).unwrap();
        }
        let direct = apps.join("direct.desktop");
        std::fs::write(&direct, b"[Desktop Entry]\n").unwrap();
        let alias1 = dir.join("alias1");
        let alias2 = dir.join("alias2");
        std::os::unix::fs::symlink(&share, &alias1).unwrap();
        std::os::unix::fs::symlink(&share, &alias2).unwrap();
        // A distinct data dir whose `applications/` is the same
        // directory as `share/applications`.
        let subalias = dir.join("subalias");
        std::fs::create_dir_all(&subalias).unwrap();
        std::os::unix::fs::symlink(&apps, subalias.join("applications")).unwrap();
        let other = dir.join("other");
        let nested = other.join("applications/foo/bar.desktop");
        std::fs::create_dir_all(nested.parent().unwrap()).unwrap();
        std::fs::write(&nested, b"[Desktop Entry]\n").unwrap();

        // The directory list keeps the first occurrence of an
        // aliased directory, in precedence order, and an alias
        // consumes none of the honoured-dirs budget.
        let value = std::ffi::OsString::from(format!(
            "{}:{}:{}:{}",
            alias1.display(),
            other.display(),
            alias2.display(),
            subalias.display()
        ));
        assert_eq!(
            xdg_dirs_from(Some(share.clone()), Some(&value), &[]),
            vec![share.clone(), other.clone(), subalias.clone()]
        );
        let mut entries: Vec<String> = vec![alias1.display().to_string()];
        entries.extend((0..XDG_DIRS_MAX_DIRS).map(|i| format!("/data/{i}")));
        let dirs = xdg_dirs_from(
            Some(share.clone()),
            Some(&std::ffi::OsString::from(entries.join(":"))),
            &[],
        );
        assert_eq!(dirs.len(), 1 + XDG_DIRS_MAX_DIRS);
        assert_eq!(
            dirs[XDG_DIRS_MAX_DIRS],
            std::path::PathBuf::from(format!("/data/{}", XDG_DIRS_MAX_DIRS - 1))
        );

        // One scan of `share/applications` examines 9 entries
        // and the nested lookup in `other` 2 more, so a budget
        // of 20 reaches it only if the three alias roots do
        // not each re-scan (and re-charge) the same directory.
        let data_dirs = vec![
            share.clone(),
            alias1.clone(),
            alias2.clone(),
            subalias.clone(),
            other.clone(),
        ];
        let mut budget = 20;
        assert_eq!(
            find_desktop_file_with_budget("foo-bar.desktop", &data_dirs, &mut budget),
            Some(nested)
        );
        // First-match precedence is unchanged: the entry is
        // reported through the first directory naming it, and
        // an entry reached only through an alias still
        // resolves through that alias.
        assert_eq!(
            find_desktop_file("direct.desktop", &data_dirs),
            Some(direct)
        );
        assert_eq!(
            find_desktop_file("direct.desktop", std::slice::from_ref(&alias1)),
            Some(alias1.join("applications/direct.desktop"))
        );

        // The same for `mimeapps.list` probes: a config alias,
        // and a data dir whose `applications/` is the config
        // directory, name the same files as the config dir
        // itself and are probed once.
        let config = dir.join("config");
        std::fs::create_dir_all(&config).unwrap();
        let config_alias = dir.join("config-alias");
        std::os::unix::fs::symlink(&config, &config_alias).unwrap();
        let cfg_data = dir.join("cfg-data");
        std::fs::create_dir_all(&cfg_data).unwrap();
        std::os::unix::fs::symlink(&config, cfg_data.join("applications")).unwrap();
        assert_eq!(
            mimeapps_list_files(
                &[config.clone(), config_alias],
                &[cfg_data],
                &["gnome-".to_string()],
            ),
            vec![
                config.join("gnome-mimeapps.list"),
                config.join("mimeapps.list"),
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression: symlinked subdirectories inside an
    /// `applications/` root were recursed into per alias,
    /// re-enumerating and re-charging the shared scan budget
    /// for the same physical directory each time, until a
    /// scan-only entry in a later, distinct directory dropped
    /// out to the `xdg-open` fallback (dropping the macro's
    /// arguments). The aliases themselves are not duplicates
    /// to skip: an entry under an alias has its own derived
    /// ID (`alias3-filler-0.desktop`), and the first alias in
    /// sorted order wins the basename fallback, so a repeat
    /// visit must still be walked under its own prefix — it
    /// just must not re-charge the scan budget for entries
    /// already examined.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_desktop_subdir_aliases_do_not_multiply_scan_budget() {
        let dir = std::env::temp_dir().join(format!(
            "openrecorder-desktop-subdir-alias-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let share = dir.join("share");
        let apps = share.join("applications");
        let real = apps.join("real");
        std::fs::create_dir_all(&real).unwrap();
        for i in 0..8 {
            std::fs::write(
                real.join(format!("filler-{i}.desktop")),
                b"[Desktop Entry]\n",
            )
            .unwrap();
        }
        for i in 1..=4 {
            std::os::unix::fs::symlink(&real, apps.join(format!("alias{i}"))).unwrap();
        }
        let other = dir.join("other");
        let nested = other.join("applications/foo/bar.desktop");
        std::fs::create_dir_all(nested.parent().unwrap()).unwrap();
        std::fs::write(&nested, b"[Desktop Entry]\n").unwrap();

        // One physical scan examines the root (5 entries), the
        // aliased directory once (8) and the nested lookup in
        // `other` (2), so a budget of 20 reaches the nested
        // entry only if the four alias visits do not each
        // re-scan and re-charge the same directory.
        let data_dirs = vec![share.clone(), other.clone()];
        let mut budget = 20;
        assert_eq!(
            find_desktop_file_with_budget("foo-bar.desktop", &data_dirs, &mut budget),
            Some(nested)
        );
        // ID derivation through an alias is preserved: the
        // entry is found under the alias's own derived ID,
        // reported through the alias path.
        assert_eq!(
            find_desktop_file("alias3-filler-0.desktop", &data_dirs),
            Some(apps.join("alias3/filler-0.desktop"))
        );
        assert_eq!(
            find_desktop_file("real-filler-0.desktop", &data_dirs),
            Some(real.join("filler-0.desktop"))
        );
        // Basename fallback precedence is preserved: the first
        // subdirectory in sorted order (`alias1`) wins.
        assert_eq!(
            find_desktop_file("filler-0.desktop", &data_dirs),
            Some(apps.join("alias1/filler-0.desktop"))
        );

        // A symlink cycle back to the root terminates, and an
        // entry reached through the cycle still resolves under
        // its cycle-derived ID.
        let cyc = dir.join("cyc");
        let cyc_apps = cyc.join("applications");
        std::fs::create_dir_all(cyc_apps.join("foo")).unwrap();
        std::fs::write(cyc_apps.join("foo/bar.desktop"), b"[Desktop Entry]\n").unwrap();
        std::os::unix::fs::symlink(&cyc_apps, cyc_apps.join("self")).unwrap();
        assert_eq!(
            find_desktop_file("self-foo-bar.desktop", std::slice::from_ref(&cyc)),
            Some(cyc_apps.join("self/foo/bar.desktop"))
        );
        assert_eq!(
            find_desktop_file("missing.desktop", std::slice::from_ref(&cyc)),
            None
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression: each `mimeapps.list` was bounded only on its
    /// own (1 MB), while one OPEN FILE resolution probes up to
    /// ~2210 of them (65 config + 65 data directories, each with
    /// up to 16 desktop-specific prefixes plus the plain file),
    /// so a directory set full of just-under-cap lists made
    /// playback read and parse gigabytes before falling back.
    /// The reads now share one total budget in precedence
    /// order: a list that no longer fits the remaining budget
    /// is skipped whole (like an oversized list always was),
    /// a later list that does fit still contributes, and the
    /// same path probed twice is read once.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_mimeapps_list_reads_share_one_budget() {
        let dir = std::env::temp_dir().join(format!(
            "openrecorder-mimeapps-budget-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Six lists of exactly 900_000 bytes each (under the
        // per-file cap), each naming its own candidate: four
        // fit the shared 4_000_000-byte budget, the rest do
        // not fit what remains and are skipped whole.
        let mut lists = Vec::new();
        for i in 0..6 {
            let mut body =
                format!("[Added Associations]\napplication/x-test=candidate-{i}.desktop;\n#");
            body.push_str(&"x".repeat(900_000 - body.len() - 1));
            body.push('\n');
            assert_eq!(body.len(), 900_000);
            let path = dir.join(format!("list-{i}.list"));
            std::fs::write(&path, body).unwrap();
            lists.push(path);
        }
        let small = dir.join("small.list");
        std::fs::write(
            &small,
            "[Added Associations]\napplication/x-test=small.desktop;\n",
        )
        .unwrap();
        // The first list probed three times (a config dir that
        // is also a data dir's `applications/`, say) is read
        // once, so the budget still reaches the fourth list;
        // the fifth and sixth are skipped whole, and the small
        // list after them still fits the remainder.
        let mut files = vec![lists[0].clone(), lists[0].clone(), lists[0].clone()];
        files.extend(lists.iter().skip(1).cloned());
        files.push(small.clone());
        assert_eq!(
            added_association_ids("application/x-test", &files),
            vec![
                "candidate-0.desktop".to_string(),
                "candidate-1.desktop".to_string(),
                "candidate-2.desktop".to_string(),
                "candidate-3.desktop".to_string(),
                "small.desktop".to_string(),
            ]
        );
        // A lone legitimate list is unaffected.
        assert_eq!(
            added_association_ids("application/x-test", &[small]),
            vec!["small.desktop".to_string()]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression: each candidate `.desktop` entry was bounded
    /// only on its own (1 MB), while one OPEN FILE resolution
    /// tries up to 16 `[Added Associations]` candidates in
    /// order, so a run of just-under-cap entries that each
    /// decline (hidden, stale, …) made playback read and parse
    /// up to ~16 MB before reaching a usable entry or the
    /// `xdg-open` fallback — and the same entry reached via
    /// two IDs (exact derived ID and basename) was read again.
    /// The entry reads now share one total budget in candidate
    /// order, like the `mimeapps.list` reads: an entry that no
    /// longer fits the remaining budget is skipped whole, a
    /// later entry that does fit still launches, and the same
    /// path tried twice is read once.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_desktop_entry_reads_share_one_budget() {
        use std::ffi::OsString;
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "openrecorder-desktop-entry-budget-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let write_exe = |name: &str| {
            let path = dir.join(name);
            std::fs::write(&path, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        };
        let large_bin = write_exe("large-editor");
        let small_bin = write_exe("small-editor");
        // Entries of exactly 900_000 bytes (under the per-file
        // cap): four fit the shared 4_000_000-byte budget, a
        // fifth does not fit what remains.
        let write_large_entry = |name: &str, program: &std::path::Path, hidden: bool| {
            let mut body = format!(
                "[Desktop Entry]\nType=Application\nExec={} %f\nHidden={hidden}\n#",
                program.display()
            );
            body.push_str(&"x".repeat(900_000 - body.len() - 1));
            body.push('\n');
            assert_eq!(body.len(), 900_000);
            let path = dir.join(name);
            std::fs::write(&path, body).unwrap();
            path
        };
        let declining: Vec<_> = (0..4)
            .map(|i| write_large_entry(&format!("declining-{i}.desktop"), &large_bin, true))
            .collect();
        let large_good = write_large_entry("large-good.desktop", &large_bin, false);
        let small_good = dir.join("small-good.desktop");
        std::fs::write(
            &small_good,
            format!(
                "[Desktop Entry]\nType=Application\nExec={} %f\n",
                small_bin.display()
            ),
        )
        .unwrap();
        let target = AssociatedTarget {
            file: OsString::from("/home/u/notes.txt"),
            uri: file_uri(std::path::Path::new("/home/u/notes.txt")),
        };
        let extra = vec!["--line".to_string()];
        let launch_program = |paths: &[std::path::PathBuf]| {
            first_usable_associated_launch(paths, Some(&target), &extra, &dir, None)
                .map(|launch| launch.argv[0].clone())
        };
        // A lone large-but-legitimate entry still resolves, and
        // so does one behind a single declining entry.
        assert_eq!(
            launch_program(std::slice::from_ref(&large_good)),
            Some(large_bin.clone().into_os_string())
        );
        assert_eq!(
            launch_program(&[declining[0].clone(), large_good.clone()]),
            Some(large_bin.clone().into_os_string())
        );
        // Four declining entries spend most of the budget: the
        // large usable entry behind them no longer fits and is
        // skipped whole, while the small usable entry after it
        // still fits the remainder and launches.
        let mut paths = declining.clone();
        paths.push(large_good.clone());
        paths.push(small_good);
        assert_eq!(launch_program(&paths), Some(small_bin.into_os_string()));
        // The same declining path reached via several IDs is
        // read once, so it cannot spend the budget by itself:
        // the large usable entry behind the repeats resolves.
        let repeated = vec![
            declining[0].clone(),
            declining[0].clone(),
            declining[0].clone(),
            declining[0].clone(),
            large_good,
        ];
        assert_eq!(launch_program(&repeated), Some(large_bin.into_os_string()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression: the `mimeapps.list` reads and the candidate
    /// `.desktop` entry reads each had their own 4 MB total
    /// budget, so one `[Added Associations]` resolution could
    /// read ~8 MB aggregate before launching or falling back.
    /// Both phases now share one total budget per resolution,
    /// `mimeapps.list` first (precedence order unchanged): a
    /// large entry that no longer fits what the lists left is
    /// skipped whole, and a later small entry still launches.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_association_reads_share_one_total_budget() {
        use std::ffi::OsString;
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "openrecorder-association-total-budget-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let write_exe = |name: &str| {
            let path = dir.join(name);
            std::fs::write(&path, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        };
        let large_bin = write_exe("large-editor");
        let small_bin = write_exe("small-editor");
        // Four lists of exactly 900_000 bytes spend 3_600_000
        // of the shared 4_000_000-byte budget, leaving 400_000.
        let mut lists = Vec::new();
        for i in 0..4 {
            let mut body =
                format!("[Added Associations]\napplication/x-test=candidate-{i}.desktop;\n#");
            body.push_str(&"x".repeat(900_000 - body.len() - 1));
            body.push('\n');
            assert_eq!(body.len(), 900_000);
            let path = dir.join(format!("list-{i}.list"));
            std::fs::write(&path, body).unwrap();
            lists.push(path);
        }
        // A usable entry of exactly 900_000 bytes no longer
        // fits the remainder; a small usable entry does.
        let mut body = format!(
            "[Desktop Entry]\nType=Application\nExec={} %f\n#",
            large_bin.display()
        );
        body.push_str(&"x".repeat(900_000 - body.len() - 1));
        body.push('\n');
        assert_eq!(body.len(), 900_000);
        let large_good = dir.join("large-good.desktop");
        std::fs::write(&large_good, body).unwrap();
        let small_good = dir.join("small-good.desktop");
        std::fs::write(
            &small_good,
            format!(
                "[Desktop Entry]\nType=Application\nExec={} %f\n",
                small_bin.display()
            ),
        )
        .unwrap();
        let target = AssociatedTarget {
            file: OsString::from("/home/u/notes.txt"),
            uri: file_uri(std::path::Path::new("/home/u/notes.txt")),
        };
        let extra = vec!["--line".to_string()];
        let mut read_budget = DESKTOP_ASSOCIATION_MAX_TOTAL_BYTES;
        let ids = added_association_ids_with_budget("application/x-test", &lists, &mut read_budget);
        assert_eq!(ids.len(), 4);
        assert_eq!(read_budget, 400_000);
        let launch = first_usable_associated_launch_with_budget(
            &[large_good, small_good],
            Some(&target),
            &extra,
            &dir,
            None,
            &mut read_budget,
        );
        assert_eq!(
            launch.map(|launch| launch.argv[0].clone()),
            Some(small_bin.into_os_string())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression: the association dedupe keyed on the lexical
    /// path only, so the same underlying file reached through
    /// symlink or hardlink aliases (a symlinked config/data
    /// directory, an entry installed under several names) was
    /// re-read and re-charged against the shared budget once
    /// per alias — enough aliases of one large list/entry
    /// spent the whole budget and pushed later, distinct
    /// candidates out of the resolution. Aliases of a file
    /// already read in the same phase are now dropped by
    /// file identity, keeping first-match order: a usable
    /// entry reached only through an alias still launches,
    /// and a dangling alias still just declines.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_association_aliases_are_read_once() {
        use std::ffi::OsString;
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "openrecorder-association-alias-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let write_padded = |path: &std::path::Path, head: String| {
            let mut body = head;
            body.push_str(&"x".repeat(900_000 - body.len() - 1));
            body.push('\n');
            assert_eq!(body.len(), 900_000);
            std::fs::write(path, body).unwrap();
        };
        // Four distinct 900_000-byte lists fit the shared
        // 4_000_000-byte budget; symlink and hardlink aliases
        // of the first list must not spend it again.
        let mut lists = Vec::new();
        for i in 0..4 {
            let path = dir.join(format!("list-{i}.list"));
            write_padded(
                &path,
                format!("[Added Associations]\napplication/x-test=candidate-{i}.desktop;\n#"),
            );
            lists.push(path);
        }
        let list_symlink = dir.join("sub/list-alias.list");
        std::os::unix::fs::symlink(&lists[0], &list_symlink).unwrap();
        let list_hardlink = dir.join("list-hardlink.list");
        std::fs::hard_link(&lists[0], &list_hardlink).unwrap();
        let small_list = dir.join("small.list");
        std::fs::write(
            &small_list,
            "[Added Associations]\napplication/x-test=small.desktop;\n",
        )
        .unwrap();
        let mut files = vec![lists[0].clone(), list_symlink, list_hardlink];
        files.extend(lists.iter().skip(1).cloned());
        files.push(small_list);
        assert_eq!(
            added_association_ids("application/x-test", &files),
            vec![
                "candidate-0.desktop".to_string(),
                "candidate-1.desktop".to_string(),
                "candidate-2.desktop".to_string(),
                "candidate-3.desktop".to_string(),
                "small.desktop".to_string(),
            ]
        );

        // The same for candidate entries: aliases of one large
        // declining entry are read once, so the large usable
        // entry behind them still fits the budget and wins
        // over the small one after it.
        let write_exe = |name: &str| {
            let path = dir.join(name);
            std::fs::write(&path, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        };
        let large_bin = write_exe("large-editor");
        let small_bin = write_exe("small-editor");
        let declining = dir.join("declining.desktop");
        write_padded(
            &declining,
            format!(
                "[Desktop Entry]\nType=Application\nExec={} %f\nHidden=true\n#",
                large_bin.display()
            ),
        );
        let declining_symlink = dir.join("sub/declining-alias.desktop");
        std::os::unix::fs::symlink(&declining, &declining_symlink).unwrap();
        let declining_hardlink = dir.join("declining-hardlink.desktop");
        std::fs::hard_link(&declining, &declining_hardlink).unwrap();
        let declining_symlink2 = dir.join("declining-alias2.desktop");
        std::os::unix::fs::symlink(&declining, &declining_symlink2).unwrap();
        let large_good = dir.join("large-good.desktop");
        write_padded(
            &large_good,
            format!(
                "[Desktop Entry]\nType=Application\nExec={} %f\n#",
                large_bin.display()
            ),
        );
        let small_good = dir.join("small-good.desktop");
        std::fs::write(
            &small_good,
            format!(
                "[Desktop Entry]\nType=Application\nExec={} %f\n",
                small_bin.display()
            ),
        )
        .unwrap();
        let target = AssociatedTarget {
            file: OsString::from("/home/u/notes.txt"),
            uri: file_uri(std::path::Path::new("/home/u/notes.txt")),
        };
        let extra = vec!["--line".to_string()];
        let launch_program = |paths: &[std::path::PathBuf]| {
            first_usable_associated_launch(paths, Some(&target), &extra, &dir, None)
                .map(|launch| launch.argv[0].clone())
        };
        assert_eq!(
            launch_program(&[
                declining,
                declining_symlink,
                declining_hardlink,
                declining_symlink2,
                large_good,
                small_good.clone(),
            ]),
            Some(large_bin.into_os_string())
        );
        // A usable entry reached only through a symlink alias
        // still launches, and a dangling alias before it still
        // just declines.
        let small_alias = dir.join("sub/small-alias.desktop");
        std::os::unix::fs::symlink(&small_good, &small_alias).unwrap();
        let dangling = dir.join("dangling.desktop");
        std::os::unix::fs::symlink(dir.join("missing.desktop"), &dangling).unwrap();
        assert_eq!(
            launch_program(&[dangling, small_alias]),
            Some(small_bin.into_os_string())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression: an associated entry's `Path=` working
    /// directory and `TryExec=` guard were ignored — the app
    /// launched in the recorder's directory, and launched at all
    /// even when the guard program was gone (the desktop treats
    /// such an entry as not installed). `Path=` now becomes the
    /// spawn working directory (plain and elevated), a stale
    /// guard or unusable `Path=` declines to the `xdg-open`
    /// fallback with a log line, and empty values configure
    /// nothing, matching the desktop's own parser.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_desktop_entry_path_and_try_exec_are_honoured() {
        use std::ffi::OsString;
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "openrecorder-desktop-path-tryexec-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let work = dir.join("work dir");
        let bin = dir.join("bin");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        let write_exe = |path: &std::path::Path, body: &str| {
            std::fs::write(path, body).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let editor_bin = bin.join("editor-bin");
        write_exe(&editor_bin, "#!/bin/sh\n");
        let guard = bin.join("guard-bin");
        write_exe(&guard, "#!/bin/sh\n");
        // A `.desktop` target resolves its own entry, so the
        // whole associated path runs without `xdg-mime`. The
        // escaped space pins `Path=`/`TryExec=` as plain keyfile
        // strings (`\s`), not Exec-style quoting.
        let entry = dir.join("app.desktop");
        let write_entry = |extra_keys: &str| {
            std::fs::write(
                &entry,
                format!(
                    "[Desktop Entry]\nExec={} %f\n{extra_keys}",
                    editor_bin.display()
                ),
            )
            .unwrap();
        };
        let path_var = std::env::join_paths([bin.as_path()]).unwrap();
        let resolve = |path_var: Option<&std::ffi::OsStr>| {
            associated_document_argv(&entry, "--line 42", &dir, path_var)
        };
        let expected_argv = vec![
            editor_bin.clone().into_os_string(),
            OsString::from("--line"),
            OsString::from("42"),
        ];

        // Valid absolute `Path=` (escaped space) + absolute
        // `TryExec=`: working directory carried through, plain
        // and elevated.
        write_entry(&format!(
            "Path={}\nTryExec={}\n",
            work.display().to_string().replace(' ', "\\s"),
            guard.display()
        ));
        let launch = resolve(None).expect("valid Path/TryExec resolves");
        assert_eq!(launch.argv, expected_argv);
        assert_eq!(launch.working_dir, Some(work.clone()));
        let document = OpenFilePlan::XdgOpen(dir.join("notes.txt"));
        assert_eq!(
            open_file_launch(&document, "--line 42", false, Some(launch.clone())),
            OpenFileLaunch::Associated(launch.clone())
        );
        assert_eq!(
            open_file_launch(&document, "--line 42", true, Some(launch)),
            OpenFileLaunch::Elevated {
                argv: vec![
                    OsString::from("pkexec"),
                    OsString::from("--keep-cwd"),
                    editor_bin.clone().into_os_string(),
                    OsString::from("--line"),
                    OsString::from("42"),
                ],
                working_dir: Some(work.clone()),
            }
        );

        // The spawn really runs in `Path=`, not the recorder's
        // directory.
        let pwd_out = dir.join("pwd");
        let probe = bin.join("pwd-probe");
        write_exe(&probe, &format!("#!/bin/sh\npwd > {}\n", pwd_out.display()));
        spawn_open_file_direct(&[probe.into_os_string()], Some(&work), false, &|| false).unwrap();
        let mut pwd = String::new();
        for _ in 0..100 {
            if let Ok(s) = std::fs::read_to_string(&pwd_out) {
                if !s.trim().is_empty() {
                    pwd = s.trim().to_string();
                    break;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(
            std::fs::canonicalize(&pwd).unwrap(),
            std::fs::canonicalize(&work).unwrap(),
            "associated spawn must run in the entry's Path="
        );

        // Relative `Path=` is taken against the working
        // directory; a bare `TryExec=` is searched in `PATH`
        // and a slashed relative one against the working
        // directory.
        write_entry("Path=work\\sdir\nTryExec=guard-bin\n");
        assert_eq!(
            resolve(Some(path_var.as_os_str())).map(|l| l.working_dir),
            Some(Some(work.clone()))
        );
        write_entry("TryExec=bin/guard-bin\n");
        assert!(resolve(None).is_some(), "relative TryExec resolves");
        // Empty values configure nothing.
        write_entry("Path=\nTryExec=\n");
        assert_eq!(
            resolve(None).map(|l| l.working_dir),
            Some(None),
            "empty Path=/TryExec= must not decline or redirect"
        );

        // Stale guards decline instead of launching: missing
        // absolute, bare name absent from `PATH`, and a present
        // but non-executable guard.
        let noexec_guard = bin.join("noexec-guard");
        std::fs::write(&noexec_guard, "plain text\n").unwrap();
        for keys in [
            format!("TryExec={}\n", dir.join("missing-guard").display()),
            "TryExec=missing-guard-bin\n".to_string(),
            format!("TryExec={}\n", noexec_guard.display()),
        ] {
            write_entry(&keys);
            assert_eq!(resolve(Some(path_var.as_os_str())), None, "{keys}");
        }
        // Unusable `Path=` declines instead of launching in the
        // wrong directory: missing, and a regular file.
        for keys in [
            format!("Path={}\n", dir.join("missing-dir").display()),
            format!("Path={}\n", editor_bin.display()),
        ] {
            write_entry(&keys);
            assert_eq!(resolve(None), None, "{keys}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A spec-correct `Exec=` value carries two escape layers:
    /// the keyfile string escapes (`\\` -> `\`, `\s` -> space,
    /// `\n`/`\t`/`\r`) apply first, then the Exec quoting rule
    /// (inside double quotes, `\"`, `` \` ``, `\$` and `\\`).
    /// The entry below is byte-for-byte what a conforming writer
    /// emits for the program path
    /// `/opt/a\b "q" $x `y` 100%f/app` — four backslashes for
    /// the literal one, `\\"`/`\\$`/`` \\` `` for quote/dollar/
    /// backtick, `%%` for the literal percent — and the reader
    /// must hand that exact path back, with `%f` still placing
    /// the document (the `%%f` in the path is not a field code).
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_desktop_entry_launch_undoes_both_exec_escape_layers() {
        use std::ffi::OsString;
        let dir = std::env::temp_dir().join(format!(
            "openrecorder-desktop-exec-escapes-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = AssociatedTarget {
            file: OsString::from("/home/u/notes.txt"),
            uri: file_uri(std::path::Path::new("/home/u/notes.txt")),
        };
        let write_entry = |rel: &str, body: &str| {
            let path = dir.join(rel);
            std::fs::write(&path, body).unwrap();
            path
        };

        let entry = write_entry(
            "quoted.desktop",
            "[Desktop Entry]\nExec=\"/opt/a\\\\\\\\b \\\\\"q\\\\\" \\\\$x \\\\`y\\\\` 100%%f/app\" %f\n",
        );
        assert_eq!(
            desktop_entry_launch(&entry, Some(&target), &[], std::path::Path::new("/"), None)
                .map(|launch| launch.argv),
            Some(vec![
                OsString::from("/opt/a\\b \"q\" $x `y` 100%f/app"),
                OsString::from("/home/u/notes.txt"),
            ])
        );

        // Name/Icon are plain keyfile strings: their escapes
        // undo once (`\s` is a space inside the value, `\\` one
        // backslash), and `%%`/`%F`/`%U` expand as field codes.
        let named = write_entry(
            "named.desktop",
            "[Desktop Entry]\nName=My\\sApp\nIcon=/opt/a\\\\b.png\nExec=app %i %c %% %F\n",
        );
        assert_eq!(
            desktop_entry_launch(&named, Some(&target), &[], std::path::Path::new("/"), None)
                .map(|launch| launch.argv),
            Some(vec![
                OsString::from("app"),
                OsString::from("--icon"),
                OsString::from("/opt/a\\b.png"),
                OsString::from("My App"),
                OsString::from("%"),
                OsString::from("/home/u/notes.txt"),
            ])
        );

        // An invalid keyfile escape (`\"` with a single
        // backslash) or an unterminated quote cannot be read
        // faithfully: decline so the caller falls back.
        for (rel, body) in [
            (
                "bad-escape.desktop",
                "[Desktop Entry]\nExec=app \\\"oops\\\" %f\n",
            ),
            (
                "unterminated.desktop",
                "[Desktop Entry]\nExec=app \"oops %f\n",
            ),
        ] {
            let path = write_entry(rel, body);
            assert_eq!(
                desktop_entry_launch(&path, Some(&target), &[], std::path::Path::new("/"), None)
                    .map(|launch| launch.argv),
                None,
                "{rel} must decline"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression: the association lookup bounded only
    /// `mimeapps.list` by metadata length — a FIFO there reports
    /// length 0, so the read blocked playback indefinitely — and
    /// the `.desktop` entry itself was read whole with no bound
    /// at all, so an oversized entry loaded entirely and a FIFO
    /// or device-symlink entry blocked or streamed without end
    /// during OPEN FILE. Both files must be regular and within
    /// the same cap, declining/skipping otherwise (the caller
    /// falls back to `xdg-open` / the next candidate).
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_desktop_association_files_are_bounded_regular_reads() {
        use std::os::unix::ffi::OsStrExt;
        let dir = std::env::temp_dir().join(format!(
            "openrecorder-desktop-bounded-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mkfifo = |path: &std::path::Path| {
            let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o644) }, 0);
        };

        // Oversized entry: valid Exec=, but past the cap.
        let big = dir.join("big.desktop");
        let mut body = String::from("[Desktop Entry]\n");
        while body.len() <= 1_000_000 {
            body.push_str("# padding padding padding padding\n");
        }
        body.push_str("Exec=/usr/bin/editor %f\n");
        std::fs::write(&big, body).unwrap();
        assert!(
            desktop_entry_launch(&big, None, &[], std::path::Path::new("/"), None).is_none(),
            "oversized desktop entry was read and launched"
        );

        // Non-regular entries decline instead of blocking/streaming.
        let fifo_entry = dir.join("fifo.desktop");
        mkfifo(&fifo_entry);
        assert!(
            desktop_entry_launch(&fifo_entry, None, &[], std::path::Path::new("/"), None).is_none(),
            "FIFO desktop entry was not declined"
        );
        let zero_entry = dir.join("zero.desktop");
        std::os::unix::fs::symlink("/dev/zero", &zero_entry).unwrap();
        assert!(
            desktop_entry_launch(&zero_entry, None, &[], std::path::Path::new("/"), None).is_none(),
            "device-symlink desktop entry was not declined"
        );

        // A FIFO mimeapps.list is skipped, not read; a regular
        // sibling still contributes its associations.
        let fifo_list = dir.join("fifo-mimeapps.list");
        mkfifo(&fifo_list);
        let good_list = dir.join("mimeapps.list");
        std::fs::write(
            &good_list,
            "[Added Associations]\napplication/x-test=good.desktop;\n",
        )
        .unwrap();
        assert_eq!(
            added_association_ids("application/x-test", &[fifo_list, good_list]),
            vec!["good.desktop".to_string()]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression: the bounded association read judged
    /// regular-file/size from path metadata and only then opened
    /// the path with a plain blocking open, so an entry swapped
    /// for a FIFO (or a symlink to one) between the check and the
    /// open parked OPEN FILE playback in the open forever — the
    /// metadata check cannot close that window, only a
    /// non-blocking open judged on the opened fd can. Flip the
    /// entry symlink between a regular file and a FIFO while
    /// readers hammer it; every read must answer (contents or
    /// decline) instead of parking.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_desktop_association_read_survives_fifo_swap() {
        use std::os::unix::ffi::OsStrExt;
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = std::env::temp_dir().join(format!(
            "openrecorder-desktop-fifo-swap-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let regular = dir.join("real.desktop");
        std::fs::write(&regular, "[Desktop Entry]\n").unwrap();
        let fifo = dir.join("fifo");
        let c_path = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o644) }, 0);
        let entry = dir.join("entry.desktop");
        std::os::unix::fs::symlink(&regular, &entry).unwrap();

        let done = std::sync::Arc::new(AtomicBool::new(false));
        let flipper = {
            let done = done.clone();
            let dir = dir.clone();
            let entry = entry.clone();
            let regular = regular.clone();
            let fifo = fifo.clone();
            std::thread::spawn(move || {
                let staging = dir.join("staging-link");
                let mut to_fifo = true;
                while !done.load(Ordering::Relaxed) {
                    let _ = std::fs::remove_file(&staging);
                    let target = if to_fifo { &fifo } else { &regular };
                    if std::os::unix::fs::symlink(target, &staging).is_ok() {
                        let _ = std::fs::rename(&staging, &entry);
                    }
                    to_fifo = !to_fifo;
                }
            })
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let readers: Vec<_> = (0..8)
            .map(|_| {
                let tx = tx.clone();
                let entry = entry.clone();
                std::thread::spawn(move || {
                    for _ in 0..5_000 {
                        match read_desktop_association_text(&entry) {
                            Some(text) => assert_eq!(text, "[Desktop Entry]\n"),
                            None => {}
                        }
                    }
                    let _ = tx.send(());
                })
            })
            .collect();
        drop(tx);
        let mut finished = 0;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while finished < readers.len() {
            match rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())) {
                Ok(()) => finished += 1,
                Err(_) => break,
            }
        }
        done.store(true, Ordering::Relaxed);
        let _ = flipper.join();
        assert_eq!(
            finished,
            readers.len(),
            "association read parked on a swapped-in FIFO ({finished}/{} readers finished)",
            readers.len()
        );
        for reader in readers {
            reader.join().unwrap();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression: `$XDG_DATA_DIRS` was honoured without bound,
    /// so a huge value made every association lookup stat (and
    /// scan) thousands of directories during OPEN FILE playback.
    /// The honoured entries are capped at a generous bound with
    /// duplicates dropped, precedence and the per-user data home
    /// preserved; a normal value is unchanged.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_xdg_data_dirs_are_bounded() {
        let home = std::path::PathBuf::from("/home/u/.local/share");
        let mut entries: Vec<String> = vec![home.display().to_string()];
        entries.extend((0..5_000).map(|i| format!("/data/{i}")));
        entries.push("/data/0".to_string());
        entries.push("relative/dir".to_string());
        let value = std::ffi::OsString::from(entries.join(":"));
        let dirs = xdg_dirs_from(Some(home.clone()), Some(&value), &[]);
        assert_eq!(dirs.first(), Some(&home), "data home keeps precedence");
        assert_eq!(
            dirs.len(),
            1 + XDG_DIRS_MAX_DIRS,
            "honoured XDG dirs unbounded: {} dirs",
            dirs.len()
        );
        assert_eq!(
            dirs.iter().filter(|d| *d == &home).count(),
            1,
            "duplicate dirs must be dropped"
        );
        // The earliest entries win the budget, in listed order;
        // the duplicate of the data home consumed none of it.
        assert_eq!(dirs[1], std::path::PathBuf::from("/data/0"));
        assert_eq!(
            dirs[XDG_DIRS_MAX_DIRS],
            std::path::PathBuf::from(format!("/data/{}", XDG_DIRS_MAX_DIRS - 1))
        );
        // A duplicate flood cannot consume the scan either: the
        // first unique dir after thousands of repeats is past
        // the scanned-entries bound and is not honoured.
        let mut flood: Vec<String> = vec!["/data/dup".to_string(); XDG_DIRS_MAX_ENTRIES + 10];
        flood.push("/data/late".to_string());
        let flood = std::ffi::OsString::from(flood.join(":"));
        let dirs = xdg_dirs_from(None, Some(&flood), &[]);
        assert_eq!(dirs, vec![std::path::PathBuf::from("/data/dup")]);
        // Normal values are unchanged, defaults included.
        let normal = std::ffi::OsString::from("/usr/local/share:/usr/share");
        assert_eq!(
            xdg_dirs_from(Some(home.clone()), Some(&normal), &[]),
            vec![
                home.clone(),
                std::path::PathBuf::from("/usr/local/share"),
                std::path::PathBuf::from("/usr/share"),
            ]
        );
        assert_eq!(
            xdg_dirs_from(
                Some(home.clone()),
                None,
                &["/usr/local/share", "/usr/share"]
            ),
            vec![
                home,
                std::path::PathBuf::from("/usr/local/share"),
                std::path::PathBuf::from("/usr/share"),
            ]
        );
    }

    /// Regression: the `PATH` searches behind OPEN FILE (bare
    /// program name, associated `Exec=` program, `TryExec=`
    /// guard) stat'ed every entry without bound, so a huge or
    /// duplicate-flooded `PATH` stalled playback probing dir
    /// after dir — repeatedly, once per resolution. The honoured
    /// entries are capped (256 unique dirs, 4096 entries scanned,
    /// matching the zenity probe in the UI crate): a program
    /// only reachable past the caps reads as not found, the same
    /// verdict as it being absent, while normal values keep
    /// first-match order, the empty-entry-means-cwd rule, and
    /// duplicates not consuming the unique budget.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_path_searches_are_bounded() {
        use std::os::unix::fs::PermissionsExt;
        let dir =
            std::env::temp_dir().join(format!("openrecorder-path-bounded-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cwd = dir.join("cwd");
        let bin = dir.join("bin");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(bin.join("sub")).unwrap();
        let write_exec = |p: &std::path::Path| {
            std::fs::write(p, "x").unwrap();
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        write_exec(&bin.join("tool"));
        write_exec(&bin.join("sub/guard-bin"));
        let bin = bin.display().to_string();

        // Past the unique-dir cap the program is not found, in
        // all three searches.
        let mut entries: Vec<String> = (0..PATH_SEARCH_MAX_DIRS + 44)
            .map(|i| format!("/nonexistent-omr-{i}"))
            .collect();
        entries.push(bin.clone());
        let flooded = std::ffi::OsString::from(entries.join(":"));
        assert_eq!(
            open_file_plan("tool", &cwd, Some(&flooded)),
            OpenFilePlan::XdgOpen(cwd.join("tool")),
            "OPEN FILE PATH search unbounded"
        );
        assert_eq!(
            resolve_associated_program(std::path::Path::new("tool"), &cwd, Some(&flooded)),
            None,
            "associated-program PATH search unbounded"
        );
        assert!(
            !try_exec_found(std::path::Path::new("sub/guard-bin"), &cwd, Some(&flooded)),
            "TryExec PATH search unbounded"
        );
        // A duplicate flood cannot consume the scan either: the
        // real dir after thousands of repeats is past the
        // scanned-entries bound and is not honoured.
        let mut entries = vec!["/nonexistent-omr-dup".to_string(); PATH_SEARCH_MAX_ENTRIES + 904];
        entries.push(bin.clone());
        let flooded = std::ffi::OsString::from(entries.join(":"));
        assert_eq!(
            resolve_associated_program(std::path::Path::new("tool"), &cwd, Some(&flooded)),
            None,
            "duplicate PATH flood unbounded"
        );

        // Duplicates within the scanned bound do not consume the
        // unique budget, and a normal search still resolves.
        let mut entries = vec!["/nonexistent-omr-dup".to_string(); PATH_SEARCH_MAX_DIRS + 44];
        entries.push(bin.clone());
        let path_var = std::ffi::OsString::from(entries.join(":"));
        assert_eq!(
            resolve_associated_program(std::path::Path::new("tool"), &cwd, Some(&path_var)),
            Some(std::ffi::OsString::from(format!("{bin}/tool")))
        );
        assert!(try_exec_found(
            std::path::Path::new("sub/guard-bin"),
            &cwd,
            Some(&path_var)
        ));
        // First match wins; a non-executable earlier entry does
        // not shadow an executable later one.
        let first = dir.join("first");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::write(first.join("tool"), "x").unwrap();
        let path_var = std::ffi::OsString::from(format!("{}:{bin}", first.display()));
        assert_eq!(
            resolve_associated_program(std::path::Path::new("tool"), &cwd, Some(&path_var)),
            Some(std::ffi::OsString::from(format!("{bin}/tool")))
        );
        write_exec(&first.join("tool"));
        assert_eq!(
            resolve_associated_program(std::path::Path::new("tool"), &cwd, Some(&path_var)),
            Some(first.join("tool").into_os_string())
        );
        // Empty and relative entries keep their `PATH` meaning
        // and order (the empty entry is the cwd, probed as the
        // bare name and absolutised by the callers); only exact
        // duplicates are dropped.
        let path_var = std::ffi::OsString::from(":/opt/bin:relative:/opt/bin::");
        assert_eq!(
            bounded_path_dirs(&path_var),
            vec![
                std::path::PathBuf::from(""),
                std::path::PathBuf::from("/opt/bin"),
                std::path::PathBuf::from("relative"),
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression, same lookup: `$XDG_CURRENT_DESKTOP` prefixes
    /// were honoured without bound, and each prefix multiplies
    /// the `mimeapps.list` files probed per directory, so a huge
    /// value multiplied the lookup's probes without end.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_desktop_prefixes_are_bounded() {
        let value = (0..5_000)
            .map(|i| format!("desktop{i}"))
            .collect::<Vec<_>>()
            .join(":");
        let prefixes = desktop_prefixes_from(&value);
        assert_eq!(prefixes.len(), DESKTOP_PREFIXES_MAX);
        assert_eq!(prefixes[0], "desktop0-");
        // Normal values are unchanged: order kept, case folded,
        // duplicates and path-shaped names dropped.
        assert_eq!(
            desktop_prefixes_from("ubuntu:GNOME:gnome:../escape:"),
            vec!["ubuntu-".to_string(), "gnome-".to_string()]
        );
        assert!(desktop_prefixes_from("").is_empty());
    }

    /// Field codes expand only outside quotes: a quoted code
    /// (`"%f"`, `"--file=%f"`, the quoted half of a mixed token)
    /// stays literal and does not place the document, so the
    /// document is appended before the extra arguments instead.
    /// `%%` is the exception — it collapses to one literal
    /// percent inside quotes too, which is how a quoted program
    /// path containing `%f` is written (`%%f`).
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_desktop_entry_launch_quoted_field_codes_stay_literal() {
        use std::ffi::OsString;
        let dir = std::env::temp_dir().join(format!(
            "openrecorder-desktop-quoted-field-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let entry = dir.join("quoted.desktop");
        let target = AssociatedTarget {
            file: OsString::from("/home/u/notes.txt"),
            uri: file_uri(std::path::Path::new("/home/u/notes.txt")),
        };
        let extra = vec!["--line".to_string(), "42".to_string()];
        // Rewrite the one entry per case; `%k` therefore always
        // expands to this same path. Expected argv is given
        // without the trailing extra arguments.
        let argv = |exec: &str| {
            std::fs::write(
                &entry,
                format!("[Desktop Entry]\nName=Editor\nIcon=editor-icon\nExec={exec}\n"),
            )
            .unwrap();
            desktop_entry_launch(
                &entry,
                Some(&target),
                &extra,
                std::path::Path::new("/"),
                None,
            )
            .map(|launch| launch.argv)
        };
        let expect = |items: &[&str]| {
            let mut argv: Vec<OsString> = items.iter().map(|item| OsString::from(*item)).collect();
            argv.push(OsString::from("--line"));
            argv.push(OsString::from("42"));
            Some(argv)
        };
        let file = "/home/u/notes.txt";
        let uri = "file:///home/u/notes.txt";

        // Every recognised code quoted whole stays literal —
        // including `%i` (no `--icon` pair) and the deprecated
        // codes (not removed) — and none of them places the
        // document, which is appended instead.
        assert_eq!(
            argv(r#"app "%f" "%F" "%u" "%U" "%i" "%c" "%k" "%d" "%D" "%n" "%N" "%v" "%m""#),
            expect(&[
                "app", "%f", "%F", "%u", "%U", "%i", "%c", "%k", "%d", "%D", "%n", "%N", "%v",
                "%m", file,
            ])
        );
        // Embedded codes: unquoted expands and places, quoted
        // stays literal; a mixed token expands only its
        // unquoted half, in either order.
        assert_eq!(
            argv("app --file=%f"),
            expect(&["app", "--file=/home/u/notes.txt"])
        );
        assert_eq!(
            argv(r#"app --file="%f""#),
            expect(&["app", "--file=%f", file])
        );
        assert_eq!(
            argv(r#"app "--file="%f"#),
            expect(&["app", "--file=/home/u/notes.txt"])
        );
        assert_eq!(argv(r#"app "%f"%u"#), expect(&["app", &format!("%f{uri}")]));
        assert_eq!(
            argv(r#"app %f"%u""#),
            expect(&["app", &format!("{file}%u")])
        );
        // A code split across the quote boundary expands in
        // neither direction: both characters must be unquoted.
        assert_eq!(argv(r#"app %"f" "%"f"#), expect(&["app", "%f", "%f", file]));
        // `%%` collapses inside and outside quotes and never
        // places the document; `%%%f` is `%%` plus a following
        // code, literal when quoted, expanded when not.
        assert_eq!(
            argv(r#"app "100%%" 100%% "%%f" %%f"#),
            expect(&["app", "100%", "100%", "%f", "%f", file])
        );
        assert_eq!(
            argv(r#"app "%%%f" %%%f"#),
            expect(&["app", "%%f", &format!("%{file}")])
        );
        // Unquoted deprecated codes still vanish, whole and
        // embedded; quoted embedded ones stay.
        assert_eq!(
            argv("app %d %D %n %N %v %m x%dy"),
            expect(&["app", "xy", file])
        );
        assert_eq!(argv(r#"app "x%dy""#), expect(&["app", "x%dy", file]));
        // Unquoted `%i`/`%c`/`%k` still expand; unknown codes
        // and a lone percent stay literal either way.
        assert_eq!(
            argv("app %i x%iy %c %k"),
            expect(&[
                "app",
                "--icon",
                "editor-icon",
                "xeditor-icony",
                "Editor",
                entry.to_string_lossy().as_ref(),
                file,
            ])
        );
        assert_eq!(
            argv(r#"app "%x" %x "%" %"#),
            expect(&["app", "%x", "%x", "%", "%", file])
        );
        // Program position: a quoted code is a literal program
        // name and does not decline the entry (resolving that
        // name is the caller's check), while an unquoted code
        // there still declines to the `xdg-open` fallback.
        assert_eq!(argv(r#""%f" --flag"#), expect(&["%f", "--flag", file]));
        assert_eq!(argv(r#""/opt/%f/app" %u"#), expect(&["/opt/%f/app", uri]));
        assert_eq!(argv("%%f"), expect(&["%f", file]));
        assert_eq!(argv(r#""%%f""#), expect(&["%f", file]));
        for exec in ["app%f --flag", r#""app"%f"#, r#"%f"app""#] {
            assert_eq!(argv(exec), None, "{exec} must decline");
        }
        // No document to substitute: the unquoted code vanishes
        // as before, the quoted one still reaches the program.
        std::fs::write(&entry, "[Desktop Entry]\nExec=app \"%f\" %u\n").unwrap();
        assert_eq!(
            desktop_entry_launch(&entry, None, &extra, std::path::Path::new("/"), None)
                .map(|launch| launch.argv),
            expect(&["app", "%f"])
        );
        // An unterminated quote around a code still declines.
        assert_eq!(argv(r#"app "%f"#), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Tokenizer edges around the two escape layers. The raw
    /// strings are the exact bytes of the `Exec=` value in the
    /// file, as a conforming writer emits them.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_desktop_exec_tokenizer_edges() {
        let tokens = |exec: &str| {
            tokenize_desktop_exec(exec)
                .map(|tokens| tokens.iter().map(|token| token.text()).collect::<Vec<_>>())
        };
        let some = |items: &[&str]| {
            Some(
                items
                    .iter()
                    .map(|item| item.to_string())
                    .collect::<Vec<_>>(),
            )
        };
        // Four backslashes in the file are one literal
        // backslash in the argument; eight are two.
        assert_eq!(
            tokens(r#""/opt/a\\\\b/app" %f"#),
            some(&[r"/opt/a\b/app", "%f"])
        );
        assert_eq!(
            tokens(r#""/opt/a\\\\\\\\b/app" %f"#),
            some(&[r"/opt/a\\b/app", "%f"])
        );
        // Keyfile `\n`/`\t` inside quotes are the control
        // characters themselves; `\\n` in the file is a literal
        // backslash followed by `n` (the Exec layer only escapes
        // `"`, backtick, `$` and `\`).
        assert_eq!(tokens(r#""/opt/a\nb\tc/app""#), some(&["/opt/a\nb\tc/app"]));
        assert_eq!(tokens(r#""/opt/a\\nb/app""#), some(&[r"/opt/a\nb/app"]));
        // Outside quotes the keyfile layer still applies first:
        // `\s`/`\t` become separators, while a backslash (from
        // `\\` in the file) stays literal instead of escaping
        // the next character shell-style.
        assert_eq!(tokens(r"foo\sbar %f"), some(&["foo", "bar", "%f"]));
        assert_eq!(tokens(r"foo\tbar"), some(&["foo", "bar"]));
        assert_eq!(tokens(r"foo\\bar %f"), some(&[r"foo\bar", "%f"]));
        // Empty quotes are an empty argument, quotes can group
        // part of a token, and single quotes group nothing.
        assert_eq!(tokens(r#"app "" %f"#), some(&["app", "", "%f"]));
        assert_eq!(tokens(r#"app a"b c"d"#), some(&["app", "ab cd"]));
        assert_eq!(tokens("app 'a b' %f"), some(&["app", "'a", "b'", "%f"]));
        // Only space/tab/newline/CR separate arguments; other
        // Unicode spaces are ordinary characters.
        assert_eq!(tokens("app a\u{a0}b"), some(&["app", "a\u{a0}b"]));
        // Unreadable values decline: invalid keyfile escapes
        // and an unterminated quote.
        assert_eq!(tokens(r#"app \"oops\""#), None);
        assert_eq!(tokens(r"app \$HOME"), None);
        assert_eq!(tokens(r"app foo\"), None);
        assert_eq!(tokens(r#"app "oops"#), None);
        assert_eq!(tokens(""), some(&[]));
    }

    /// Regression: an elevated shebang-less script was handed to
    /// `pkexec` verbatim and died ENOEXEC inside it (the
    /// unprivileged arm's `/bin/sh` retry cannot happen there),
    /// so the macro silently never ran it. It now routes through
    /// `/bin/sh` with arguments intact; shebang scripts and
    /// binaries still exec directly under `pkexec`.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_open_file_admin_shebangless_script_runs_via_sh() {
        use std::ffi::OsString;
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "openrecorder-open-admin-enoexec-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, bytes: &[u8]| {
            let p = dir.join(name);
            std::fs::write(&p, bytes).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            OpenFilePlan::Direct(p)
        };

        let script = write("no-shebang", b"echo \"$1\"\n");
        let script_path = match &script {
            OpenFilePlan::Direct(p) => p.clone().into_os_string(),
            _ => unreachable!(),
        };
        assert_eq!(
            open_file_launch(&script, "alpha \"beta gamma\"", true, None),
            OpenFileLaunch::Elevated {
                argv: vec![
                    OsString::from("pkexec"),
                    OsString::from("--keep-cwd"),
                    OsString::from("/bin/sh"),
                    script_path,
                    OsString::from("alpha"),
                    OsString::from("beta gamma"),
                ],
                working_dir: None,
            }
        );
        // Unprivileged arm unchanged: direct spawn, ENOEXEC retry
        // at spawn time.
        assert!(matches!(
            open_file_launch(&script, "", false, None),
            OpenFileLaunch::Direct(_)
        ));

        for (name, bytes) in [
            ("with-shebang", &b"#!/bin/sh\necho hi\n"[..]),
            ("binary", &b"\x7fELF\x02\x01\x01\0"[..]),
        ] {
            let plan = write(name, bytes);
            let argv = match open_file_launch(&plan, "", true, None) {
                OpenFileLaunch::Elevated { argv, .. } => argv,
                other => panic!("expected Elevated, got {other:?}"),
            };
            assert_eq!(argv.len(), 3, "{name}: no /bin/sh wrapper: {argv:?}");
            assert_eq!(argv[0], OsString::from("pkexec"));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A launcher that fails immediately surfaces the failure, and
    /// one still running at the deadline is left alive (it has
    /// handed off to a foreground app), not killed.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_run_launcher_surfaces_failure_and_never_kills() {
        let mut fail = std::process::Command::new("/bin/sh");
        fail.args(["-c", "exit 3"]);
        assert!(run_launcher(fail, std::time::Duration::from_secs(5)).is_err());

        let dir =
            std::env::temp_dir().join(format!("openrecorder-launcher-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let pid_file = dir.join("pid");
        let mut slow = std::process::Command::new("/bin/sh");
        slow.args(["-c", &format!("echo $$ > {}; sleep 30", pid_file.display())]);
        let started = std::time::Instant::now();
        assert!(run_launcher(slow, std::time::Duration::from_millis(200)).is_ok());
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        let pid = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .to_string();
        assert!(
            std::path::Path::new(&format!("/proc/{pid}")).exists(),
            "launcher child (pid {pid}) was killed at the deadline"
        );
        let _ = std::process::Command::new("kill").arg(&pid).status();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Stop during the launcher wait abandons it promptly (the
    /// 5 s bound must not hold playback finish) and, like the
    /// deadline, never kills the launcher child.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_run_launcher_stop_abandons_wait_without_killing() {
        let dir =
            std::env::temp_dir().join(format!("openrecorder-launcher-stop-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let pid_file = dir.join("pid");
        let mut slow = std::process::Command::new("/bin/sh");
        slow.args(["-c", &format!("echo $$ > {}; sleep 30", pid_file.display())]);
        let stopped = Arc::new(AtomicBool::new(false));
        let stopper = {
            let stopped = Arc::clone(&stopped);
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(150));
                stopped.store(true, Ordering::SeqCst);
            })
        };
        let started = std::time::Instant::now();
        let stopped_flag = Arc::clone(&stopped);
        assert!(
            run_launcher_stoppable(slow, std::time::Duration::from_secs(5), &|| {
                stopped_flag.load(Ordering::SeqCst)
            })
            .is_ok()
        );
        let _ = stopper.join();
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "stop did not abandon the launcher wait: {:?}",
            started.elapsed()
        );
        let pid = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .to_string();
        assert!(
            std::path::Path::new(&format!("/proc/{pid}")).exists(),
            "launcher child (pid {pid}) was killed on stop"
        );
        let _ = std::process::Command::new("kill").arg(&pid).status();
        let _ = std::fs::remove_dir_all(&dir);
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
