//! `openrecorder-run` — the compiled-macro runner (the specification
//! port) AND the template binary `openrecorder-compile` embeds into exes.
//!
//! ```text
//! openrecorder-run [file.mcrpack|file.exe|file.mcr]
//! ```
//!
//! With no argument the runner extracts the payload appended after
//! `PAYLOAD_MAGIC` in its own executable image (the compiled-exe layout).
//! A compiled exe ALWAYS plays its embedded payload and ignores argv —
//! the reference `extp_etl` `Main()` takes no args. The positional file
//! form is an `openrecorder-run`-template-only extension (that binary
//! has no embedded payload): it plays a compiled exe's payload, a
//! `.mcrpack`, or a plain `.mcr`.

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result};
use openrecorder_app as app;

const USAGE: &str = "usage: openrecorder-run [file.mcrpack|file.exe|file.mcr]";

/// Positional payload candidates in `argv`: non-dash args before `--`,
/// plus EVERYTHING after `--` (the end-of-options marker makes `-h` and
/// other dash-leading names positional too — `-- -h` must try to play a
/// file literally named `-h`).
fn positional_args<'a>(argv: &'a [String]) -> Vec<&'a String> {
    match argv.iter().position(|a| a == "--") {
        // `--` ends option scanning: everything after it is positional,
        // and non-flag args before it still count (`foo.mcr -- bar.mcr`
        // is two positionals -> usage error, not a silent drop).
        Some(i) => argv[..i]
            .iter()
            .filter(|a| !a.starts_with('-'))
            .chain(argv[i + 1..].iter())
            .collect(),
        None => argv.iter().filter(|a| !a.starts_with('-')).collect(),
    }
}

/// Unknown dash-args before `--` (`-h`/`--help` excluded — handled in
/// `main`). Only consulted for the bare template: a compiled exe ignores
/// argv entirely (reference parity), but the template's file-arg extension
/// must not silently swallow a typo'd flag and play the macro anyway —
/// playback injects input, so `openrecorder-run --bogus file.mcr` is a
/// usage error, not a play.
fn unknown_flags<'a>(argv: &'a [String]) -> Vec<&'a String> {
    let region = match argv.iter().position(|a| a == "--") {
        Some(i) => &argv[..i],
        None => argv,
    };
    region
        .iter()
        .filter(|a| {
            a.starts_with('-') && *a != "-h" && *a != "--help" && *a != "-V" && *a != "--version"
        })
        .collect()
}

fn payload_arg() -> Result<Option<(String, app::PayloadSource)>> {
    // `--` ends option scanning so dash-leading filenames work
    // (`openrecorder-run -- -odd.mcr`); the specified behaviour runner ignores
    // argv entirely, so this only widens our file-arg extension.
    let argv: Vec<String> = openrecorder_app::cli::env_args_lossy().skip(1).collect();
    let positional = positional_args(&argv);
    let Some(path) = positional.first() else {
        return Ok(None);
    };
    if positional.len() > 1 {
        anyhow::bail!("{USAGE}");
    }
    app::read_payload_file(&PathBuf::from(path)).map(Some)
}

/// Read this process's own executable image ONCE — both the `-h`
/// pre-check in `main` and [`run`] consume the same bytes (a compiled
/// exe is tens of MB; re-reading and re-scanning it per call site is
/// wasted I/O).
fn read_self_bytes() -> Result<Vec<u8>> {
    let exe = std::env::current_exe().context("cannot locate own executable")?;
    std::fs::read(&exe).with_context(|| format!("cannot read own executable {}", exe.display()))
}

/// Whether the own-exe image provably carries no embedded payload
/// for the `-h`/unknown-flag pre-checks in `main`: readable with no
/// payload, or unreadable at all (nothing playable either way).
fn no_embedded_payload(self_bytes: &Result<Vec<u8>>) -> bool {
    match self_bytes {
        Ok(b) => app::extract_embedded_payload(b).is_none(),
        Err(_) => true,
    }
}

fn payload_from_self(bytes: &[u8]) -> Result<String> {
    match app::extract_embedded_payload(bytes) {
        Some(payload) => Ok(openrecorder_engine::mcr::decode_csharp_bytes(payload)),
        None => anyhow::bail!("No embedded macro found."),
    }
}

/// Compiled macros inject input — macOS needs the same TCC grants as
/// the recorder (platform addition; prompts are async one-shots).
/// `OPENRECORDER_RUN_SKIP_PERMISSIONS` suppresses the prompts for
/// headless/test invocations — the e2e test in
/// crates/app/tests/compile_run.rs sets it so `cargo test` never
/// fires Accessibility/Input Monitoring/Screen Recording dialogs.
/// A normal launch (compiled exe or bare runner) still requests the
/// grants; hotkey taps simply fail closed without them.
///
/// Called only once a payload is known to exist and parse — bare or
/// invalid invocations must not prompt for permissions and then fail.
fn request_permissions() {
    #[cfg(target_os = "macos")]
    {
        use openrecorder_engine::backends::macos::permissions;
        if std::env::var_os("OPENRECORDER_RUN_SKIP_PERMISSIONS").is_none() {
            permissions::request_accessibility();
            permissions::request_input_monitoring();
            permissions::request_screen_recording();
        }
    }
}

