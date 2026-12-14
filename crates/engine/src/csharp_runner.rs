//! `RUN CSHARP` execution via a `dotnet` subprocess (internal notes A1).
//!
//! The C# specified compiles the `CSharpCode` payload in-memory (CodeDom /
//! Roslyn) and invokes `Program.Main`. There is no Roslyn equivalent in
//! Rust, so when a .NET SDK is present this module shells out to it:
//! a throwaway SDK-style project is built in a temp dir and the produced
//! DLL is run, with stdio inherited so `Console` output and any GUI the
//! script opens behave like the in-process specified. Compile errors are
//! parsed back into the specified `"Line N: msg"` shape and surfaced
//! through the same `ShowMessage` channel the specified behaviour uses for compile
//! failures.
//!
//! When no usable `dotnet` is found the caller falls back to the honest
//! parse-but-error behaviour (A1 option 3): the playback host is told
//! execution is not supported in this build. Nothing here changes the
//! file format — `.mcr` content still round-trips byte-for-byte.
//!
//! Target framework selection: `dotnet --list-runtimes` is probed and
//! the newest installed runtime wins. If a `Microsoft.WindowsDesktop.App`
//! runtime is present the project targets `net<M>.0-windows` with
//! `UseWindowsForms` so the stock template (`MessageBox.Show`) and user
//! the desktop UI code compile; otherwise it targets plain `net<M>.0` and
//! the desktop UI references fail to compile with a clear `Line N` error
//! instead of silently doing something else.
//!
//! The probe and build are bounded (30 seconds / 5 minutes — a stuck
//! SDK or NuGet restore must not hang playback forever) and every phase
//! polls the playback stop flag, killing the child when playback stops,
//! mirroring the specified synchronous `Main` invocation on the
//! playback thread.

use std::fs::File;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Env var overriding the `dotnet` executable used for `RUN CSHARP`
/// (tests point it at a stub; users with an SDK off `PATH` can point it
/// at the real binary). Defaults to `"dotnet"`.
pub const DOTNET_ENV_VAR: &str = "OPENRECORDER_DOTNET";

/// Upper bound for the `dotnet build` phase. A restore that cannot finish
/// (offline first run, broken SDK) must not wedge playback forever; the
/// run phase has no wall-clock bound — like the specified synchronous
/// `Main` call, a user script may run as long as it likes, and playback
/// stop still kills it.
const BUILD_TIMEOUT: Duration = Duration::from_secs(300);

/// Upper bound for the `dotnet --list-runtimes` probe. Normally
/// sub-second; a broken/hung SDK must not wedge playback (and the
/// probe polls the stop flag like the other phases).
const PROBE_TIMEOUT: Duration = Duration::from_secs(30);

/// Poll interval while waiting on a `dotnet` child.
const POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Outcome of one `RUN CSHARP` execution attempt.
#[derive(Debug, PartialEq, Eq)]
pub enum RunCSharpOutcome {
    /// The script ran and `Main` returned 0.
    Executed,
    /// The build failed; the message is already in the specified
    /// `"Line N: msg"` shape (or a plain line when unparseable).
    CompileError(String),
    /// No usable `dotnet` executable/runtime was found.
    DotnetMissing,
    /// Playback was stopped while the child was running; the child was
    /// killed.
    Stopped,
    /// The script ran but `Main` exited non-zero (or was killed by a
    /// signal, reported as `-1`).
    NonZeroExit(i32),
    /// An infrastructure failure (temp dir, spawning, …) with a
    /// human-readable message for the `ShowMessage` channel.
    Error(String),
}

fn dotnet_exe() -> String {
    std::env::var(DOTNET_ENV_VAR).unwrap_or_else(|_| "dotnet".to_string())
}

/// The `dotnet` child currently running (probe/build/run) and the
/// throwaway project dir it owns, if any. Registered so the
/// interrupt path (`interrupt` module) can kill the child and
/// remove the temp dir when the process is SIGINT/SIGTERM'd or the
/// console is closed — without it the user's script kept running
/// as an orphan and the temp project leaked. One slot is enough:
/// playback runs one `RUN CSHARP` at a time.
static ACTIVE_CHILD: std::sync::Mutex<Option<(u32, Option<PathBuf>)>> = std::sync::Mutex::new(None);

