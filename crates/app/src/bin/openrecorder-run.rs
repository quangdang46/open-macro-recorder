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

use std::ffi::{OsStr, OsString};
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result};
use openrecorder_app as app;

const USAGE: &str = "usage: openrecorder-run [--] [file.mcrpack|file.exe|file.mcr]";

/// Whether `arg` looks like an option (leading `-` byte). Byte-wise
/// so a non-UTF-8 name is classified without lossy conversion: the
/// runner's positional is a file path, and a non-UTF-8 path (legal
/// on Unix) must reach the open verbatim — the old lossy argv baked
/// U+FFFD into the name, so the runner read a different file than
/// named (or played a same-mangled-name macro and exited 0).
fn is_dash_arg(arg: &OsStr) -> bool {
    arg.as_encoded_bytes().first() == Some(&b'-')
}

/// Positional payload candidates in `argv`: non-dash args before `--`,
/// plus EVERYTHING after `--` (the end-of-options marker makes `-h` and
/// other dash-leading names positional too — `-- -h` must try to play a
/// file literally named `-h`).
fn positional_args<'a>(argv: &'a [OsString]) -> Vec<&'a OsString> {
    match argv.iter().position(|a| a == "--") {
        // `--` ends option scanning: everything after it is positional,
        // and non-flag args before it still count (`foo.mcr -- bar.mcr`
        // is two positionals -> usage error, not a silent drop).
        Some(i) => argv[..i]
            .iter()
            .filter(|a| !is_dash_arg(a))
            .chain(argv[i + 1..].iter())
            .collect(),
        None => argv.iter().filter(|a| !is_dash_arg(a)).collect(),
    }
}

/// Unknown dash-args before `--` (`-h`/`--help` excluded — handled in
/// `main`). Only consulted for the bare template: a compiled exe ignores
/// argv entirely (reference parity), but the template's file-arg extension
/// must not silently swallow a typo'd flag and play the macro anyway —
/// playback injects input, so `openrecorder-run --bogus file.mcr` is a
/// usage error, not a play.
fn unknown_flags<'a>(argv: &'a [OsString]) -> Vec<&'a OsString> {
    let region = match argv.iter().position(|a| a == "--") {
        Some(i) => &argv[..i],
        None => argv,
    };
    region
        .iter()
        .filter(|a| {
            is_dash_arg(a) && *a != "-h" && *a != "--help" && *a != "-V" && *a != "--version"
        })
        .collect()
}

/// Hint for an unknown dash-arg that is really a dash-leading file
/// name (or a bare `-`): point at the `--` spelling instead of
/// leaving the user to guess why their file is an "option". A
/// typo'd flag (`--bogus`) gets no hint.
/// "Did you mean" for a near-miss help/version flag (`--hel`,
/// `-help`, `--verson`): the runner takes no other options, so
/// those are the only spellings worth suggesting.
fn unknown_flag_suggestion(flag: &OsStr) -> Option<&'static str> {
    app::cli::option_suggestion(flag.to_str()?, &["-h", "--help", "-V", "--version"])
}

/// A known no-value flag handed an `=value` (`--help=x`, `-V=x`):
/// the spelling is exact, so report that it takes no value
/// instead of calling it unknown and suggesting the very flag
/// the user typed.
fn no_value_flag(flag: &OsStr) -> Option<&'static str> {
    match flag.to_str()?.split_once('=')?.0 {
        "-h" => Some("-h"),
        "--help" => Some("--help"),
        "-V" => Some("-V"),
        "--version" => Some("--version"),
        _ => None,
    }
}

fn unknown_flag_hint(flag: &OsStr) -> Option<String> {
    let text = flag.to_str()?;
    let lower = text.to_ascii_lowercase();
    if text == "-"
        || lower.ends_with(".mcr")
        || lower.ends_with(".mcrpack")
        || lower.ends_with(".exe")
    {
        Some(format!(
            "for a dash-leading file path use `-- {}`",
            app::bounded_display_line(text)
        ))
    } else {
        None
    }
}