fn run(self_bytes: Result<Vec<u8>>) -> Result<i32> {
    run_with(self_bytes, &mut request_permissions)
}

/// [`run`] with the macOS permission request injected, so tests can
/// assert WHEN it fires relative to payload validation.
fn run_with(
    self_bytes: Result<Vec<u8>>,
    request_permissions: &mut dyn FnMut(),
) -> Result<i32> {
    // The reference `extp_etl` runner's `Main()` takes no args and always
    // plays the embedded payload — so a COMPILED exe ignores argv even
    // when given a file (`compiled.exe other.mcr` still plays the
    // embedded macro). The positional file form is an extension for the
    // bare `openrecorder-run` template only, which has no payload.
    let self_err = match self_bytes.and_then(|b| payload_from_self(&b)) {
        Ok(payload) => {
            // Same parse preflight as the file-arg branch below: a
            // corrupt embedded payload exits 1 and plays nothing,
            // so it must not fire the one-shot macOS permission
            // prompts first. `play_payload` still runs either way —
            // it re-parses and prints the canonical corrupt-payload
            // diagnostics; only the prompt is gated on the preflight.
            if app::payload_parses(&payload, app::PayloadSource::CompiledExe).is_ok() {
                request_permissions();
            }
            return Ok(app::play_payload(&payload));
        }
        Err(e) => e,
    };
    match payload_arg()? {
        Some((payload, source)) => {
            // Parse-dry-run BEFORE the permission prompts: a malformed
            // payload must exit 1 without firing one-shot TCC dialogs.
            // (`play_payload_source` re-parses — .mcr files are small.)
            if let Err(e) = app::payload_parses(&payload, source) {
                openrecorder_engine::err_line!("openrecorder-run: {e}");
                return Ok(1);
            }
            request_permissions();
            Ok(app::play_payload_source(&payload, source))
        }
        None => {
            // Mirror MacroRunner's "No embedded macro found." -> exit 1.
            if self_err.to_string() == "No embedded macro found." {
                openrecorder_engine::err_line!("{self_err}");
                Ok(1)
            } else {
                Err(self_err)
            }
        }
    }
}