fn register_active_child(pid: u32, temp_dir: Option<PathBuf>) {
    *ACTIVE_CHILD.lock().unwrap_or_else(|e| e.into_inner()) = Some((pid, temp_dir));
}

fn clear_active_child(pid: u32) {
    let mut slot = ACTIVE_CHILD.lock().unwrap_or_else(|e| e.into_inner());
    if slot.as_ref().map(|(p, _)| *p) == Some(pid) {
        *slot = None;
    }
}

/// Interrupt cleanup: kill the running `dotnet` child (hard kill —
/// a script ignoring SIGTERM must not outlive the recorder) and
/// remove its temp project. Called from the `interrupt` module on
/// the way out; also harmless when nothing is running.
pub(crate) fn interrupt_cleanup() {
    let active = ACTIVE_CHILD
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take();
    let Some((pid, temp_dir)) = active else {
        return;
    };
    kill_pid(pid);
    if let Some(dir) = temp_dir {
        // The just-killed child may still hold files open for a
        // moment (Windows DLL locks); retry briefly, then give up —
        // the process is exiting either way.
        for _ in 0..10 {
            if std::fs::remove_dir_all(&dir).is_ok() || !dir.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

#[cfg(unix)]
fn kill_pid(pid: u32) {
    // SAFETY: kill(2) on a pid we spawned and registered.
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGKILL);
    }
}

#[cfg(windows)]
fn kill_pid(pid: u32) {
    use windows::Win32::System::Threading::{OpenProcess, TerminateProcess, PROCESS_TERMINATE};
    // SAFETY: OpenProcess/TerminateProcess on a pid we spawned;
    // failure (already exited) is ignored.
    unsafe {
        if let Ok(handle) = OpenProcess(PROCESS_TERMINATE, false, pid) {
            let _ = TerminateProcess(handle, 1);
            let _ = windows::Win32::Foundation::CloseHandle(handle);
        }
    }
}

#[cfg(not(any(unix, windows)))]
fn kill_pid(_pid: u32) {}

/// Linux backstop for SIGKILL (which no handler can catch): the
/// child gets SIGTERM when the thread that spawned it dies, so a
/// `kill -9` of the recorder cannot orphan a running script
/// either. The temp dir still leaks in that case — nothing can
/// run cleanup after SIGKILL.
#[cfg(target_os = "linux")]
fn die_with_parent(cmd: &mut Command) {
    use std::os::unix::process::CommandExt as _;
    let parent_pid = std::process::id() as libc::pid_t;
    // SAFETY: pre_exec runs in the forked child before exec; prctl
    // + getppid + raise are all async-signal-safe. The getppid
    // recheck closes the race where the parent died between fork
    // and prctl (then PDEATHSIG would never fire).
    unsafe {
        cmd.pre_exec(move || {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            if libc::getppid() != parent_pid {
                libc::raise(libc::SIGTERM);
            }
            Ok(())
        });
    }
}

#[cfg(not(target_os = "linux"))]
fn die_with_parent(_cmd: &mut Command) {}

/// Spawn a `dotnet` phase child: install the interrupt handler,
/// arm the die-with-parent backstop, and register the child (with
/// its temp dir, when it has one) for interrupt cleanup. The
/// caller must `clear_active_child` once the child is waited on.
fn spawn_dotnet(cmd: &mut Command, temp_dir: Option<PathBuf>) -> std::io::Result<Child> {
    crate::interrupt::install();
    die_with_parent(cmd);
    let child = cmd.spawn()?;
    register_active_child(child.id(), temp_dir);
    Ok(child)
}

/// One installed .NET runtime: framework name + (major, minor) version.
#[derive(Debug, PartialEq, Eq, Clone)]
struct Runtime {
    framework: String,
    major: u32,
    minor: u32,
}

fn parse_runtime_line(line: &str) -> Option<Runtime> {
    // `Microsoft.NETCore.App 8.0.11 [/usr/share/dotnet/shared/...]`
    let mut parts = line.split_whitespace();
    let framework = parts.next()?.to_string();
    let version = parts.next()?;
    let mut nums = version.split('.');
    let major: u32 = nums.next()?.parse().ok()?;
    let minor: u32 = nums.next().unwrap_or("0").parse().ok()?;
    Some(Runtime {
        framework,
        major,
        minor,
    })
}

/// Pick the target framework from the installed runtimes: newest
/// `Microsoft.WindowsDesktop.App` (the desktop UI-capable) wins, else newest
/// `Microsoft.NETCore.App`. Returns `(tfm, use_windows_forms)`.
fn select_target_framework(runtimes: &[Runtime]) -> Option<(String, bool)> {
    let best = |framework: &str| {
        runtimes
            .iter()
            .filter(|r| r.framework == framework)
            .max_by_key(|r| (r.major, r.minor))
    };
    if let Some(r) = best("Microsoft.WindowsDesktop.App") {
        return Some((format!("net{}.{}-windows", r.major, r.minor), true));
    }
    best("Microsoft.NETCore.App").map(|r| (format!("net{}.{}", r.major, r.minor), false))
}

fn csproj(tfm: &str, use_windows_forms: bool) -> String {
    let winforms = if use_windows_forms {
        "    <UseWindowsForms>true</UseWindowsForms>\n"
    } else {
        ""
    };
    format!(
        "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <PropertyGroup>\n    <OutputType>Exe</OutputType>\n    <TargetFramework>{tfm}</TargetFramework>\n    <Nullable>disable</Nullable>\n    <ImplicitUsings>disable</ImplicitUsings>\n    <AssemblyName>run</AssemblyName>\n{winforms}  </PropertyGroup>\n</Project>\n"
    )
}

/// `dotnet build` diagnostics look like
/// the specification — extract the
/// `"Line N: msg"` form the specified behaviour reports. Lines that do not match
/// are kept verbatim (first 10) so nothing is silently swallowed.
fn parse_compile_errors(build_output: &str) -> Vec<String> {
    let mut errors: Vec<String> = Vec::new();
    for line in build_output.lines() {
        if errors.len() >= 10 {
            break;
        }
        let parsed = if let Some(rest) = line.split_once("): error ") {
            let line_no = rest
                .0
                .rsplit_once('(')
                .and_then(|(_, after)| after.split(',').next())
                .unwrap_or("?");
            let msg = rest.1.split_once(": ").map(|(_, m)| m).unwrap_or(rest.1);
            // MSBuild appends ` [<project path>]` to each diagnostic —
            // the throwaway temp-project path is noise for the user.
            let msg = match msg.rsplit_once(" [") {
                Some((head, tail)) if tail.ends_with(".csproj]") => head,
                _ => msg,
            };
            Some(format!("Line {line_no}: {msg}"))
        } else if line.contains("error") {
            Some(line.trim().to_string())
        } else {
            None
        };
        // `dotnet build` repeats every diagnostic in its failure
        // summary; show each distinct error once.
        if let Some(parsed) = parsed {
            if !errors.contains(&parsed) {
                errors.push(parsed);
            }
        }
    }
    errors
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn fresh_temp_dir() -> std::io::Result<PathBuf> {
    let dir = std::env::temp_dir().join(format!(
        "openrecorder-csharp-{}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed),
    ));
    std::fs::create_dir(&dir)?;
    Ok(dir)
}

enum WaitOutcome {
    Finished(std::process::ExitStatus),
    Stopped,
    TimedOut,
}

/// Wait on a child, polling the playback stop flag; kills the child on
/// stop or on `timeout` (when `Some`). The child is waited on afterwards
/// so no zombie is left behind.
fn wait_child(
    child: &mut Child,
    is_stopped: &dyn Fn() -> bool,
    timeout: Option<Duration>,
) -> WaitOutcome {
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return WaitOutcome::Finished(status),
            Ok(None) => {}
            Err(_) => return WaitOutcome::TimedOut,
        }
        if is_stopped() {
            let _ = child.kill();
            let _ = child.wait();
            return WaitOutcome::Stopped;
        }
        if let Some(t) = timeout {
            if start.elapsed() >= t {
                let _ = child.kill();
                let _ = child.wait();
                return WaitOutcome::TimedOut;
            }
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

fn dotnet_base(cmd: &str) -> Command {
    let mut c = Command::new(dotnet_exe());
    c.arg(cmd);
    // Keep a first-run SDK from stalling on telemetry / first-run
    // experience work; the build must stay local and offline (no
    // PackageReferences, so no restore network traffic either).
    c.env("DOTNET_CLI_TELEMETRY_OPTOUT", "1");
    c.env("DOTNET_NOLOGO", "1");
    c.env("DOTNET_SKIP_FIRST_RUN", "1");
    c
}

/// Execute one `RUN CSHARP` payload. See the module docs for the design.
pub fn run_csharp(code: &str, is_stopped: &dyn Fn() -> bool) -> RunCSharpOutcome {
    // Stop may have landed between the engine's command-boundary check
    // and this command — build/run nothing in that case.
    if is_stopped() {
        return RunCSharpOutcome::Stopped;
    }
    // 1. Probe runtimes — also proves `dotnet` exists and is runnable.
    // Spawn + poll (not `output()`): a hung probe must honour playback
    // stop and the probe timeout instead of wedging the worker thread.
    // `--list-runtimes` output is a few short lines, far under the pipe
    // buffer, so reading it after exit cannot deadlock in practice; a
    // spewing child is killed by the timeout.
    let mut probe = dotnet_base("--list-runtimes");
    probe.stdout(Stdio::piped()).stderr(Stdio::null());
    let mut probe_child = match spawn_dotnet(&mut probe, None) {
        Ok(child) => child,
        Err(_) => return RunCSharpOutcome::DotnetMissing,
    };
    let probe_pid = probe_child.id();
    let probe_outcome = wait_child(&mut probe_child, is_stopped, Some(PROBE_TIMEOUT));
    clear_active_child(probe_pid);
    let probe_stdout = match probe_outcome {
        WaitOutcome::Stopped => return RunCSharpOutcome::Stopped,
        WaitOutcome::TimedOut => {
            return RunCSharpOutcome::Error(
                "RUN CSHARP: dotnet probe timed out after 30 seconds".to_string(),
            )
        }
        WaitOutcome::Finished(status) if !status.success() => {
            return RunCSharpOutcome::DotnetMissing
        }
        WaitOutcome::Finished(_) => {
            use std::io::Read;
            let mut buf = Vec::new();
            if let Some(mut stdout) = probe_child.stdout.take() {
                let _ = stdout.read_to_end(&mut buf);
            }
            buf
        }
    };
    let runtimes: Vec<Runtime> = String::from_utf8_lossy(&probe_stdout)
        .lines()
        .filter_map(parse_runtime_line)
        .collect();
    let Some((tfm, use_windows_forms)) = select_target_framework(&runtimes) else {
        return RunCSharpOutcome::DotnetMissing;
    };

    // 2. Throwaway project.
    let dir = match fresh_temp_dir() {
        Ok(d) => d,
        Err(e) => {
            return RunCSharpOutcome::Error(format!(
                "RUN CSHARP: could not create temporary directory: {e}"
            ))
        }
    };
    let _cleanup = TempDirGuard { dir: dir.clone() };
    if let Err(e) = std::fs::write(dir.join("Program.cs"), code)
        .and_then(|()| std::fs::write(dir.join("run.csproj"), csproj(&tfm, use_windows_forms)))
    {
        return RunCSharpOutcome::Error(format!("RUN CSHARP: could not write project: {e}"));
    }

    // 3. Build, capturing diagnostics to a file (not a pipe — a chatty
    // build must not deadlock on a full pipe buffer while we poll).
    let log_path = dir.join("build.log");
    let log_file = match File::create(&log_path) {
        Ok(f) => f,
        Err(e) => {
            return RunCSharpOutcome::Error(format!("RUN CSHARP: could not create build log: {e}"))
        }
    };
    let log_out = match log_file.try_clone() {
        Ok(f) => f,
        Err(e) => {
            return RunCSharpOutcome::Error(format!(
                "RUN CSHARP: could not duplicate build log handle: {e}"
            ))
        }
    };
    let mut build = dotnet_base("build");
    build
        .args(["-c", "Release", "--nologo", "-v", "q"])
        .current_dir(&dir)
        .stdout(Stdio::from(log_out))
        .stderr(Stdio::from(log_file));
    let mut child = match spawn_dotnet(&mut build, Some(dir.clone())) {
        Ok(c) => c,
        Err(_) => return RunCSharpOutcome::DotnetMissing,
    };
    let build_pid = child.id();
    let build_outcome = wait_child(&mut child, is_stopped, Some(BUILD_TIMEOUT));
    clear_active_child(build_pid);
    match build_outcome {
        WaitOutcome::Stopped => return RunCSharpOutcome::Stopped,
        WaitOutcome::TimedOut => {
            return RunCSharpOutcome::Error(
                "RUN CSHARP: build timed out after 5 minutes".to_string(),
            )
        }
        WaitOutcome::Finished(status) if !status.success() => {
            let output = std::fs::read_to_string(&log_path).unwrap_or_default();
            let mut errors = parse_compile_errors(&output);
            if errors.is_empty() {
                errors.push(format!(
                    "RUN CSHARP: build failed (exit {})",
                    status.code().unwrap_or(-1)
                ));
            }
            return RunCSharpOutcome::CompileError(errors.join("\n"));
        }
        WaitOutcome::Finished(_) => {}
    }

    // 4. Run the built DLL with inherited stdio, like the specified
    // in-process `Main` (Console output visible, the desktop UI windows open).
    let dll = dir.join("bin").join("Release").join(&tfm).join("run.dll");
    let mut run = dotnet_base(&dll.to_string_lossy());
    run.current_dir(&dir);
    let mut child = match spawn_dotnet(&mut run, Some(dir.clone())) {
        Ok(c) => c,
        Err(_) => return RunCSharpOutcome::DotnetMissing,
    };
    let run_pid = child.id();
    let run_outcome = wait_child(&mut child, is_stopped, None);
    clear_active_child(run_pid);
    match run_outcome {
        WaitOutcome::Stopped => RunCSharpOutcome::Stopped,
        WaitOutcome::TimedOut => RunCSharpOutcome::Stopped, // unreachable: no timeout set
        WaitOutcome::Finished(status) if status.success() => RunCSharpOutcome::Executed,
        WaitOutcome::Finished(status) => RunCSharpOutcome::NonZeroExit(status.code().unwrap_or(-1)),
    }
}

/// Best-effort temp-dir removal on drop (a crashed build must not litter
/// `%TEMP%` with a project per `RUN CSHARP`).
struct TempDirGuard {
    dir: PathBuf,
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Serialises the env-mutating tests in this module (env vars are
    /// process-global; see `type_date_env.rs` for the same pattern).
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    /// RAII guard: sets an env var for the test, restores the old value
    /// (or unsets it) on drop.
    struct EnvGuard {
        key: &'static str,
        old: Option<String>,
    }

    impl EnvGuard {
        fn set(key: &'static str, value: &str) -> Self {
            let old = std::env::var(key).ok();
            std::env::set_var(key, value);
            EnvGuard { key, old }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match &self.old {
                Some(v) => std::env::set_var(self.key, v),
                None => std::env::remove_var(self.key),
            }
        }
    }

    #[test]
    fn parse_runtime_line_reads_framework_and_version() {
        let r = parse_runtime_line(
            "Microsoft.NETCore.App 8.0.11 [/usr/share/dotnet/shared/Microsoft.NETCore.App]",
        )
        .unwrap();
        assert_eq!(
            r,
            Runtime {
                framework: "Microsoft.NETCore.App".to_string(),
                major: 8,
                minor: 0,
            }
        );
        assert!(parse_runtime_line("garbage").is_none());
        assert!(parse_runtime_line("Microsoft.NETCore.App x.y.z").is_none());
    }

    #[test]
    fn select_target_framework_prefers_windowsdesktop() {
        let runtimes = vec![
            Runtime {
                framework: "Microsoft.NETCore.App".to_string(),
                major: 9,
                minor: 0,
            },
            Runtime {
                framework: "Microsoft.WindowsDesktop.App".to_string(),
                major: 8,
                minor: 0,
            },
        ];
        assert_eq!(
            select_target_framework(&runtimes),
            Some(("net8.0-windows".to_string(), true))
        );
        assert_eq!(
            select_target_framework(&runtimes[..1]),
            Some(("net9.0".to_string(), false))
        );
        assert_eq!(select_target_framework(&[]), None);
    }

    #[test]
    fn parse_compile_errors_extracts_line_and_message() {
        let out = "  Program.cs(3,5): error CS1002: ; expected\n\
                   Program.cs(7,1): error CS1513: } expected\n\
                   Build FAILED.\n";
        assert_eq!(
            parse_compile_errors(out),
            vec![
                "Line 3: ; expected".to_string(),
                "Line 7: } expected".to_string(),
            ]
        );
        assert!(parse_compile_errors("Build succeeded.\n").is_empty());
    }

    #[test]
    fn parse_compile_errors_dedupes_and_strips_project_suffix() {
        // Real `dotnet build -v q` prints each diagnostic once inline and
        // again in the failure summary, with a trailing ` [<project>]`
        // suffix — the user must see each error once, without the
        // throwaway temp-project path.
        let out = "  /tmp/x/Program.cs(3,5): error CS1002: ; expected [/tmp/x/run.csproj]\n\
                   Build FAILED.\n\
                   /tmp/x/Program.cs(3,5): error CS1002: ; expected [/tmp/x/run.csproj]\n\
                       0 Warning(s)\n\
                       1 Error(s)\n";
        assert_eq!(
            parse_compile_errors(out),
            vec!["Line 3: ; expected".to_string()]
        );
    }

    #[test]
    fn csproj_plain_and_winforms_shapes() {
        let plain = csproj("net8.0", false);
        assert!(plain.contains("<TargetFramework>net8.0</TargetFramework>"));
        assert!(!plain.contains("UseWindowsForms"));
        let wf = csproj("net9.0-windows", true);
        assert!(wf.contains("<TargetFramework>net9.0-windows</TargetFramework>"));
        assert!(wf.contains("<UseWindowsForms>true</UseWindowsForms>"));
    }

    /// Fake-`dotnet` stub tests — Unix only (the stub is a shell script).
    /// The stub honours `$STUB_MODE`:
    /// - `ok`: lists .NETCore 8.0, build creates both candidate DLLs and
    ///   exits 0, running a DLL appends `ran` to `$STUB_MARKER`.
    /// - `compile-error`: build prints a the specification error, exit 1.
    /// - `windowsdesktop`: lists WindowsDesktop 9.0 (+ .NETCore 9.0).
    /// - `sleep`: like `ok`, but running a DLL sleeps 30s (stop test).
    #[cfg(unix)]
    mod stub_tests {
        use super::*;
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::AtomicBool;

        const STUB: &str = r#"#!/bin/sh
# Fake dotnet for csharp_runner tests. See module docs in tests.
case "$1" in
  --list-runtimes)
    case "$STUB_MODE" in
      probe-sleep)
        sleep 8
        echo "Microsoft.NETCore.App 8.0.0 [/fake/shared/Microsoft.NETCore.App]"
        ;;
    esac
    case "$STUB_MODE" in
      windowsdesktop)
        echo "Microsoft.NETCore.App 9.0.0 [/fake/shared/Microsoft.NETCore.App]"
        echo "Microsoft.WindowsDesktop.App 9.0.0 [/fake/shared/Microsoft.WindowsDesktop.App]"
        ;;
      *) echo "Microsoft.NETCore.App 8.0.0 [/fake/shared/Microsoft.NETCore.App]" ;;
    esac
    ;;
  build)
    case "$STUB_MODE" in
      compile-error)
        echo "Program.cs(3,5): error CS1002: ; expected [$PWD/run.csproj]" >&2
        echo "Build FAILED." >&2
        echo "Program.cs(3,5): error CS1002: ; expected [$PWD/run.csproj]" >&2
        exit 1
        ;;
    esac
    mkdir -p bin/Release/net8.0 bin/Release/net9.0-windows
    touch bin/Release/net8.0/run.dll bin/Release/net9.0-windows/run.dll
    ;;
  *.dll)
    case "$STUB_MODE" in
      sleep) sleep 30 ;;
    esac
    echo "ran $1" >> "$STUB_MARKER"
    ;;
  *) exit 2 ;;
