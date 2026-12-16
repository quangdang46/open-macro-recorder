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

/// Split out with the prompt writer injected so tests can drive a
/// failing stderr. The prompt write is lossy: `eprint!` panics on a
/// broken/full stderr (`--play` in a terminal whose stderr was
/// redirected to a closed pipe or `/dev/full`), which surfaced as
/// "Error executing command …: unknown panic" and aborted the
/// prompt command instead of just asking unseen.
fn read_prompt_line_to(
    prompt: &str,
    stdin: &mut dyn BufRead,
    out: &mut dyn Write,
) -> Option<String> {
    let _ = write!(out, "{prompt}");
    let _ = out.flush();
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
            crate::err_line!("openrecorder: warning: could not open {url}: {e}");
        }
    }
    #[cfg(target_os = "linux")]
    fn open_url_checked(&self, url: &str) -> Result<(), String> {
        // `xdg-open` parses every `-*` argument as an option (it
        // has no `--` support): a dash-leading target that is a
        // real file opens via its absolute path, one that is not
        // is rejected here instead of failing as a launcher syntax
        // error (see `launcher_url_target`).
        let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        let target = crate::backends::launcher_url_target(url, &cwd)?;
        let mut cmd = std::process::Command::new("xdg-open");
        cmd.arg(&target);
        run_launcher(cmd, std::time::Duration::from_secs(5))
    }
    #[cfg(target_os = "linux")]
    fn open_file(&self, path: &str, arguments: &str, run_as_admin: bool) {
        // Playback `OPEN FILE` swallows launch failure (specified
        // `try { } catch { }`); keep it in the log instead of
        // dropping it entirely. The UI paths use the checked form
        // and show an error box.
        if let Err(e) = self.open_file_checked(path, arguments, run_as_admin) {
            crate::err_line!("openrecorder: warning: could not open {path}: {e}");
        }
    }
    #[cfg(target_os = "linux")]
    fn open_file_checked(
        &self,
        path: &str,
        arguments: &str,
        run_as_admin: bool,
    ) -> Result<(), String> {
        let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        let path_var = std::env::var_os("PATH");
        // Windows-authored `sub\prog` spelling: resolve to the real
        // file before planning, or the `\` reads as a bare name and
        // the launch misses (see `macro_path`).
        let resolved = crate::macro_path::resolve_existing(path);
        let plan = open_file_plan(&resolved, &cwd, path_var.as_deref());
        match open_file_launch(&plan, arguments, run_as_admin) {
            OpenFileLaunch::Direct(argv) => {
                let mut cmd = std::process::Command::new(&argv[0]);
                cmd.args(&argv[1..]);
                match spawn_detached_reaped(cmd) {
                    Ok(()) => Ok(()),
                    Err(e) if e.raw_os_error() == Some(libc::ENOEXEC) => {
                        // An executable file with no shebang (or a
                        // foreign-format binary): a POSIX shell runs
                        // it as a shell script, arguments included
                        // (the `execvp` ENOEXEC fallback). Handing it
                        // to `xdg-open` instead opened it in an editor
                        // / associated app and silently dropped the
                        // macro's arguments.
                        let shell_argv = enoexec_shell_argv(&argv);
                        let mut cmd = std::process::Command::new(&shell_argv[0]);
                        cmd.args(&shell_argv[1..]);
                        spawn_detached_reaped(cmd).map_err(|e| {
                            format!(
                                "could not run {} via /bin/sh: {e}",
                                argv[0].to_string_lossy()
                            )
                        })
                    }
                    Err(_) => {
                        // Interpreter/other spawn failure on a file the
                        // shell would still hand to an associated app.
                        let mut cmd = std::process::Command::new("xdg-open");
                        cmd.arg(&argv[0]);
                        run_launcher(cmd, std::time::Duration::from_secs(5))
                    }
                }
            }
            OpenFileLaunch::Elevated(argv) => {
                // `run_as_admin` must never silently degrade to an
                // unprivileged launch: if `pkexec` is missing or the
                // user declines the auth prompt, the target does not
                // run at all and the failure is reported.
                let mut cmd = std::process::Command::new(&argv[0]);
                cmd.args(&argv[1..]);
                // Only a spawn failure is knowable here: `pkexec`
                // stays alive for the program's lifetime, so a
                // declined auth prompt surfaces only as the reaper
                // thread's log line, not as this `Err`.
                spawn_detached_reaped_labelled(cmd, "elevated launch (pkexec)")
                    .map_err(|e| format!("elevated launch failed: {e}"))
            }
            OpenFileLaunch::XdgOpen(argv) => {
                // `xdg-open` has no way to forward `arguments` to the
                // associated app; opening the document/folder at all
                // beats the old direct-exec failure being swallowed.
                let mut cmd = std::process::Command::new(&argv[0]);
                cmd.args(&argv[1..]);
                run_launcher(cmd, std::time::Duration::from_secs(5))
            }
        }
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
        std::env::split_paths(v)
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
        // A scheme target (`mailto:…`, the one URL form with no
        // `/` to take the separator branch above) stays verbatim:
        // `xdg-open` dispatches it to the scheme handler, while
        // the absolutised spelling is just a missing file.
        let is_scheme = path.split_once(':').is_some_and(|(scheme, _)| {
            !scheme.is_empty()
                && scheme
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
                && scheme
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphabetic())
        });
        return OpenFilePlan::XdgOpen(if is_scheme {
            p.to_path_buf()
        } else {
            cwd.join(p)
        });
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