fn payload_arg(
    argv: &[OsString],
) -> Result<Option<(String, app::PayloadSource, PathBuf)>> {
    // `--` ends option scanning so dash-leading filenames work
    // (`openrecorder-run -- -odd.mcr`); the specified behaviour runner ignores
    // argv entirely, so this only widens our file-arg extension.
    let positional = positional_args(argv);
    let Some(path) = positional.first() else {
        return Ok(None);
    };
    if positional
        .iter()
        .any(|p| app::cli::strip_surrounding_quote_pair(p).is_empty())
    {
        // An empty positional (a shell variable that expanded
        // away, or the quoted-empty spelling `""`) is a usage
        // error, not a read of the empty path.
        anyhow::bail!("empty argument\n{USAGE}");
    }
    if positional.len() > 1 {
        anyhow::bail!(
            "unexpected extra argument `{}`\n{USAGE}",
            app::bounded_display_line(&positional[1].to_string_lossy())
        );
    }
    // One surrounding quote pair is stripped, like the GUI
    // binary's `--play` file argument: a quoted spelling copied
    // from a script or task definition plays the named file
    // instead of failing to read a file literally named
    // `"x.mcr"`. The stripped path is also the PLAY MACRO
    // anchor below.
    let path = PathBuf::from(app::cli::strip_surrounding_quote_pair(path));
    // Keep the file path: relative PLAY MACRO children anchor to
    // its folder (CWD fallback), like every other surface.
    app::read_payload_file(&path).map(|(payload, source)| Some((payload, source, path)))
}

