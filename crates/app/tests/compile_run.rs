//! End-to-end: `openrecorder-compile` produces an exe that
//! `openrecorder-run` (self-extract mode, no args) plays to completion.
//! Uses only headless-safe commands (DELAY/COMMENT) so the run finishes
//! in milliseconds on any platform.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn target_dir() -> PathBuf {
    // cargo sets CARGO_BIN_EXE_<name> for integration tests of the same
    // package; the sibling binaries live in the same directory.
    PathBuf::from(env!("CARGO_BIN_EXE_openrecorder-run"))
        .parent()
        .unwrap()
        .to_path_buf()
}

fn run_with_timeout(cmd: &mut Command, secs: u64) -> std::process::Output {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        match child.try_wait().unwrap() {
            Some(_) => return child.wait_with_output().unwrap(),
            None if Instant::now() > deadline => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("process did not finish within {secs}s");
            }
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    }
}

/// Isolate a spawned `openrecorder-*` process from the developer's real
/// config/license store: `load_settings`/`load_license` resolve
/// `config_dir()` from HOME/XDG_CONFIG_HOME (APPDATA on Windows), and a
/// real `settings.json` could otherwise flip `hideplaybox`/hotkeys and
/// change the compiled trailer this test asserts on. On macOS the
/// runner additionally fires TCC permission prompts on startup —
/// `OPENRECORDER_RUN_SKIP_PERMISSIONS` suppresses them so `cargo test`
/// never shows Accessibility/Input Monitoring/Screen Recording dialogs
/// (the compiled exe is a copy of `openrecorder-run`, so it honours the
/// same variable).
/// Removes the test's temp dir on drop — the compiled exe is a ~375MB
/// copy of the debug runner on a 512MB /tmp tmpfs, so a failed run
/// that leaves it behind makes the NEXT run's compile fail with
/// ENOSPC instead of reproducing the specified behaviour failure.
#[cfg_attr(windows, allow(dead_code))]
struct TempDirGuard(PathBuf);
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).ok();
    }
}

fn hermetic_env<'a>(cmd: &'a mut Command, tmp: &Path) -> &'a mut Command {
    cmd.env("HOME", tmp)
        .env("XDG_CONFIG_HOME", tmp.join("xdg"))
        .env("APPDATA", tmp)
        .env("OPENRECORDER_RUN_SKIP_PERMISSIONS", "1")
}