fn main() -> ExitCode {
    // Linux clipboard-serve helper subprocess: a compiled macro
    // that ends with SET CLIPBOARD must leave the text pasteable
    // after it exits (X11 selection ownership). Checked before
    // the payload is even read; the env flag is only ever set by
    // our own clipboard write path.
    if let Some(code) = openrecorder_engine::backends::run_clipboard_helper_if_requested() {
        return ExitCode::from(code as u8);
    }
    openrecorder_engine::backends::register_clipboard_helper();
    // Keep `RUNNER_TEMPLATE_MARKER` bytes in this binary's image:
    // `openrecorder-compile` requires them when validating a `--runner`
    // template (the analogue of the specified
    // `AssemblyDefinition.ReadAssembly` throw on non-assemblies).
    // `black_box` stops the linker/optimizer from dropping the constant
    // as unused — without it a stripped runner would fail every compile.
    std::hint::black_box((
        openrecorder_app::RUNNER_TEMPLATE_MARKER.as_ptr(),
        openrecorder_app::RUNNER_TEMPLATE_MARKER.len(),
    ));
    // `-h`/`--help` only applies when there is nothing to play: the
    // specified `extp_etl` runner ignores argv entirely, so a compiled
    // exe invoked as `macro.exe --help` must still play its embedded
    // payload, and `runner file.mcr -h` plays the file.
    let args: Vec<String> = openrecorder_app::cli::env_args_lossy().skip(1).collect();
    // `--` ends option scanning: only the region BEFORE it can carry a
    // help flag, and anything after it is a positional payload
    // candidate (`-- -h` plays the file named `-h`, never usage).
    let help_region = match args.iter().position(|a| a == "--") {
        Some(i) => &args[..i],
        None => &args[..],
    };
    let help = help_region.iter().any(|a| a == "-h" || a == "--help");
    let version = help_region.iter().any(|a| a == "-V" || a == "--version");
    let has_positional = !positional_args(&args).is_empty();
    // Read the own-exe image once up front — `run` needs it either way,
    // and the help-check below reuses the same bytes instead of a
    // second read+scan of a potentially tens-of-MB compiled exe.
    let self_bytes = read_self_bytes();
    // Honour `-h` only when there is genuinely nothing to play: no
    // positional payload AND no embedded one. An unreadable own-exe
    // (deleted/replaced binary mid-upgrade) also counts as no
    // embedded payload: it cannot play one either way, so `--help`
    // must still print usage and an unknown flag must still be a
    // usage error instead of both being swallowed on the way to
    // playing a positional file. A bare invocation still falls
    // through to run(), which reports the real read error.
    let no_embedded = no_embedded_payload(&self_bytes);
    if help && !has_positional && no_embedded {
        openrecorder_engine::out_line!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    if version && !has_positional && no_embedded {
        openrecorder_engine::out_line!("{}", app::cli::version_line("openrecorder-run"));
        return ExitCode::SUCCESS;
    }
    // Bare template + unknown flag: usage error instead of silently
    // dropping the flag and playing (or reporting "No embedded macro").
    // A compiled exe (embedded payload present) still ignores argv.
    if no_embedded {
        let unknown = unknown_flags(&args);
        if let Some(flag) = unknown.first() {
            openrecorder_engine::err_line!("openrecorder-run: unknown option {flag}");
            openrecorder_engine::err_line!("{USAGE}");
            return ExitCode::FAILURE;
        }
    }
    // Panic net: a backend/engine panic must not unwind out of `main`
    // with a bare abort — report it like the other binaries' catch-all.
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(self_bytes))) {
        Ok(Ok(code)) => ExitCode::from(code as u8),
        Ok(Err(e)) => {
            openrecorder_engine::err_line!("openrecorder-run: {e:#}");
            ExitCode::FAILURE
        }
        Err(payload) => {
            let text = payload
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "unknown panic".to_string());
            openrecorder_engine::err_line!("openrecorder-run: panic: {text}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn positional_args_respects_double_dash() {
        // Plain positional.
        assert_eq!(positional_args(&argv(&["x.mcr"])).len(), 1);
        // Dash-leading names before `--` are options, not positionals.
        assert!(positional_args(&argv(&["-h", "--help"])).is_empty());
        // After `--` EVERYTHING is positional — including `-h`.
        let dash_h = argv(&["--", "-h"]);
        let p = positional_args(&dash_h);
        assert_eq!(p.len(), 1);
        assert_eq!(p[0], "-h");
        let two = argv(&["--", "--help", "x.mcr"]);
        assert_eq!(positional_args(&two).len(), 2);
        // Positionals on both sides of `--` both count.
        assert_eq!(positional_args(&argv(&["a.mcr", "--", "b.mcr"])).len(), 2);
        // Bare `--` adds no positional.
        assert!(positional_args(&argv(&["--"])).is_empty());
        assert!(positional_args(&argv(&[])).is_empty());
    }

    #[test]
    fn unreadable_own_exe_counts_as_no_embedded_payload() {
        // Deleted/replaced binary: `--help` and unknown-flag checks
        // must still apply (nothing embedded can play), while a
        // readable image WITH a payload keeps ignoring argv.
        let unreadable: Result<Vec<u8>> = Err(anyhow::anyhow!("cannot read own executable"));
        assert!(no_embedded_payload(&unreadable));
        assert!(no_embedded_payload(&Ok(b"MZbare-template".to_vec())));
        let compiled = app::append_payload(b"MZtemplate", b"DELAY : 1\n");
        assert!(!no_embedded_payload(&Ok(compiled)));
    }

    #[test]
    fn unknown_flags_rejects_typos_but_not_help_or_dash_files() {
        assert_eq!(unknown_flags(&argv(&["--bogus", "x.mcr"])).len(), 1);
        assert_eq!(unknown_flags(&argv(&["-x"])).len(), 1);
        assert!(unknown_flags(&argv(&["-h", "--help", "x.mcr"])).is_empty());
        // After `--` a dash name is a positional file, never a flag.
        assert!(unknown_flags(&argv(&["--", "--bogus"])).is_empty());
        assert!(unknown_flags(&argv(&["x.mcr"])).is_empty());
        assert!(unknown_flags(&argv(&[])).is_empty());
    }

    #[test]
    fn corrupt_embedded_payload_exits_1_without_permission_request() {
        // A compiled exe whose embedded payload is malformed exits 1
        // and plays nothing — it must not fire the one-shot macOS
        // permission prompts on the way (the file-arg branch already
        // preflights the parse before prompting; the embedded branch
        // prompted first, contradicting `request_permissions`' own
        // "only once a payload is known to exist and parse").
        let compiled = app::append_payload(b"MZtemplate", b"DELAY : notanint\n");
        let mut prompted = false;
        let code = run_with(Ok(compiled), &mut || prompted = true).unwrap();
        assert_eq!(code, 1);
        assert!(!prompted, "permission request fired for a corrupt payload");
    }
}