esac
"#;

        struct StubDotnet {
            dir: PathBuf,
            _lock: std::sync::MutexGuard<'static, ()>,
            _dotnet: EnvGuard,
            _mode: EnvGuard,
            _marker: EnvGuard,
        }

        impl StubDotnet {
            fn new(mode: &str) -> Self {
                let lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
                let dir = fresh_temp_dir().expect("stub temp dir");
                let exe = dir.join("dotnet");
                std::fs::write(&exe, STUB).unwrap();
                std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
                let marker = dir.join("marker");
                let dotnet = EnvGuard::set(DOTNET_ENV_VAR, exe.to_str().unwrap());
                let mode_guard = EnvGuard::set("STUB_MODE", mode);
                let marker_guard = EnvGuard::set("STUB_MARKER", marker.to_str().unwrap());
                StubDotnet {
                    dir,
                    _lock: lock,
                    _dotnet: dotnet,
                    _mode: mode_guard,
                    _marker: marker_guard,
                }
            }

            fn marker_contents(&self) -> String {
                std::fs::read_to_string(self.dir.join("marker")).unwrap_or_default()
            }
        }

        impl Drop for StubDotnet {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.dir);
            }
        }

        /// Interrupt path: a registered running child is killed
        /// and its temp project removed, instead of orphaning the
        /// script and leaking the directory (SIGTERM repro).
        #[cfg(unix)]
        #[test]
        fn interrupt_cleanup_kills_child_and_removes_temp() {
            let dir = fresh_temp_dir().expect("temp dir");
            std::fs::write(dir.join("Program.cs"), "x").unwrap();
            let mut child = Command::new("sleep").arg("30").spawn().unwrap();
            let pid = child.id();
            register_active_child(pid, Some(dir.clone()));
            interrupt_cleanup();
            let status = child.wait().unwrap();
            assert!(!status.success(), "child was not killed: {status}");
            assert!(!dir.exists(), "temp dir leaked");
            // Second call with nothing registered is a no-op.
            interrupt_cleanup();
        }

        #[test]
        fn stub_dotnet_executes_script() {
            let stub = StubDotnet::new("ok");
            let out = run_csharp("class Program { static void Main() {} }", &|| false);
            assert_eq!(out, RunCSharpOutcome::Executed);
            assert!(stub.marker_contents().contains("run.dll"));
        }

        #[test]
        fn stub_dotnet_compile_error_reports_line() {
            let _stub = StubDotnet::new("compile-error");
            let out = run_csharp("class Program { static void Main() {} }", &|| false);
            assert_eq!(
                out,
                RunCSharpOutcome::CompileError("Line 3: ; expected".to_string())
            );
        }

        #[test]
        fn stub_dotnet_windowsdesktop_picks_winforms_tfm() {
            let stub = StubDotnet::new("windowsdesktop");
            let out = run_csharp("class Program { static void Main() {} }", &|| false);
            assert_eq!(out, RunCSharpOutcome::Executed);
            // The stub creates both DLLs, so prove the winforms one ran.
            assert!(stub.marker_contents().contains("net9.0-windows"));
        }

        #[test]
        fn stub_dotnet_stop_kills_running_script() {
            let _stub = StubDotnet::new("sleep");
            let stopped = std::sync::Arc::new(AtomicBool::new(false));
            let stopper = {
                let stopped = std::sync::Arc::clone(&stopped);
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(300));
                    stopped.store(true, Ordering::SeqCst);
                })
            };
            let start = Instant::now();
            let stopped_flag = std::sync::Arc::clone(&stopped);
            let out = run_csharp("class Program { static void Main() {} }", &|| {
                stopped_flag.load(Ordering::SeqCst)
            });
            let _ = stopper.join();
            assert_eq!(out, RunCSharpOutcome::Stopped);
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "stop did not kill the child promptly"
            );
        }

        #[test]
        fn stub_dotnet_stop_kills_hung_runtime_probe() {
            // A hung `dotnet --list-runtimes` (broken SDK, first-run
            // stall) must not wedge playback: stop kills the probe just
            // like the build/run phases.
            let _stub = StubDotnet::new("probe-sleep");
            let stopped = std::sync::Arc::new(AtomicBool::new(false));
            let stopper = {
                let stopped = std::sync::Arc::clone(&stopped);
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(300));
                    stopped.store(true, Ordering::SeqCst);
                })
            };
            let start = Instant::now();
            let stopped_flag = std::sync::Arc::clone(&stopped);
            let out = run_csharp("class Program { static void Main() {} }", &|| {
                stopped_flag.load(Ordering::SeqCst)
            });
            let _ = stopper.join();
            assert_eq!(out, RunCSharpOutcome::Stopped);
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "stop did not kill the hung probe promptly"
            );
        }

        #[test]
        fn already_stopped_playback_never_runs_script() {
            // Stop landed between the engine's boundary check and this
            // command: nothing may build or run.
            let stub = StubDotnet::new("ok");
            let out = run_csharp("class Program { static void Main() {} }", &|| true);
            assert_eq!(out, RunCSharpOutcome::Stopped);
            assert!(stub.marker_contents().is_empty());
        }

        #[test]
        fn missing_dotnet_reports_dotnet_missing() {
            let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let _guard = EnvGuard::set(DOTNET_ENV_VAR, "/nonexistent/dotnet-for-test");
            let out = run_csharp("class Program { static void Main() {} }", &|| false);
            assert_eq!(out, RunCSharpOutcome::DotnetMissing);
        }
    }
}