/// The compiled exe is a ~375MB copy of the debug runner and the
/// compile-then-run tests write it into the 512MB /tmp tmpfs — hold this
/// lock for the whole test so two of them never compile concurrently
/// (the second compile would fail with ENOSPC instead of testing
/// anything).
#[cfg_attr(windows, allow(dead_code))]
static COMPILE_EXE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Non-Windows only: on Windows `hide_play_wnd` seeds from the real
/// settings.json via `config_dir()`'s Known Folder API (env redirection
/// can't intercept it) plus the HKCU registry fallback, so a real
/// `hideplaybox=1` setting would flip the trailer this test asserts is
/// `hideplaybox=0` — same non-hermetic leak as
/// `trial_reminder_precedes_runner_error` below.
#[cfg(not(windows))]
#[test]
fn compile_then_run_compiled_exe() {
    let _exe_lock = COMPILE_EXE_LOCK.lock().unwrap();
    let dir = target_dir();
    let compile = dir.join(if cfg!(windows) {
        "openrecorder-compile.exe"
    } else {
        "openrecorder-compile"
    });
    let runner = dir.join(if cfg!(windows) {
        "openrecorder-run.exe"
    } else {
        "openrecorder-run"
    });
    assert!(compile.is_file(), "missing {}", compile.display());
    assert!(runner.is_file(), "missing {}", runner.display());

    let tmp = std::env::temp_dir().join(format!("or_compile_e2e_{}", std::process::id()));
    std::fs::create_dir_all(&tmp).unwrap();
    let _guard = TempDirGuard(tmp.clone());
    let mcr = tmp.join("macro.mcr");
    let exe = tmp.join("macro.exe");
    std::fs::write(&mcr, "DELAY : 20\nCOMMENT : compiled e2e\nDELAY : 20\n").unwrap();

    // Compile with explicit trailer settings.
    let out = run_with_timeout(
        hermetic_env(
            Command::new(&compile)
                .arg(&mcr)
                .arg("-o")
                .arg(&exe)
                .arg("--runner")
                .arg(&runner)
                .arg("--abortkey")
                .arg("81")
                .arg("--abortkeymod")
                .arg("2")
                .arg("--pausekey")
                .arg("80")
                .arg("--pausekeymod")
                .arg("2")
                .arg("--blockinput"),
            &tmp,
        ),
        30,
    );
    assert!(
        out.status.success(),
        "compile failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(exe.is_file());

    // The exe must be runner template + appended payload: it is bigger
    // than the runner and contains the magic + trailer.
    let exe_bytes = std::fs::read(&exe).unwrap();
    let runner_bytes = std::fs::read(&runner).unwrap();
    assert!(exe_bytes.len() > runner_bytes.len());
    assert!(exe_bytes.starts_with(&runner_bytes));
    let tail = String::from_utf8_lossy(&exe_bytes[runner_bytes.len()..]);
    assert!(tail.contains("abortkey=81;abortkeymod=2;pausekey=80;pausekeymod=2"));
    assert!(tail.contains("hideplaybox=0;blockinput=1"));
    assert!(tail.contains("DELAY : 20"));

    // Run the compiled exe with NO arguments — self-extract mode.
    let out = run_with_timeout(hermetic_env(&mut Command::new(&exe), &tmp), 30);
    assert!(
        out.status.success(),
        "compiled exe failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // `openrecorder-run <file>` also accepts the compiled exe directly.
    let out = run_with_timeout(hermetic_env(Command::new(&runner).arg(&exe), &tmp), 30);
    assert!(out.status.success());

    // And a bare .mcrpack payload (trailer text only).
    let pack = tmp.join("macro.mcrpack");
    let payload = "DELAY : 10\nabortkey=81;abortkeymod=2;pausekey=80;pausekeymod=2;hideplaybox=0;blockinput=0";
    std::fs::write(&pack, payload).unwrap();
    let out = run_with_timeout(hermetic_env(Command::new(&runner).arg(&pack), &tmp), 30);
    assert!(out.status.success());

    // Runner with no embedded macro exits 1 like MacroRunner.
    let out = run_with_timeout(hermetic_env(&mut Command::new(&runner), &tmp), 30);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("No embedded macro"));

    std::fs::remove_dir_all(&tmp).ok();
}

/// UI-4 finding 2: a compiled exe with `hideplaybox=1` must still run
/// to completion headless — the strip is created hidden (not skipped)
/// and the Slint event loop must degrade gracefully where no display
/// exists (loop error → post-loop `Finished` wait), never hang or
/// crash. Same compile/run shape as `compile_then_run_compiled_exe`,
/// only the trailer flag differs.
#[cfg(not(windows))]
#[test]
fn compile_then_run_compiled_exe_hideplaybox() {
    let _exe_lock = COMPILE_EXE_LOCK.lock().unwrap();
    let dir = target_dir();
    let compile = dir.join("openrecorder-compile");
    let runner = dir.join("openrecorder-run");
    assert!(compile.is_file(), "missing {}", compile.display());
    assert!(runner.is_file(), "missing {}", runner.display());

    let tmp = std::env::temp_dir().join(format!("or_compile_hide_{}", std::process::id()));
    std::fs::create_dir_all(&tmp).unwrap();
    let _guard = TempDirGuard(tmp.clone());
    let mcr = tmp.join("macro.mcr");
    let exe = tmp.join("macro.exe");
    std::fs::write(&mcr, "DELAY : 20\nCOMMENT : hidden strip e2e\nDELAY : 20\n").unwrap();

    let out = run_with_timeout(
        hermetic_env(
            Command::new(&compile)
                .arg(&mcr)
                .arg("-o")
                .arg(&exe)
                .arg("--runner")
                .arg(&runner)
                .arg("--hideplaybox"),
            &tmp,
        ),
        30,
    );
    assert!(
        out.status.success(),
        "compile failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let exe_bytes = std::fs::read(&exe).unwrap();
    let runner_bytes = std::fs::read(&runner).unwrap();
    assert!(String::from_utf8_lossy(&exe_bytes[runner_bytes.len()..]).contains("hideplaybox=1"));

    // Self-extract mode, no display: must exit 0 like the visible run.
    let out = run_with_timeout(hermetic_env(&mut Command::new(&exe), &tmp), 30);
    assert!(
        out.status.success(),
        "hideplaybox exe failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// `MainForm.CompileToEXE` shows the trial reminder BEFORE touching the
/// runner template — so with a >30-command macro and a missing
/// `--runner`, stderr must contain the reminder BEFORE the runner
/// error (openrecorder-compile.rs orders eprintln! calls that way).
///
/// Non-Windows only: on Windows `config_dir()` resolves via the Known
/// Folder API (ignores `APPDATA`) and `load_license` falls back to a
/// real HKCU registry import when `license.json` is absent, so a
/// licensed dev machine/CI image would suppress the reminder and make
/// this test non-hermetic.
#[cfg(not(windows))]
#[test]
fn trial_reminder_precedes_runner_error() {
    let dir = target_dir();
    let compile = dir.join(if cfg!(windows) {
        "openrecorder-compile.exe"
    } else {
        "openrecorder-compile"
    });
    assert!(compile.is_file(), "missing {}", compile.display());

    let tmp = std::env::temp_dir().join(format!("or_compile_trial_{}", std::process::id()));
    std::fs::create_dir_all(&tmp).unwrap();
    let mcr = tmp.join("many.mcr");
    let exe = tmp.join("many.exe");
    // TRIAL_COMMAND_LIMIT + 1 commands -> over the cap when unlicensed.
    let mut text = String::new();
    for _ in 0..31 {
        text.push_str("DELAY : 1\n");
    }
    std::fs::write(&mcr, &text).unwrap();

    let out = run_with_timeout(
        hermetic_env(
            Command::new(&compile)
                .arg(&mcr)
                .arg("-o")
                .arg(&exe)
                .arg("--runner")
                .arg("/nonexistent/path/to/openrecorder-run")
                // `load_license` reads the REAL config dir — redirect the
                // child's home/config env so a licensed dev machine or CI
                // image can't suppress the trial reminder this test needs.
                .env("HOME", &tmp)
                .env("XDG_CONFIG_HOME", tmp.join("xdg"))
                .env("APPDATA", &tmp),
            &tmp,
        ),
        30,
    );
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    let reminder = stderr.find("Only the first 30 commands");
    let runner_err = stderr.find("runner template");
    assert!(
        reminder.is_some() && runner_err.is_some(),
        "expected trial reminder then runner error, got:\n{stderr}"
    );
    assert!(
        reminder.unwrap() < runner_err.unwrap(),
        "trial reminder must precede the runner error:\n{stderr}"
    );
    assert!(!exe.exists());

    std::fs::remove_dir_all(&tmp).ok();
}

/// `-o` naming the runner template itself must be rejected — writing
/// template+payload over it would corrupt every future compile
/// (openrecorder-compile.rs `paths_same` guard). The fake runner path
/// carries an `.exe` extension so the CLI's extension-less `-o`
/// `.exe`-append doesn't mask the equality.
#[test]
fn output_equal_to_runner_is_rejected() {
    let dir = target_dir();
    let compile = dir.join(if cfg!(windows) {
        "openrecorder-compile.exe"
    } else {
        "openrecorder-compile"
    });
    assert!(compile.is_file(), "missing {}", compile.display());

    let tmp = std::env::temp_dir().join(format!("or_compile_same_{}", std::process::id()));
    std::fs::create_dir_all(&tmp).unwrap();
    let mcr = tmp.join("macro.mcr");
    std::fs::write(&mcr, "DELAY : 10\n").unwrap();
    // -o IS the --runner path verbatim (need not exist — the guard
    // fires before the template is read).
    let runner_fake = tmp.join("openrecorder-run.exe");
    let out = run_with_timeout(
        hermetic_env(
            Command::new(&compile)
                .arg(&mcr)
                .arg("-o")
                .arg(&runner_fake)
                .arg("--runner")
                .arg(&runner_fake),
            &tmp,
        ),
        30,
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("runner template"));
    assert!(!runner_fake.exists());

    std::fs::remove_dir_all(&tmp).ok();
}

/// `-o` naming the compiler binary itself must be rejected even
/// with `--force`: the tmp+rename write would replace the
/// installed compiler on disk with the compiled macro (unix
/// rename over a running image succeeds). On Windows the binary
/// name already carries `.exe`, so `-o` can name it directly; on
/// unix the CLI's DefaultExt append turns `-o openrecorder-compile`
/// into `openrecorder-compile.exe`, so the reachable spelling is
/// a symlink with an extension pointing at the binary.
#[test]
fn output_over_compiler_binary_is_rejected_even_with_force() {
    let dir = target_dir();
    let compile = dir.join(if cfg!(windows) {
        "openrecorder-compile.exe"
    } else {
        "openrecorder-compile"
    });
    assert!(compile.is_file(), "missing {}", compile.display());
    let compile_len_before = std::fs::metadata(&compile).unwrap().len();

    let tmp = std::env::temp_dir().join(format!("or_compile_selfout_{}", std::process::id()));
    std::fs::create_dir_all(&tmp).unwrap();
    let mcr = tmp.join("macro.mcr");
    std::fs::write(&mcr, "DELAY : 10\n").unwrap();

    #[cfg(windows)]
    let output = compile.clone();
    #[cfg(unix)]
    let output = {
        let link = tmp.join("out.exe");
        std::os::unix::fs::symlink(&compile, &link).unwrap();
        link
    };

    let out = run_with_timeout(
        hermetic_env(
            Command::new(&compile)
                .arg(&mcr)
                .arg("-o")
                .arg(&output)
                .arg("--force"),
            &tmp,
        ),
        30,
    );
    assert!(
        !out.status.success(),
        "compiling over the compiler binary must fail: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("application binary"),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    // The compiler binary is untouched.
    assert_eq!(
        std::fs::metadata(&compile).unwrap().len(),
        compile_len_before
    );

    std::fs::remove_dir_all(&tmp).ok();
}