/// Read this process's own executable image ONCE — both the `-h`
/// pre-check in `main` and [`run`] consume the same bytes (a compiled
/// exe is tens of MB; re-reading and re-scanning it per call site is
/// wasted I/O).
fn read_self_bytes() -> Result<Vec<u8>> {
    let exe = std::env::current_exe().context("cannot locate own executable")?;
    // Bounded like every other payload read (template + macro caps):
    // a crafted multi-GB "compiled macro" must fail with a clear
    // error instead of being pulled into RAM whole just to scan for
    // the embedded payload.
    app::read_payload_file_bytes(&exe).with_context(|| {
        format!(
            "cannot read own executable {}",
            app::bounded_display_line(&exe.display().to_string())
        )
    })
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
/// Passed as the `before_playback` hook into the app crate, which
/// calls it only once the payload is known to parse, be non-empty
/// and hold the playback lock — bare, corrupt, empty or
/// lock-refused invocations must not burn the one-shot prompts on
/// a run that injects nothing. It still fires before the platform
/// host is created, so a valid run prompts before any injection.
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

fn run(self_bytes: Result<Vec<u8>>, argv: &[OsString]) -> Result<i32> {
    run_with(self_bytes, argv, request_permissions)
}

/// [`run`] with the macOS permission request injected, so tests can
/// assert WHEN it fires relative to payload validation. The request
/// rides the app crate's `before_playback` hook: it fires only
/// after the payload parses, is non-empty and the playback lock is
/// held, before the platform host is created — a corrupt, empty or
/// lock-refused run exits with its usual code/message without
/// prompting. (Exit codes and diagnostics are unchanged: the app
/// crate prints the same corrupt/empty/lock messages the old
/// parse preflight here used to gate on.)
fn run_with(
    self_bytes: Result<Vec<u8>>,
    argv: &[OsString],
    request_permissions: impl FnOnce(),
) -> Result<i32> {
    // The reference `extp_etl` runner's `Main()` takes no args and always
    // plays the embedded payload — so a COMPILED exe ignores argv even
    // when given a file (`compiled.exe other.mcr` still plays the
    // embedded macro). The positional file form is an extension for the
    // bare `openrecorder-run` template only, which has no payload.
    let self_err = match self_bytes.and_then(|b| payload_from_self(&b)) {
        Ok(payload) => {
            return Ok(app::play_payload_with_before_playback(
                &payload,
                request_permissions,
            ));
        }
        Err(e) => e,
    };
    match payload_arg(argv)? {
        Some((payload, source, path)) => {
            Ok(app::play_payload_source_anchored_with_before_playback(
                &payload,
                source,
                &path,
                request_permissions,
            ))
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

/// The `--help`/`--version` request `main` honours before playing,
/// if any: the flag as the FIRST argument on the bare template —
/// the same first-arg contract the GUI, launcher and compile
/// binaries (and the README) give, so `--help file.mcr` prints
/// usage instead of playing the macro, and an unknown flag before
/// `--help` stays a usage error. Help after the file
/// (`runner file.mcr -h`) still plays the file, and after `--` the
/// flag spelling is a file name. `no_embedded` is
/// [`no_embedded_payload`] on the own-exe image: a compiled exe
/// ignores argv entirely, so it never honours either flag.
fn info_flag_to_honour(argv: &[OsString], no_embedded: bool) -> Option<app::cli::InfoFlag> {
    if !no_embedded {
        return None;
    }
    app::cli::info_flag(argv.first().map(OsString::as_os_str))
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
    // `-h`/`--help` as the first argument applies only on the bare
    // template: the specified `extp_etl` runner ignores argv
    // entirely, so a compiled exe invoked as `macro.exe --help`
    // must still play its embedded payload, and
    // `runner file.mcr -h` plays the file.
    // `args_os`, not the lossy variant: the positional payload path
    // may be non-UTF-8 (legal on Unix) and must open verbatim.
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    // Read the own-exe image once up front — `run` needs it either way,
    // and the help-check below reuses the same bytes instead of a
    // second read+scan of a potentially tens-of-MB compiled exe.
    let self_bytes = read_self_bytes();
    // Honour a first-arg `-h`/`--version` only when there is no
    // embedded payload to play. An unreadable own-exe
    // (deleted/replaced binary mid-upgrade) also counts as no
    // embedded payload: it cannot play one either way, so `--help`
    // must still print usage and an unknown flag must still be a
    // usage error instead of both being swallowed on the way to
    // playing a positional file. A bare invocation still falls
    // through to run(), which reports the real read error.
    let no_embedded = no_embedded_payload(&self_bytes);
    match info_flag_to_honour(&args, no_embedded) {
        Some(app::cli::InfoFlag::Help) => {
            openrecorder_engine::out_line!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Some(app::cli::InfoFlag::Version) => {
            openrecorder_engine::out_line!("{}", app::cli::version_line("openrecorder-run"));
            return ExitCode::SUCCESS;
        }
        None => {}
    }
    // Bare template + unknown flag: usage error instead of silently
    // dropping the flag and playing (or reporting "No embedded macro").
    // A compiled exe (embedded payload present) still ignores argv.
    if no_embedded {
        let unknown = unknown_flags(&args);
        if let Some(flag) = unknown.first() {
            if let Some(name) = no_value_flag(flag) {
                openrecorder_engine::err_line!(
                    "openrecorder-run: `{name}` does not take a value"
                );
            } else {
                let suggestion = unknown_flag_suggestion(flag)
                    .map(|s| format!(" (did you mean `{s}`?)"))
                    .unwrap_or_default();
                openrecorder_engine::err_line!(
                    "openrecorder-run: unknown option {}{suggestion}",
                    app::bounded_display_line(&flag.to_string_lossy())
                );
            }
            if let Some(hint) = unknown_flag_hint(flag) {
                openrecorder_engine::err_line!("openrecorder-run: {hint}");
            }
            openrecorder_engine::err_line!("{USAGE}");
            return ExitCode::FAILURE;
        }
    }
    // Panic net: a backend/engine panic must not unwind out of `main`
    // with a bare abort — report it like the other binaries' catch-all.
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(self_bytes, &args))) {
        Ok(Ok(code)) => ExitCode::from(code as u8),
        Ok(Err(e)) => {
            // Printed verbatim: untrusted splices in the chain
            // (argv values, paths) are bounded where they are
            // spliced in, and the usage text is deliberate.
            openrecorder_engine::err_line!("openrecorder-run: {e:#}");
            ExitCode::FAILURE
        }
        Err(payload) => {
            let text = payload
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "unknown panic".to_string());
            openrecorder_engine::err_line!(
                "openrecorder-run: panic: {}",
                app::bounded_display_line(&text)
            );
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(parts: &[&str]) -> Vec<OsString> {
        parts.iter().map(OsString::from).collect()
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
        assert_eq!(p[0].as_os_str(), "-h");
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
        // permission prompts on the way.
        let compiled = app::append_payload(b"MZtemplate", b"DELAY : notanint\n");
        let prompted = std::rc::Rc::new(std::cell::Cell::new(false));
        let prompted2 = std::rc::Rc::clone(&prompted);
        let code = run_with(Ok(compiled), &[], move || prompted2.set(true)).unwrap();
        assert_eq!(code, 1);
        assert!(
            !prompted.get(),
            "permission request fired for a corrupt payload"
        );
    }

    #[test]
    fn empty_embedded_payload_exits_0_without_permission_request() {
        // An empty compiled payload plays nothing and exits 0 — it
        // must not fire the one-shot macOS permission prompts either
        // (same contract as the `--play` hook in cli.rs).
        let compiled = app::append_payload(b"MZtemplate", b"");
        let prompted = std::rc::Rc::new(std::cell::Cell::new(false));
        let prompted2 = std::rc::Rc::clone(&prompted);
        let code = run_with(Ok(compiled), &[], move || prompted2.set(true)).unwrap();
        assert_eq!(code, 0);
        assert!(
            !prompted.get(),
            "permission request fired for an empty payload"
        );
    }

    /// Non-UTF-8 positional paths (legal on Unix) must survive argv
    /// parsing byte-for-byte: the lossy argv baked U+FFFD into the
    /// name, so the runner opened a different file than named — and
    /// when a macro existed under the mangled name it played THAT
    /// macro and exited 0 instead of the named one.
    #[cfg(unix)]
    #[test]
    fn non_utf8_positional_path_survives_argv_parsing() {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        let path = OsString::from_vec(b"bad-\xff.mcr".to_vec());
        let args = vec![path];
        let positional = positional_args(&args);
        assert_eq!(positional.len(), 1);
        assert_eq!(positional[0].as_os_str().as_bytes(), b"bad-\xff.mcr");
        assert!(unknown_flags(&args).is_empty());
        // A non-UTF-8 dash arg is still an unknown flag, not a file.
        let flag = vec![OsString::from_vec(b"-\xff".to_vec())];
        assert_eq!(unknown_flags(&flag).len(), 1);
        assert!(positional_args(&flag).is_empty());
    }

    #[test]
    fn empty_and_extra_positionals_are_named() {
        // An empty positional (a shell variable that expanded away)
        // is a usage error, not a read of the empty path.
        for parts in [vec![""], vec!["--", ""]] {
            let err = payload_arg(&argv(&parts)).unwrap_err();
            assert!(format!("{err:#}").contains("empty"), "{parts:?}: {err:#}");
        }
        // Extra positionals are named, including dash names after
        // `--`, so the user can see which argument to drop.
        let err = payload_arg(&argv(&["a.mcr", "b.mcr"])).unwrap_err();
        assert!(
            format!("{err:#}").contains("unexpected extra argument `b.mcr`"),
            "{err:#}"
        );
        let err = payload_arg(&argv(&["--", "-a.mcr", "-b.mcr"])).unwrap_err();
        assert!(
            format!("{err:#}").contains("unexpected extra argument `-b.mcr`"),
            "{err:#}"
        );
    }

    #[test]
    fn quoted_positional_path_reads_like_play_flag() {
        // `--play '"x.mcr"'` strips one surrounding quote pair
        // (the GUI binary mirrors GetCommandLineArgs), so the
        // same quoted spelling from a script/task definition
        // must play through the runner too instead of failing
        // to read a file literally named `"x.mcr"`. The
        // stripped path is also the PLAY MACRO anchor.
        let dir = std::env::temp_dir().join(format!("or_run_test_quoted_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mcr = dir.join("my macro.mcr");
        std::fs::write(&mcr, "DELAY : 1\n").unwrap();
        let quoted = OsString::from(format!("\"{}\"", mcr.display()));
        let (payload, source, path) = payload_arg(&[quoted])
            .unwrap()
            .expect("quoted positional plays");
        assert_eq!(payload, "DELAY : 1\n");
        assert_eq!(source, app::PayloadSource::RawMcr);
        assert_eq!(path, mcr);
        // A quoted empty spelling is the empty-argument usage
        // error, like the unquoted empty positional.
        let err = payload_arg(&argv(&["\"\""])).unwrap_err();
        assert!(format!("{err:#}").contains("empty"), "{err:#}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unknown_dash_file_points_at_double_dash() {
        let hint = unknown_flag_hint(OsStr::new("-in.mcr")).expect("dash file hint");
        assert!(hint.contains("-- -in.mcr"), "{hint}");
        let hint = unknown_flag_hint(OsStr::new("-")).expect("bare dash hint");
        assert!(hint.contains("-- -"), "{hint}");
        assert!(unknown_flag_hint(OsStr::new("-pack.mcrpack")).is_some());
        assert!(unknown_flag_hint(OsStr::new("-macro.exe")).is_some());
        // A typo'd flag gets no dash-path hint.
        assert_eq!(unknown_flag_hint(OsStr::new("--bogus")), None);
    }

    #[test]
    fn unknown_flag_suggests_near_miss_help_or_version() {
        // Near-miss spellings name the likely flag; a genuinely
        // unknown flag and a dash-leading file name get no guess
        // (the latter keeps its `--` hint instead).
        assert_eq!(unknown_flag_suggestion(OsStr::new("--hel")), Some("--help"));
        assert_eq!(unknown_flag_suggestion(OsStr::new("-help")), Some("--help"));
        assert_eq!(
            unknown_flag_suggestion(OsStr::new("--verson")),
            Some("--version")
        );
        assert_eq!(unknown_flag_suggestion(OsStr::new("--bogus")), None);
        assert_eq!(unknown_flag_suggestion(OsStr::new("-in.mcr")), None);
        assert_eq!(unknown_flag_suggestion(OsStr::new("-")), None);
    }

    #[test]
    fn no_value_flag_names_exact_spelling_with_value_tail() {
        // `--help=x` used to be reported as an unknown option
        // "did you mean `--help`?" — the spelling was exact, the
        // value is the problem.
        for (flag, want) in [
            ("--help=x", "--help"),
            ("-h=x", "-h"),
            ("--version=x", "--version"),
            ("-V=x", "-V"),
        ] {
            assert_eq!(no_value_flag(OsStr::new(flag)), Some(want), "{flag}");
            // Still an unknown-flag usage error, never a play.
            assert_eq!(unknown_flags(&argv(&[flag])).len(), 1, "{flag}");
        }
        for flag in ["--help", "-h", "--bogus=x", "--hel=x", "-x=1"] {
            assert_eq!(no_value_flag(OsStr::new(flag)), None, "{flag}");
        }
    }

    #[test]
    fn info_flag_first_arg_wins_over_positional_on_bare_template() {
        use app::cli::InfoFlag;
        // README contract for every executable: `--help`/`--version`
        // as the FIRST argument prints and exits 0. On the bare
        // template `openrecorder-run --help file.mcr` used to play
        // the macro instead (the any-position help scan required no
        // positional), injecting input for a help request — the GUI,
        // launcher and compile binaries all honour the first-arg
        // flag even with more arguments after it.
        for (parts, want) in [
            (vec!["--help"], Some(InfoFlag::Help)),
            (vec!["-h", "x.mcr"], Some(InfoFlag::Help)),
            (vec!["--help", "x.mcr"], Some(InfoFlag::Help)),
            (vec!["--version", "x.mcr"], Some(InfoFlag::Version)),
            (vec!["-V", "--bogus"], Some(InfoFlag::Version)),
            // Help AFTER the file still plays it (the pinned
            // `runner file.mcr -h` behaviour), and an unknown flag
            // before `--help` is a usage error, not masked by it —
            // same order rule as `openrecorder-compile`.
            (vec!["x.mcr", "--help"], None),
            (vec!["--bogus", "--help"], None),
            // After `--` the flag spelling is a file name.
            (vec!["--", "--help"], None),
            (vec!["x.mcr"], None),
            (vec![], None),
        ] {
            assert_eq!(info_flag_to_honour(&argv(&parts), true), want, "{parts:?}");
        }
        // A compiled exe (embedded payload) ignores argv entirely:
        // `--help` first still plays the embedded macro.
        assert_eq!(info_flag_to_honour(&argv(&["--help"]), false), None);
        assert_eq!(
            info_flag_to_honour(&argv(&["--version", "x.mcr"]), false),
            None
        );
    }

    #[test]
    fn unknown_flag_hint_escapes_argv() {
        let hint = unknown_flag_hint(OsStr::new("-a\nb\u{1b}[31m.mcr"))
            .expect("dash file hint");
        assert!(!hint.contains('\n'), "{hint}");
        assert!(!hint.contains('\u{1b}'), "{hint}");
        assert!(hint.contains("-- -a\\nb"), "{hint}");
    }
}