/// The concrete argv for a Linux `OPEN FILE` launch. Pure so the
/// admin mapping is unit-testable without spawning anything.
#[cfg(target_os = "linux")]
#[derive(Debug, PartialEq, Eq)]
enum OpenFileLaunch {
    /// Spawn the program directly (macro arguments forwarded,
    /// split quote-aware like .NET's `ParseArgumentsIntoList`).
    Direct(Vec<std::ffi::OsString>),
    /// `run_as_admin`: launch through `pkexec` (the polkit elevation
    /// prompt, the Linux analogue of the Windows `runas` verb). The
    /// document arm elevates `xdg-open` itself so the associated app
    /// runs elevated, matching `runas` on a document.
    Elevated(Vec<std::ffi::OsString>),
    /// Hand a document/folder to `xdg-open` (arguments cannot be
    /// forwarded through it and are dropped).
    XdgOpen(Vec<std::ffi::OsString>),
}

#[cfg(target_os = "linux")]
fn open_file_launch(plan: &OpenFilePlan, arguments: &str, run_as_admin: bool) -> OpenFileLaunch {
    use std::ffi::OsString;
    match plan {
        OpenFilePlan::Direct(program) => {
            let mut argv: Vec<OsString> = Vec::new();
            if run_as_admin {
                argv.push(OsString::from("pkexec"));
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
                OpenFileLaunch::Elevated(argv)
            } else {
                OpenFileLaunch::Direct(argv)
            }
        }
        OpenFilePlan::XdgOpen(target) => {
            if run_as_admin {
                OpenFileLaunch::Elevated(vec![
                    OsString::from("pkexec"),
                    OsString::from("xdg-open"),
                    target.clone().into_os_string(),
                ])
            } else {
                OpenFileLaunch::XdgOpen(vec![
                    OsString::from("xdg-open"),
                    target.clone().into_os_string(),
                ])
            }
        }
    }
}

/// Whether an executable file can only run via a shell: no `#!`
/// line and no binary format the kernel (or a `binfmt_misc`
/// handler) would accept, so a direct `execve` is ENOEXEC. Only
/// the elevated arm needs this up front — it cannot retry after
/// `pkexec` fails. A file with a NUL byte in its head is treated
/// as a binary and left for the kernel/`binfmt_misc`; an
/// unreadable or missing file is left alone too (the launch
/// reports that failure itself).
#[cfg(target_os = "linux")]
fn needs_shell_interpreter(program: &std::path::Path) -> bool {
    use std::io::Read;
    let Ok(mut file) = std::fs::File::open(program) else {
        return false;
    };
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

/// Spawn `cmd` and return immediately; a reaper thread waits on the
/// child so it does not linger as a zombie, but playback neither
/// blocks on it nor ever kills it.
#[cfg(target_os = "linux")]
fn spawn_detached_reaped(cmd: std::process::Command) -> Result<(), std::io::Error> {
    spawn_detached_reaped_inner(cmd, None)
}

/// Like [`spawn_detached_reaped`], but a nonzero exit is reported:
/// for the `pkexec` wrapper that means the auth prompt was declined
/// or elevation failed, which must not pass as a successful launch.
/// (The wrapper also propagates the program's own exit code, so the
/// wording stays neutral.)
#[cfg(target_os = "linux")]
fn spawn_detached_reaped_labelled(
    cmd: std::process::Command,
    label: &'static str,
) -> Result<(), std::io::Error> {
    spawn_detached_reaped_inner(cmd, Some(label))
}

#[cfg(target_os = "linux")]
fn spawn_detached_reaped_inner(
    mut cmd: std::process::Command,
    label: Option<&'static str>,
) -> Result<(), std::io::Error> {
    let mut child = cmd.spawn()?;
    std::thread::spawn(move || {
        if let Ok(status) = child.wait() {
            if let Some(label) = label {
                if !status.success() {
                    crate::err_line!("openrecorder: warning: {label} exited with {status}");
                }
            }
        }
    });
    Ok(())
}

/// Run a *launcher* (`xdg-open`): wait up to `timeout` so an
/// immediate launch failure (no handler, missing file) surfaces as
/// `Err` — a nonzero exit is a failure, not a success. A launcher
/// still running at the deadline has presumably handed off to a
/// foreground app: detach a reaper and report `Ok` rather than
/// killing the app the user just opened.
#[cfg(target_os = "linux")]
fn run_launcher(
    mut cmd: std::process::Command,
    timeout: std::time::Duration,
) -> Result<(), String> {
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => {
                return Err(format!("launcher exited with {status}"));
            }
            Ok(None) if std::time::Instant::now() < deadline => {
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
            // A zombie/dead process has exited — only its exit status
            // lingers until the parent reaps it, but `comm` stays
            // readable, so without this check `WAIT FOR PROCESS ...
            // disappear` hangs until the parent wait()s (never, for a
            // long-running parent that doesn't reap). An unreadable
            // stat keeps the process: dropping a live one on a
            // transient read failure is the worse error.
            if let Ok(stat) = std::fs::read(format!("/proc/{pid}/stat")) {
                if linux_process_state_is_dead(&stat) {
                    return None;
                }
            }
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

    /// `ShowMessage(text) => Console.WriteLine(text)`.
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
        // The elevated argv carries the absolute target too, so
        // neither `pkexec` nor `xdg-open` sees an option.
        let missing = open_file_plan("-missing.txt", &dir, Some(&path_var));
        assert_eq!(
            open_file_launch(&missing, "", true),
            OpenFileLaunch::Elevated(vec![
                OsString::from("pkexec"),
                OsString::from("xdg-open"),
                dir.join("-missing.txt").into_os_string(),
            ])
        );
        assert_eq!(
            open_file_launch(&missing, "", false),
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
    /// (the old behaviour: the flag was ignored on Linux).
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_open_file_admin_launch_uses_pkexec() {
        use std::ffi::OsString;
        let program = OpenFilePlan::Direct(std::path::PathBuf::from("/opt/my app/tool"));
        assert_eq!(
            open_file_launch(&program, "--flag \"a b\"", true),
            OpenFileLaunch::Elevated(vec![
                OsString::from("pkexec"),
                OsString::from("/opt/my app/tool"),
                OsString::from("--flag"),
                OsString::from("a b"),
            ])
        );
        assert_eq!(
            open_file_launch(&program, "--flag", false),
            OpenFileLaunch::Direct(vec![
                OsString::from("/opt/my app/tool"),
                OsString::from("--flag"),
            ])
        );
        let document = OpenFilePlan::XdgOpen(std::path::PathBuf::from("/home/u/notes.txt"));
        assert_eq!(
            open_file_launch(&document, "--ignored", true),
            OpenFileLaunch::Elevated(vec![
                OsString::from("pkexec"),
                OsString::from("xdg-open"),
                OsString::from("/home/u/notes.txt"),
            ])
        );
        assert_eq!(
            open_file_launch(&document, "", false),
            OpenFileLaunch::XdgOpen(vec![
                OsString::from("xdg-open"),
                OsString::from("/home/u/notes.txt"),
            ])
        );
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
            open_file_launch(&script, "alpha \"beta gamma\"", true),
            OpenFileLaunch::Elevated(vec![
                OsString::from("pkexec"),
                OsString::from("/bin/sh"),
                script_path,
                OsString::from("alpha"),
                OsString::from("beta gamma"),
            ])
        );
        // Unprivileged arm unchanged: direct spawn, ENOEXEC retry
        // at spawn time.
        assert!(matches!(
            open_file_launch(&script, "", false),
            OpenFileLaunch::Direct(_)
        ));

        for (name, bytes) in [
            ("with-shebang", &b"#!/bin/sh\necho hi\n"[..]),
            ("binary", &b"\x7fELF\x02\x01\x01\0"[..]),
        ] {
            let plan = write(name, bytes);
            let argv = match open_file_launch(&plan, "", true) {
                OpenFileLaunch::Elevated(argv) => argv,
                other => panic!("expected Elevated, got {other:?}"),
            };
            assert_eq!(argv.len(), 2, "{name}: no /bin/sh wrapper: {argv:?}");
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

    #[test]
    fn run_on_ui_thread_executes_inline() {
        let host = HeadlessHost::new();
        let ran = Arc::new(AtomicBool::new(false));
        let ran2 = ran.clone();
        host.run_on_ui_thread(Box::new(move || ran2.store(true, Ordering::SeqCst)));
        assert!(ran.load(Ordering::SeqCst));
    }
}
