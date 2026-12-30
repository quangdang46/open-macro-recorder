//! Command-line entry semantics — implementation of the specification
//! (`CmdArgsList` checks) plus the the specification ctor/`Shown` argument
//! handling, and the headless `--play` mode added by the specified port for the
//! scheduler (internal design notes E4/F2).
//!
//! ## behaviour fidelity notes (verified against the specification)
//!
//! - C# sees `Environment.GetCommandLineArgs()` where index 0 is the exe;
//!   [`parse_cli_args`] takes the arguments *after* argv[0], so C#'
//!   `CmdArgsList[1]` is our `raw[0]`.
//! - `CmdArgsList[1].EndsWith(".mcr")` is **culture-sensitive
//!   (CurrentCulture) and case-sensitive** — collation-ignorable chars
//!   are skipped, so `"x.m\u{AD}cr"` matches while `"X.MCR"` does not —
//!   and inspects ONLY the first argument. `/A`, `/SCHED` do
//!   NOT match in the specified behaviour. (The cross-platform design C# port relaxed `.mcr` to
//!   `OrdinalIgnoreCase`; this implementation keeps the specified stricter
//!   semantics — documented divergence from the reference design, compatibility with
//!   MacroRecorder 0.1.0.)
//! - `/a`, `/c`, `/sched` are `List<string>.Contains` — exact,
//!   case-sensitive whole-argument matches.
//! - `IsAutoPlayFileOnStart` = file arg && (`AutoPlayShellOpen` || `/a`)
//!   && !`/sched`; it is evaluated lazily and cached (`_isAutoPlayFileOnStart`).
//! - `_bAutoClose` is only *assigned* inside the file-arg branch of the
//!   `MainForm` ctor: `AutoCloseShellOpen || /c`. Without a `.mcr` arg it
//!   stays `false` — hence [`is_autoclose_after_playback`] requires a file.
//! - `/sched` fires the scheduler menu action on `Shown`
//!   (`MainForm_Shown` checks `CmdArgsList.Contains("/sched")` directly);
//!   with no file loaded the action itself bails on Untitled.
//! - `--play file.mcr` is NOT in the specified behaviour; it is the accepted
//!   divergence the specified port added so scheduled tasks can run headless.
//!   `args[0] == "--play"` (ordinal) and `args[1]` is the file; the
//!   `--play=file.mcr` spelling is accepted too (the compile tool's
//!   long options take `--name=value`, so scripts reach for it here —
//!   it used to fall through to an interactive GUI launch). A detached
//!   `=value` token after the space form (`--play =file.mcr`, a space
//!   inside that spelling) is a usage error instead of playing a file
//!   literally called `=file.mcr`, like the compile tool's value
//!   options; such a file still plays via `--play==file.mcr` or
//!   `--play -- =file.mcr`. A bare
//!   `--play` with no file is a usage error ([`CliArgs::headless_play_missing_file`]),
//!   not an interactive launch, and so are extra arguments after the
//!   file ([`CliArgs::headless_play_extra_args`], named by
//!   [`CliArgs::headless_play_extra_arg`]) — silently playing
//!   the first file while dropping a second file or a typo'd flag is
//!   how a scheduled job reports success for the wrong macro.
//!   Anything else falls through to the interactive path.
//! - Unknown arguments are a usage error ([`CliArgs::unknown_arg`]):
//!   a typo'd flag (`--ply x.mcr`, `/A`), a non-`.mcr` first argument
//!   (`notes.txt`, `X.MCR`), or a second positional used to be
//!   silently dropped while the GUI opened empty — hanging a
//!   scheduled job or exiting 0 via the second-instance forward.
//!   `--` is accepted as the end-of-options separator before the
//!   file (dash-leading names), and a leading macOS `-psn_…`
//!   LaunchServices argument is skipped, never an error.
//! - Second-instance forwarding: C# writes `LastOpenFile` (the `.mcr`
//!   arg or `""`) to HKCU and broadcasts `WM_SHOWME`; the running
//!   instance's `ShowMe()` only calls `OpenFile` — forwarded opens NEVER
//!   autoplay or autoclose. The `_bAutoPlayAlreadyLaunched` guard also
//!   means a file opened later through the UI never auto-plays either.
//!   A forwarded `/sched` is the deliberate exception: it opens the
//!   scheduler in the running instance (for the forwarded file once
//!   loaded, or the current document for a bare `/sched`) instead of
//!   silently doing nothing after the second instance exits 0.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::mpsc;

use openrecorder_engine as eng;

/// Parsed view of the process command line with the specified semantics above.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CliArgs {
    /// `CmdArgsList[1]` when it ends with `".mcr"` (culture-aware
    /// `EndsWith`, case-sensitive), with all `"` characters removed — mirrors
    /// `LoadFile(CmdArgsList[1].Replace("\"", ""))`. `None` when the first
    /// argument is absent or does not end in `.mcr`.
    pub file: Option<OsString>,
    /// `args[0] == "--play"` -> headless playback of `args[1]`, or
    /// `args[0] == "--play=<file>"` (the scheduler/headless
    /// divergence, E4/F2).
    pub headless_play: Option<OsString>,
    /// `/a` present (exact match).
    pub autoplay_flag: bool,
    /// `/c` present (exact match).
    pub autoclose_flag: bool,
    /// `/sched` present (exact match).
    pub scheduler_flag: bool,
    /// `/restart-admin` present (exact match) — internal handoff flag
    /// the elevated relaunch passes so the new instance waits for the
    /// original to release the single-instance lock instead of
    /// forwarding to it and exiting (see `restart_elevated`).
    pub restart_admin_flag: bool,
    /// All raw arguments, unmodified (post-argv[0]).
    pub raw: Vec<OsString>,
}

impl CliArgs {
    /// The `.mcr` argument exactly as the command line delivered it —
    /// the value C# writes to `LastOpenFile` for a second instance
    /// (the specification: `SetValue("LastOpenFile", CmdArgsList[1])`).
    ///
    /// Unlike [`CliArgs::file`] this is NOT `Replace("\"", "")`-stripped:
    /// C# applies that strip only at the FIRST-instance `LoadFile` call
    /// site, while `ShowMe` loads the forwarded
    /// value verbatim. `Some` under exactly the same condition as
    /// [`CliArgs::file`] (first arg ends with `.mcr`, culture-aware).
    pub fn forwarded_file_arg(&self) -> Option<PathBuf> {
        self.file.as_ref()?;
        let raw = self.raw.get(file_arg_index(&self.raw))?;
        if Path::new(raw).is_absolute() {
            return Some(PathBuf::from(raw));
        }
        // Deliberate deviation from the verbatim forward: a RELATIVE
        // arg is absolutized against THIS process's cwd before
        // sending. The running instance would otherwise resolve the
        // spelling against ITS cwd — a second instance launched from
        // a terminal (`openrecorder sub/rel.mcr`) would silently open
        // a same-named macro from the wrong directory, or nothing at
        // all. The shell association always passes an absolute path,
        // so only the terminal-launch case changes. Falls back to the
        // raw spelling when absolutizing fails. The path stays
        // `OsString`/`PathBuf` end-to-end: a non-UTF-8 name (legal
        // on Unix) must forward byte-for-byte, not with U+FFFD
        // baked in (that opened a different file than named).
        match std::path::absolute(raw) {
            Ok(abs) => Some(abs),
            Err(_) => Some(PathBuf::from(raw)),
        }
    }

    /// `--play` given as the first argument but with no file after it.
    /// `--play` is this port's own headless extension, so a missing
    /// file is a usage error the caller must report (exit 1) instead
    /// of falling through to the interactive GUI: a scheduled
    /// `--play` whose file argument expanded away otherwise launches
    /// the GUI (hanging a cron/systemd job, or exiting 0 via the
    /// second-instance forward) and the macro silently never plays.
    pub fn headless_play_missing_file(&self) -> bool {
        let first = self.raw.first().map(OsString::as_os_str);
        // `--play=<value>` with an empty or quoted-empty value
        // (`--play=`, `--play='""'`) is missing too: `parse_cli_args`
        // filters both to no headless file, and the bare `--play`
        // spelling covers its own empty/quoted-empty file argument
        // the same way.
        let equals_empty = first
            .and_then(|f| strip_ascii_prefix_os(f, "--play="))
            .is_some_and(|v| strip_surrounding_quote_pair(&v).is_empty());
        (first == Some(OsStr::new("--play")) || equals_empty) && self.headless_play.is_none()
    }

    /// The detached `=value` token after a bare `--play`
    /// (`--play =x.mcr`, `="x.mcr"`, `"=x.mcr"` — a space inside
    /// the documented `--play=<file>` spelling), if any. It is a
    /// usage error the caller must report (exit 1, naming the
    /// token) instead of playing a file literally called
    /// `=x.mcr`, the same guard the compile tool's value options
    /// already apply to their detached tail; `parse_cli_args`
    /// therefore leaves `headless_play` unset for it, so it also
    /// reads as [`CliArgs::headless_play_missing_file`] for a
    /// caller that only checks that. A file genuinely starting
    /// with `=` still plays via the inline spelling
    /// (`--play==x.mcr`), after the `--` separator, or with a
    /// directory prefix — none of those reach here.
    pub fn headless_play_detached_equals_arg(&self) -> Option<&OsStr> {
        if self.raw.first().map(OsString::as_os_str) != Some(OsStr::new("--play")) {
            return None;
        }
        let arg = self.raw.get(1)?.as_os_str();
        if arg == OsStr::new("--") {
            return None;
        }
        // Judge the spelling `main` will open: one surrounding
        // quote pair is stripped there, so `"=x.mcr"` lands as
        // `=x.mcr`; `="x.mcr"` already starts with the `=`.
        (strip_surrounding_quote_pair(arg).as_encoded_bytes().first() == Some(&b'=')).then_some(arg)
    }

    /// Arguments after the `--play` file (`--play a.mcr b.mcr`,
    /// `--play a.mcr --bogus`, `--play=a.mcr b.mcr`). `--play` is
    /// this port's own headless extension and playback injects
    /// input, so — like the runner template's positional/unknown-flag
    /// checks — leftovers are a usage error the caller must report
    /// (exit 1) instead of silently playing the first file and
    /// exiting 0. The specified `/a`/`/c`/`/sched` switches have no
    /// headless meaning and count as extra here too.
    pub fn headless_play_extra_args(&self) -> bool {
        self.headless_play_extra_arg().is_some()
    }

    /// The first extra argument after the `--play` file, if any —
    /// the argument the usage error must NAME (a bare usage line
    /// left the user guessing which of a second file or a typo'd
    /// flag to drop, unlike every other binary's unknown-option
    /// error). `None` when there is no headless request or no
    /// leftover. A quoted-empty leftover (`--play x.mcr '""'`)
    /// is reported as the empty argument it names, like
    /// [`CliArgs::unknown_arg`], so the caller prints its
    /// empty-argument line instead of naming a file `""`.
    pub fn headless_play_extra_arg(&self) -> Option<&OsStr> {
        if self.headless_play.is_none() {
            return None;
        }
        let consumed = if self.raw.first().map(OsString::as_os_str) == Some(OsStr::new("--play")) {
            // `--play -- <file>` consumes the separator too.
            if self.raw.get(1).map(OsString::as_os_str) == Some(OsStr::new("--")) {
                3
            } else {
                2
            }
        } else {
            1 // `--play=<file>`
        };
        self.raw
            .get(consumed)
            .map(|a| empty_argument_form(a.as_os_str()))
    }

    /// First argument the interactive launch does not understand, if
    /// any — a usage error the caller must report (exit 1) instead of
    /// opening the GUI with the argument silently dropped. Covers a
    /// typo'd flag (`--ply x.mcr`, `/A`), a non-`.mcr` file argument
    /// (`notes.txt`, `X.MCR` — the suffix check is case-sensitive),
    /// a second positional (`a.mcr b.mcr`, `/a x.mcr`), and an empty
    /// argument (a shell variable that expanded away — including
    /// the quoted-empty spelling `'""'`, reported as the empty
    /// argument it names so the caller prints its empty-argument
    /// line, as the runner/compile surfaces already do, instead
    /// of naming an unknown argument `""`). The known
    /// switches (`/a`, `/c`, `/sched`, `/restart-admin`) may appear
    /// in any position. `-h`/`--help`/`-V`/`--version` are allowed
    /// only as the first argument (where [`info_flag`] honours
    /// them) or after the file (where they stay ignored — only
    /// the first argument triggers them); after a switch or the
    /// `-psn_…` prefix with no file (`/a --help`) they are a
    /// usage error instead of being silently dropped while the
    /// GUI opens empty. After a `--` separator only the `.mcr`
    /// file itself is allowed. `--play` forms return `None`
    /// here — the headless checks above own those errors.
    pub fn unknown_arg(&self) -> Option<&OsStr> {
        if self.headless_play.is_some() || self.headless_play_missing_file() {
            return None;
        }
        let start = file_arg_index(&self.raw);
        let after_separator = self.raw[..start].iter().any(|a| a == "--");
        for (i, arg) in self.raw.iter().enumerate().skip(start) {
            let a = arg.as_os_str();
            if i == start && self.file.is_some() {
                continue;
            }
            if !after_separator
                && matches!(
                    a.to_str(),
                    Some("/a" | "/c" | "/sched" | "/restart-admin")
                )
            {
                continue;
            }
            if !after_separator
                && (i == 0 || self.file.is_some())
                && matches!(a.to_str(), Some("-h" | "--help" | "-V" | "--version"))
            {
                continue;
            }
            return Some(empty_argument_form(a));
        }
        None
    }
}

/// The form a rejected argument is reported in: a quoted-empty
/// argument (`'""'` — nested quoting copied from a script/task
/// definition) is the empty argument it names, the same
/// expanded-away variable the runner/compile quoted-empty paths
/// and `--play '""'` already report as empty/missing; every
/// other argument is reported verbatim (only ONE quote pair is
/// the empty spelling, so `'""""'` and a quoted real path keep
/// their spelling). Callers key their empty-argument diagnostic
/// off `is_empty`, so normalising here fixes every GUI position
/// (positional, extra, after `--`, after the `--play` file)
/// without each caller re-deriving the spelling rule.
fn empty_argument_form(arg: &OsStr) -> &OsStr {
    if strip_surrounding_quote_pair(arg).is_empty() {
        OsStr::new("")
    } else {
        arg
    }
}

/// Index of the `.mcr` file argument in `raw`, skipping leading
/// arguments that are not the file: the `--` end-of-options
/// separator and a macOS `-psn_…` process-serial argument
/// LaunchServices passes to bundled apps (rejecting or mistaking it
/// for the file would break every Finder launch). A `-psn_…` name
/// ending in `.mcr` is a real file, not the injected argument.
fn file_arg_index(raw: &[OsString]) -> usize {
    // Each prefix is skipped at most once, in LaunchServices order:
    // a second `--` is a positional file named `--` (and a second
    // `-psn_…` is not the injected argument), so it must reach
    // `unknown_arg` instead of being silently swallowed.
    let mut i = 0;
    if let Some(a) = raw.get(i) {
        if a.as_encoded_bytes().starts_with(b"-psn_") && !ends_with_mcr_suffix(a) {
            i += 1;
        }
    }
    if raw.get(i).is_some_and(|a| a == "--") {
        i += 1;
    }
    i
}

/// `--help`/`--version` as the FIRST argument (the `--play` position).
/// The GUI binaries used to ignore these and launch the GUI — headless
/// that panicked in backend init and still exited 0 — and the CLI
/// tools rejected `--version` as an unknown option. Only the first
/// argument counts, so `openrecorder file.mcr --help` keeps the
/// specified behaviour of opening the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InfoFlag {
    Help,
    Version,
}

pub fn info_flag(first_arg: Option<&OsStr>) -> Option<InfoFlag> {
    match first_arg.and_then(OsStr::to_str) {
        Some("-h" | "--help") => Some(InfoFlag::Help),
        Some("-V" | "--version") => Some(InfoFlag::Version),
        _ => None,
    }
}

/// `<name> <version>` from the workspace package version — the same
/// 0.1.0 the About dialog shows as 0.1.0.0.
pub fn version_line(name: &str) -> String {
    format!("{name} {}", env!("CARGO_PKG_VERSION"))
}

/// The known option a mistyped `arg` most likely meant, for
/// "did you mean" usage errors: a near-miss spelling (`--outpu`,
/// `--licenced`), an abbreviation (`--abortkeym`), the single-dash
/// or slash spelling of a long option (`-output`, `/help`), or a
/// case variant (`-O`). `None` when nothing is close — guessing at
/// a genuinely unknown flag (`--bogus`) would mislead. Comparison
/// ignores leading `-`/`/` and case and any `=value` tail, so the
/// caller passes the argument exactly as typed.
pub fn option_suggestion<'a>(arg: &str, known: &[&'a str]) -> Option<&'a str> {
    fn bare(option: &str) -> String {
        option
            .split('=')
            .next()
            .unwrap_or(option)
            .trim_start_matches(['-', '/'])
            .to_ascii_lowercase()
    }
    let typed = bare(arg);
    // A crafted mega-argument must not turn the suggestion scan
    // into work proportional to its length; no real option is
    // anywhere near this long.
    if typed.is_empty() || typed.len() > 64 {
        return None;
    }
    // Exact modulo dashes/slash/case (`-output`, `/help`, `-O`).
    // Prefer the longest spelling so `-help` suggests `--help`,
    // not a shorter alias that also normalises equal.
    if let Some(hit) = known
        .iter()
        .filter(|k| bare(k) == typed)
        .max_by_key(|k| k.len())
    {
        return Some(hit);
    }
    // Abbreviation: the typed text is a prefix of a known option
    // (`--abortkeym` -> `--abortkeymod`, never `--abortkey` just
    // because that is a prefix of the typed text). Shortest such
    // option wins (`--abortke` -> `--abortkey`).
    if typed.len() >= 3 {
        if let Some(hit) = known
            .iter()
            .filter(|k| bare(k).starts_with(&typed))
            .min_by_key(|k| bare(k).len())
        {
            return Some(hit);
        }
    }
    // Near miss by edit distance, tighter for short names: any
    // single letter is one edit from `-o`, so `-x` must not
    // "suggest" it — one/two-letter input only matches exactly
    // (handled above).
    let limit = match typed.len() {
        0..=2 => 0,
        3..=4 => 1,
        _ => 2,
    };
    known
        .iter()
        .map(|k| (edit_distance(&typed, &bare(k)), *k))
        .filter(|(d, _)| *d <= limit)
        .min_by_key(|(d, _)| *d)
        .map(|(_, k)| k)
}

/// What to add to a GUI binary's unknown-argument usage error:
/// the likely option for a near-miss spelling, or the fact that a
/// known flag was handed a value it does not take. The payload is
/// always one of the caller's known option names, never any part
/// of the typed argument, so a crafted argument (controls,
/// zero-width/bidi chars, a forged extra line in an `=value`
/// tail) cannot smuggle anything into the diagnostic through
/// the hint; the caller renders the typed argument itself
/// through its bounded escaped-line helper, as before.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnknownArgHint<'a> {
    DidYouMean(&'a str),
    DoesNotTakeValue(&'a str),
}

/// Hint for an argument a GUI binary does not understand, given
/// its `known` options (suggestion candidates) and the subset
/// `no_value` that take no `=value`. A known no-value flag handed
/// `--flag=x` is reported as such instead of as an unknown
/// argument (sending the user hunting for a spelling mistake
/// that is not there); otherwise [`option_suggestion`] names the
/// likely option for a near miss. An exact known spelling in a
/// position where it is not accepted (after `--`, a second
/// positional flag) gets no hint — suggesting it back would be
/// nonsense; the same holds for a value-taking option in its
/// exact `--name=value` spelling (`--play=x.mcr` after the
/// file), whose name [`option_suggestion`] would otherwise
/// "suggest" verbatim. `None` for a genuinely unknown argument.
pub fn unknown_arg_hint<'a>(
    arg: &str,
    known: &[&'a str],
    no_value: &[&'a str],
) -> Option<UnknownArgHint<'a>> {
    if let Some((name, _value)) = arg.split_once('=') {
        if let Some(hit) = no_value.iter().find(|k| **k == name) {
            return Some(UnknownArgHint::DoesNotTakeValue(hit));
        }
        if known.contains(&name) {
            return None;
        }
    }
    if known.contains(&arg) {
        return None;
    }
    option_suggestion(arg, known).map(UnknownArgHint::DidYouMean)
}

/// Levenshtein distance over chars (option names are short ASCII,
/// but a typed argument need not be).
fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut cur = vec![i + 1];
        for (j, cb) in b.iter().enumerate() {
            cur.push(
                (prev[j] + usize::from(ca != *cb))
                    .min(prev[j + 1] + 1)
                    .min(cur[j] + 1),
            );
        }
        prev = cur;
    }
    prev[b.len()]
}

/// `std::env::args()` panics on non-UTF-8 argv. Lossy argv for
/// callers that take NO path argument (the launcher's
/// `nominimize`/help/version checks, argument counting): a
/// non-UTF-8 argument can never lossy-decode INTO a known flag, so
/// it still lands in the unknown-argument usage error, with U+FFFD
/// only in the diagnostic. Anything that opens a path from argv
/// must use `args_os` + [`parse_cli_args`] instead — the `--play`
/// file and the GUI `.mcr` argument stay `OsString` end-to-end so
/// a non-UTF-8 path (legal on Unix) opens byte-for-byte.
pub fn env_args_lossy() -> impl Iterator<Item = String> {
    std::env::args_os().map(|a| a.to_string_lossy().into_owned())
}

/// `EndsWith(".mcr")` (CurrentCulture, case-sensitive:
/// collation-ignorable chars are skipped, so `"x.m\u{AD}cr"` and
/// `"x.mcr\u{200B}"` match while `"X.MCR"` does not) for an
/// argument that may be non-UTF-8. The lossy view is used for
/// CLASSIFICATION ONLY — the path itself stays `OsString`
/// verbatim everywhere it is opened or forwarded. It classifies
/// exactly: valid UTF-8 (the ASCII suffix and any ignorable
/// chars included) survives lossy decoding unchanged, and each
/// invalid byte sequence becomes U+FFFD, a significant character
/// that is neither ignorable nor part of `.mcr` — so a non-UTF-8
/// stem keeps the culture rules its UTF-8 twin gets, instead of
/// falling back to a raw byte-suffix check that rejected
/// ignorable-carrying names as unknown arguments.
fn ends_with_mcr_suffix(arg: &OsStr) -> bool {
    eng::primitives::culture_ends_with(&arg.to_string_lossy(), ".mcr")
}

/// Parse `args` (typically `std::env::args_os().skip(1)`). Path
/// arguments stay `OsString` verbatim; only the exact-match flag
/// checks compare against ASCII spellings, which a non-UTF-8
/// argument can never satisfy.
pub fn parse_cli_args<I, S>(args: I) -> CliArgs
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let raw: Vec<OsString> = args
        .into_iter()
        .map(|a| a.as_ref().to_os_string())
        .collect();

    // `CmdArgsList[1].EndsWith(".mcr")` — first arg only,
    // case-sensitive, culture-aware (see [`ends_with_mcr_suffix`]).
    // `Replace("\"", "")` happens at the LoadFile call site, so the raw arg
    // keeps its quotes for the EndsWith check.
    let file = raw
        .get(file_arg_index(&raw))
        .filter(|a| ends_with_mcr_suffix(a))
        .map(|a| remove_quote_chars(a));

    // Headless: `args[0] == "--play"` and a second argument exists
    // (the reference design `Program.Main`: `args.Length >= 2 && args[0] == "--play"`),
    // or the `--play=<file>` spelling with a non-empty value. An
    // empty value in either spelling (`--play=`, `--play ""` — a
    // shell variable that expanded away) is the missing-file usage
    // error, not a file named "". The quoted-empty spelling
    // (`--play '""'`, `--play='""'` — nested quoting copied from a
    // script/task definition) is the same: `main` strips one
    // surrounding quote pair before opening, so it named the empty
    // path and failed with a bare "cannot read : ..." instead of
    // the usage error the runner/compile quoted-empty paths get.
    let headless_play = match raw.first() {
        Some(first) if first == "--play" => {
            // `--play -- <file>` takes the separator every other
            // surface accepts before a dash-leading path (the GUI
            // positional, compile and runner all do); without it
            // the conventional spelling was an extra-argument
            // usage error. A file literally named `--` is then
            // `--play -- --` (or `--play=--`), like compile.
            let file_index = if raw.get(1).is_some_and(|a| a == "--") {
                2
            } else {
                1
            };
            raw.get(file_index)
                .filter(|v| !strip_surrounding_quote_pair(v).is_empty())
                // A detached `=value` tail in the space form
                // (`--play =x.mcr`) is the spacing mistake
                // `headless_play_detached_equals_arg` names, not
                // a file called `=x.mcr`; after `--` it is the
                // literal file again.
                .filter(|v| {
                    file_index != 1
                        || strip_surrounding_quote_pair(v).as_encoded_bytes().first() != Some(&b'=')
                })
                .cloned()
        }
        Some(first) => strip_ascii_prefix_os(first, "--play=")
            .filter(|v| !strip_surrounding_quote_pair(v).is_empty()),
        None => None,
    };

    CliArgs {
        file,
        headless_play,
        autoplay_flag: raw.iter().any(|a| a == "/a"),
        autoclose_flag: raw.iter().any(|a| a == "/c"),
        scheduler_flag: raw.iter().any(|a| a == "/sched"),
        restart_admin_flag: raw.iter().any(|a| a == "/restart-admin"),
        raw,
    }
}

/// `Replace("\"", "")` on an OS string: drop every `"` byte from the
/// encoded form. Safe on both encodings `as_encoded_bytes` yields
/// (UTF-8 on Unix, WTF-8 on Windows): multi-byte sequences never
/// contain the ASCII `"` byte, so the remainder stays validly
/// encoded.
fn remove_quote_chars(arg: &OsStr) -> OsString {
    let bytes: Vec<u8> = arg
        .as_encoded_bytes()
        .iter()
        .copied()
        .filter(|b| *b != b'"')
        .collect();
    // SAFETY: removing ASCII bytes from a validly encoded OsStr
    // keeps it validly encoded (see above).
    unsafe { OsString::from_encoded_bytes_unchecked(bytes) }
}

/// Strip ONE surrounding quote pair from a path argument, byte-wise
/// so a non-UTF-8 path stays verbatim: the GUI binary's `--play`
/// branch mirrors `Environment.GetCommandLineArgs` this way, so a
/// quoted spelling copied from a script or task definition
/// (`--play '"C:\My Macros\x.mcr"'`) plays the named file. The
/// runner's positional file argument must agree — it used to look
/// for a file literally named `"x.mcr"` and fail, so the same
/// quoted spelling played via `--play` but not via
/// `openrecorder-run`. Only the outer pair goes (`""x.mcr""` keeps
/// its inner quotes, a lone `"` is untouched), never
/// `trim_matches`, which would eat literal quote chars that are
/// part of the name.
pub fn strip_surrounding_quote_pair(arg: &OsStr) -> &OsStr {
    let bytes = arg.as_encoded_bytes();
    if bytes.len() >= 2 && bytes.first() == Some(&b'"') && bytes.last() == Some(&b'"') {
        // SAFETY: stripping ASCII bytes at both ends of a validly
        // encoded OsStr keeps it validly encoded.
        unsafe { OsStr::from_encoded_bytes_unchecked(&bytes[1..bytes.len() - 1]) }
    } else {
        arg
    }
}

/// Strip an ASCII prefix (`--play=`) from an OS string, keeping the
/// remainder's bytes verbatim — the value may be a non-UTF-8 path
/// that `to_str` would reject whole.
fn strip_ascii_prefix_os(value: &OsStr, prefix: &str) -> Option<OsString> {
    let rest = value.as_encoded_bytes().strip_prefix(prefix.as_bytes())?;
    // SAFETY: stripping an ASCII prefix at a byte boundary of a
    // validly encoded OsStr keeps the remainder validly encoded.
    Some(unsafe { OsString::from_encoded_bytes_unchecked(rest.to_vec()) })
}

/// `Program.IsAutoPlayFileOnStart`.
pub fn is_autoplay_file_on_start(args: &CliArgs, auto_play_shell_open: bool) -> bool {
    args.file.is_some() && (auto_play_shell_open || args.autoplay_flag) && !args.scheduler_flag
}

/// `MainForm._bAutoClose` — the specified assignment lives inside the `.mcr`
/// branch, so without a file argument autoclose can never engage.
pub fn is_autoclose_after_playback(args: &CliArgs, auto_close_shell_open: bool) -> bool {
    args.file.is_some() && (auto_close_shell_open || args.autoclose_flag)
}

/// Everything the interactive shell needs from the command line — the
/// parsed equivalent of the `CmdArgsList` checks scattered through
/// `Program.Main` and `MainForm`'s ctor/`Shown`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UiLaunch {
    /// `.mcr` to load into the command list on startup (`LoadFile`).
    pub file: Option<OsString>,
    /// `IsAutoPlayFileOnStart` — replay once after load, then apply the
    /// `_bAutoPlayAlreadyLaunched` guard (never re-autoplay).
    pub autoplay: bool,
    /// `_bAutoClose` — exit the process after the autoplay finishes.
    pub autoclose: bool,
    /// `/sched` — open the scheduler entry on startup (with or without a
    /// file, per `MainForm_Shown`).
    pub scheduler: bool,
}

/// Resolve [`UiLaunch`] against persisted settings (`AutoPlayShellOpen` /
/// `AutoCloseShellOpen`).
pub fn ui_launch(args: &CliArgs, settings: &eng::Settings) -> UiLaunch {
    UiLaunch {
        file: args.file.clone(),
        autoplay: is_autoplay_file_on_start(args, settings.auto_play_shell_open),
        autoclose: is_autoclose_after_playback(args, settings.auto_close_shell_open),
        scheduler: args.scheduler_flag,
    }
}

// ---------------------------------------------------------------------------
// Headless `--play` (scheduler path — HeadlessHost + PlaybackEngine)
// ---------------------------------------------------------------------------

/// Outcome of a completed headless run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeadlessOutcome {
    /// `PlaybackEvent::Finished` was observed.
    pub finished: bool,
    /// `PlaybackEngine::last_cmd_played` at finish.
    pub last_cmd_played: isize,
}

/// Run `commands` to completion on the supplied hosts — the shared core of
/// [`play_text_headless`] and [`play_file_headless`], split out so tests can
/// inject [`eng::MockHost`] instead of the real headless backend.
///
/// Blocks the calling thread until `PlaybackEvent::Finished`, exactly like
/// the specified `ManualResetEventSlim` wait in the reference design `RunHeadless`.
pub fn run_headless_playback(
    commands: Vec<eng::SharedCommand>,
    settings: eng::Settings,
    platform: Box<dyn eng::PlatformHost>,
    playback: Box<dyn eng::PlaybackHost>,
) -> HeadlessOutcome {
    run_headless_playback_anchored(commands, settings, platform, playback, None)
}

/// [`run_headless_playback`] for commands loaded from `anchor_file`:
/// relative PLAY MACRO paths anchor to that file's folder first,
/// CWD fallback.
pub fn run_headless_playback_anchored(
    commands: Vec<eng::SharedCommand>,
    settings: eng::Settings,
    platform: Box<dyn eng::PlatformHost>,
    playback: Box<dyn eng::PlaybackHost>,
    anchor_file: Option<&Path>,
) -> HeadlessOutcome {
    // Playback always goes through `MacroCommandsCollection.Add`, which
    // inlines PLAY MACRO children — `load_commands` on the raw slice would
    // skip expansion entirely.
    let collection = eng::collection::playback_collection_anchored(commands, anchor_file);
    let engine = eng::PlaybackEngine::new(platform, playback, settings);
    // No strip / Play-again surface: a pause press queued during
    // the run must not dispatch after the finish and restart the
    // completed macro while the process is exiting.
    engine.set_invalidate_playback_chords_on_finish(true);
    engine.load_collection(&collection);

    let (tx, rx) = mpsc::channel::<isize>();
    engine.add_event_handler(move |event| match event {
        eng::PlaybackEvent::Finished { last_cmd_played } => {
            let _ = tx.send(last_cmd_played);
        }
        // A headless run has no strip to show the status on: without
        // this, a pause (hotkey / pause-on-mouse / PAUSE PLAYBACK with
        // no terminal to answer its Enter prompt) or a WAIT FOR USER
        // looks like a silent hang in the terminal/scheduler log. The
        // status text itself names the resume/abort hotkeys.
        eng::PlaybackEvent::StatusChanged(status) if headless_status_is_notice(&status) => {
            openrecorder_engine::err_line!(
                "openrecorder: {}",
                crate::bounded_display_line(&status)
            );
        }
        _ => {}
    });
    engine.start();
    // The engine always emits Finished (finish or abort); a disconnected
    // channel means the engine was dropped mid-run — report unfinished.
    match rx.recv() {
        Ok(last_cmd_played) => HeadlessOutcome {
            finished: true,
            last_cmd_played,
        },
        Err(_) => HeadlessOutcome {
            finished: false,
            last_cmd_played: 0,
        },
    }
}

/// Statuses a headless run must surface on stderr (see
/// `run_headless_playback`): the two states where playback blocks
/// indefinitely waiting for the user. Playing/finished statuses stay
/// silent, matching the old headless output.
fn headless_status_is_notice(status: &str) -> bool {
    status.starts_with("Paused.") || status.starts_with("Waiting for user")
}

/// `--play` on already-parsed command text: strict `ReadCommandsFromFile`
/// semantics ([`eng::mcr::parse_commands`] — `<int> : ` delay prefixes,
/// first malformed line aborts), persisted settings.
///
/// The PLATFORM host is the real OS backend ([`backends::create_host`]) —
/// matching `PlatformHost.Register()` before `RunHeadless`, so input
/// injection / screen capture / clipboard / hotkeys / `WAIT FOR USER` all
/// work under `--play`. Only the playback-PROMPT role stays headless
/// (`HeadlessHost`), exactly like the reference design.
///
/// Exit-code contract (matches the reference design `RunHeadless`): `1` when the
/// macro parses to zero commands (missing/unreadable/empty), `0` after
/// `Finished`. The runner path agrees for the same input: a plain
/// `.mcr` via `openrecorder-run` also exits 1 on empty and uses the
/// recorder's full persisted settings (see `play_payload_source` in
/// `lib.rs` for the agreed APP-8 contract); only compiled exes /
/// `.mcrpack`s keep the extp exit-0-on-empty behaviour.
///
/// Headless playback also takes the playback-only lock
/// (`SingleInstanceGuard::try_acquire_playback`, APP-10): a second
/// `--play` while one is running exits `1` instead of injecting input
/// concurrently. The UI instance is unaffected — the lock is separate
/// from the recorder guard by design.
pub fn play_text_headless(text: &str) -> i32 {
    play_text_headless_platform(
        text,
        None,
        eng::backends::create_host,
        || eng::SingleInstanceGuard::try_acquire_playback().map(Some),
        || {},
    )
}

/// Injectable variant of [`play_text_headless`] — tests pass a headless or
/// mock platform host so no real OS backend is touched.
///
/// Tests also run WITHOUT the playback lock (`Ok(None)`): unit tests
/// share one process and would otherwise exclude each other. The
/// production lock behaviour is covered by tests calling
/// `play_text_headless_platform` directly with a stub acquire.
pub fn play_text_headless_with(text: &str, platform: Box<dyn eng::PlatformHost>) -> i32 {
    play_text_headless_platform(text, None, || platform, || Ok(None), || {})
}

fn play_text_headless_platform(
    text: &str,
    anchor_file: Option<&Path>,
    make_platform: impl FnOnce() -> Box<dyn eng::PlatformHost>,
    acquire_playback_lock: impl FnOnce() -> Result<Option<eng::SingleInstanceGuard>, eng::AcquireError>,
    before_playback: impl FnOnce(),
) -> i32 {
    // `ReadCommandsFromFile`: delay-prefix aware, first malformed line
    // aborts the whole parse (the specified throw surfaces as a nonzero exit).
    let commands = match eng::mcr::parse_commands(text) {
        Ok(cmds) => cmds,
        Err(e) => {
            openrecorder_engine::err_line!("openrecorder: {}", crate::bounded_error_line(&e));
            return 1;
        }
    };
    if commands.is_empty() {
        openrecorder_engine::err_line!("Empty macro.");
        return 1;
    }

    // Headless playback takes the playback-only lock (APP-10): `--play`
    // bypasses the single-instance check by design, so without this
    // two overlapping runs would inject input simultaneously. The guard
    // is held until this function returns, i.e. for the whole playback.
    // Parse/empty failures above already returned, so a refused run
    // never masks a bad macro — and a bad macro never masks a refusal.
    let _playback_guard = match acquire_playback_lock() {
        Ok(guard) => guard,
        Err(eng::AcquireError::AlreadyRunning) => {
            openrecorder_engine::err_line!(
                "openrecorder: another headless playback (--play) is already running; \
                 refusing to play concurrently"
            );
            return 1;
        }
        Err(eng::AcquireError::Io(e)) => {
            // Same degraded-run policy as the UI path's Io fallback
            // (main.rs): a broken config dir must not wedge scheduled
            // playback — warn and continue unguarded.
            openrecorder_engine::err_line!(
                "openrecorder: playback lock unavailable ({}); continuing unguarded",
                crate::bounded_error_line(&e)
            );
            None
        }
    };

    // Validation and the lock both passed — only now may the GUI
    // binary fire its one-shot macOS permission prompts, still
    // before the platform host exists.
    before_playback();

    // Same headless-fallback caveat as `play_payload_impl`: on OSes
    // where `create_host()` is `HeadlessHost` every OS service the
    // macro uses is a no-op, so the run exits 0 having done nothing.
    // Linux is excluded since ENG-10: `create_host()` is the real X11
    // `LinuxHost`, which warns itself when no DISPLAY is usable.
    #[cfg(all(not(target_os = "macos"), not(windows), not(target_os = "linux")))]
    openrecorder_engine::err_line!(
        "openrecorder: warning: no OS backend on this platform — \
         input, screen, window and clipboard commands will be no-ops"
    );

    // `host.IsStoppedFunc = () => engine.IsStopped`: the playback proxy
    // already ORs the engine stop flag, so a constant-false predicate gives
    // identical `is_stopped` semantics (same wiring as `play_payload`).
    let mut playback_host = eng::HeadlessHost::new_without_backend_warning();
    playback_host.set_is_stopped_func(|| false);

    run_headless_playback_anchored(
        commands,
        eng::load_settings(),
        make_platform(),
        Box::new(playback_host),
        anchor_file,
    );
    0
}

/// `--play file.mcr` — read the file then [`play_text_headless`].
/// A `.mcrpack` or compiled exe instead gets the runner's payload
/// semantics headlessly (trailer settings, exit 0 on empty — see
/// `play_file_headless_platform`). Unreadable files exit `1` like an
/// empty macro (`ReadCommandsFromFile` returns an empty list for a
/// missing file -> `cmds.Count == 0` -> 1).
pub fn play_file_headless(path: &Path) -> i32 {
    play_file_headless_with_before_playback(path, || {})
}

/// [`play_file_headless`] with a hook the GUI binary uses for the
/// macOS permission prompts: `before_playback` runs only once the
/// file is known to be readable, parseable and non-empty (a plain
/// `.mcr`) and the playback lock is held — immediately before the
/// platform host is created. A missing/corrupt/empty file therefore
/// exits `1` without firing one-shot permission prompts the user
/// would grant only to learn the macro cannot play, and an empty
/// compiled exe / `.mcrpack` (exit `0`, nothing to play) does not
/// prompt either. The file is still read exactly once, so
/// `--play /dev/stdin` and other FIFOs keep working.
pub fn play_file_headless_with_before_playback(path: &Path, before_playback: impl FnOnce()) -> i32 {
    play_file_headless_platform(
        path,
        eng::backends::create_host,
        || eng::SingleInstanceGuard::try_acquire_playback().map(Some),
        before_playback,
    )
}

/// Injectable variant of [`play_file_headless`] — see
/// [`play_text_headless_with`].
pub fn play_file_headless_with(path: &Path, platform: Box<dyn eng::PlatformHost>) -> i32 {
    play_file_headless_platform(path, || platform, || Ok(None), || {})
}

fn play_file_headless_platform(
    path: &Path,
    make_platform: impl FnOnce() -> Box<dyn eng::PlatformHost>,
    acquire_playback_lock: impl FnOnce() -> Result<Option<eng::SingleInstanceGuard>, eng::AcquireError>,
    before_playback: impl FnOnce(),
) -> i32 {
    // `File.OpenText` semantics (BOM sniff + lone-\r line splitting).
    // Read bytes + `decode_csharp_bytes` rather than
    // `read_text_csharp(&path.to_string_lossy())` so a non-UTF-8 path
    // doesn't get U+FFFD baked in before the open (zmp) — the capped
    // byte read takes the `Path` verbatim and the decode is identical.
    // The cap (engine macro cap for text, template+payload for a
    // compiled exe) bounds `--play /dev/stdin`, a FIFO, or a huge
    // file: oversize input exits 1 with a clear error instead of
    // being read into RAM without limit or silently truncated, and
    // a device/socket/directory path fails fast before any read.
    let bytes = match crate::read_payload_file_bytes(path) {
        Ok(bytes) => bytes,
        Err(e) => {
            openrecorder_engine::err_line!(
                "openrecorder: cannot read {}: {}",
                crate::bounded_path_line(path),
                crate::bounded_error_line(&e)
            );
            return 1;
        }
    };
    // A `.mcrpack` or a compiled exe is the SAME macro the runner
    // plays, so `--play` must use the runner's source semantics
    // (APP-8): trailer consumed as playback settings, extp settings
    // isolation, exit 0 on empty. Decoding either as plain macro text
    // silently skipped the trailer as an unknown line under the full
    // recorder settings (wrong abort/pause hotkeys, hideplaybox and
    // blockinput ignored) — and a compiled exe was garbage-parsed as
    // binary text. A foreign executable (no embedded payload) fails
    // loudly, like the runner. Plain `.mcr` and any other text file
    // keep the recorder contract below.
    // Classify by the shared name check so `--play` and the
    // runner agree on every spelling: a leading-dot `.mcrpack`
    // (no `Path::extension()` in Rust), and on Windows a
    // trailing-dot/space or stream spelling that resolves to
    // the canonical pack name, must not fall into the plain-text
    // contract (full recorder settings, exit-1-on-empty) while
    // `openrecorder-run` plays the same file as a pack (trailer
    // settings, exit-0-on-empty).
    let is_pack = crate::payload_name_kind(path) == crate::PayloadNameKind::McrPack;
    match crate::payload_from_bytes(&bytes) {
        Ok((text, crate::PayloadSource::CompiledExe)) => crate::play_payload_source_headless_with(
            &text,
            crate::PayloadSource::CompiledExe,
            Some(path),
            make_platform,
            acquire_playback_lock,
            before_playback,
        ),
        Ok((text, _)) if is_pack => crate::play_payload_source_headless_with(
            &text,
            crate::PayloadSource::RawMcrPack,
            Some(path),
            make_platform,
            acquire_playback_lock,
            before_playback,
        ),
        Ok((text, _)) => play_text_headless_platform(
            &text,
            Some(path),
            make_platform,
            acquire_playback_lock,
            before_playback,
        ),
        Err(e) => {
            openrecorder_engine::err_line!(
                "openrecorder: {}: {}",
                crate::bounded_path_line(path),
                crate::bounded_display_line(&format!("{e:#}"))
            );
            1
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> eng::Settings {
        eng::Settings::default()
    }

    // ---------- parse_cli_args ----------

    #[test]
    fn parse_no_args() {
        let a = parse_cli_args(Vec::<String>::new());
        assert_eq!(a, CliArgs::default());
    }

    #[test]
    fn parse_positional_mcr() {
        let a = parse_cli_args(["C:\\macros\\test.mcr"]);
        assert_eq!(a.file.as_deref(), Some(OsStr::new("C:\\macros\\test.mcr")));
        assert!(!a.autoplay_flag && !a.autoclose_flag && !a.scheduler_flag);
        assert_eq!(a.headless_play, None);
    }

    #[test]
    fn parse_mcr_is_first_arg_only_and_case_sensitive() {
        // C# checks CmdArgsList[1] only: a .mcr in a later position is ignored.
        let a = parse_cli_args(["/a", "x.mcr"]);
        assert_eq!(a.file, None);
        assert!(a.autoplay_flag);
        // Uppercase suffix does NOT match (case-sensitive EndsWith).
        let a = parse_cli_args(["X.MCR"]);
        assert_eq!(a.file, None);
        // Non-.mcr first arg.
        let a = parse_cli_args(["notes.txt"]);
        assert_eq!(a.file, None);
    }

    #[test]
    fn parse_mcr_endswith_is_culture_aware() {
        // `EndsWith(".mcr")` is culture-sensitive: the soft hyphen
        // (U+00AD, a collation-ignorable) inside the suffix is skipped,
        // so `"x.m\u{AD}cr"` still ends with `".mcr"`. An ordinal
        // `ends_with` would reject it.
        let a = parse_cli_args(["x.m\u{AD}cr"]);
        assert_eq!(a.file.as_deref(), Some(OsStr::new("x.m\u{AD}cr")));
        // Ignorables at the boundary are not part of the match either:
        // `"x.mcr\u{AD}"` ends with `.mcr` under the culture rules.
        let a = parse_cli_args(["x.mcr\u{AD}"]);
        assert_eq!(a.file.as_deref(), Some(OsStr::new("x.mcr\u{AD}")));
        // Still case-sensitive: `"x.McR"` does not match.
        let a = parse_cli_args(["x.McR"]);
        assert_eq!(a.file, None);
    }

    #[test]
    fn parse_switches_are_exact_and_case_sensitive() {
        let a = parse_cli_args(["x.mcr", "/A", "/C", "/Sched"]);
        assert!(!a.autoplay_flag && !a.autoclose_flag && !a.scheduler_flag);
        let a = parse_cli_args(["x.mcr", "/a", "/c", "/sched"]);
        assert!(a.autoplay_flag && a.autoclose_flag && a.scheduler_flag);
        // Switches work without a file arg too (/sched alone opens scheduler).
        let a = parse_cli_args(["/sched"]);
        assert!(a.scheduler_flag && a.file.is_none());
        // Internal elevated-relaunch handoff flag: exact match, and
        // it must not be mistaken for the macro file.
        let a = parse_cli_args(["x.mcr", "/restart-admin"]);
        assert!(a.restart_admin_flag && a.file.as_deref() == Some(OsStr::new("x.mcr")));
        let a = parse_cli_args(["/restart-admin"]);
        assert!(a.restart_admin_flag && a.file.is_none());
        let a = parse_cli_args(["x.mcr"]);
        assert!(!a.restart_admin_flag);
        // Embedded in another arg does not count (Contains is whole-string).
        let a = parse_cli_args(["x.mcr", "/auto"]);
        assert!(!a.autoplay_flag);
    }

    #[test]
    fn parse_quote_quirk_matches_csharp() {
        // C# checks `EndsWith(".mcr")` BEFORE `Replace("\"","")`, so an
        // argument that still carries surrounding quotes fails the check
        // (GetCommandLineArgs normally strips them already, making this
        // unreachable in practice — kept verbatim for fidelity).
        let a = parse_cli_args(["\"x.mcr\""]);
        assert_eq!(a.file, None);
        // An arg that ends in .mcr but contains embedded quotes gets them
        // stripped by the specified Replace at the LoadFile call site.
        let a = parse_cli_args(["my\"macro.mcr"]);
        assert_eq!(a.file.as_deref(), Some(OsStr::new("mymacro.mcr")));
    }

    #[test]
    fn strip_surrounding_quote_pair_strips_one_pair_only() {
        // The runner positional shares the `--play` spelling
        // rule: one outer pair goes, inner/lone quotes are part
        // of the name and stay.
        assert_eq!(
            strip_surrounding_quote_pair(OsStr::new("\"my macro.mcr\"")),
            OsStr::new("my macro.mcr")
        );
        assert_eq!(
            strip_surrounding_quote_pair(OsStr::new("\"\"x.mcr\"\"")),
            OsStr::new("\"x.mcr\"")
        );
        assert_eq!(
            strip_surrounding_quote_pair(OsStr::new("\"")),
            OsStr::new("\"")
        );
        assert_eq!(
            strip_surrounding_quote_pair(OsStr::new("x.mcr")),
            OsStr::new("x.mcr")
        );
        assert_eq!(
            strip_surrounding_quote_pair(OsStr::new("\"\"")),
            OsStr::new("")
        );
    }

    #[test]
    fn forwarded_file_arg_is_raw_not_quote_stripped() {
        // `LastOpenFile` gets `CmdArgsList[1]` verbatim — the
        // `Replace("\"", "")` strip only happens at the first-instance
        // `LoadFile` call site, so forwarding must NOT use `file`.
        let a = parse_cli_args(["my\"macro.mcr"]);
        assert_eq!(a.file.as_deref(), Some(OsStr::new("mymacro.mcr")));
        // The quote survives (only the relative spelling is
        // absolutized for the running instance — see
        // `forwarded_relative_file_arg_is_absolutized_for_running_instance`).
        let forwarded = a.forwarded_file_arg().expect("file forwarded");
        assert!(
            forwarded
                .as_os_str()
                .as_encoded_bytes()
                .ends_with(b"my\"macro.mcr"),
            "forwarded {forwarded:?} lost the raw quote"
        );
        // No `.mcr` first arg -> nothing forwarded (C# writes "").
        let a = parse_cli_args(["/a"]);
        assert_eq!(a.forwarded_file_arg(), None);
        // Spaces survive untouched.
        let a = parse_cli_args(["C:\\my macros\\a b.mcr", "/a"]);
        let forwarded = a.forwarded_file_arg().expect("file forwarded");
        assert!(
            forwarded
                .as_os_str()
                .as_encoded_bytes()
                .ends_with(b"a b.mcr"),
            "forwarded {forwarded:?} lost the spaced name"
        );
    }

    #[test]
    fn forwarded_relative_file_arg_is_absolutized_for_running_instance() {
        // A second instance launched from a terminal forwards the raw
        // relative arg; the RUNNING instance would resolve it against
        // ITS cwd — opening a same-named macro from the wrong directory
        // (or silently nothing). The forwarding side is the only one
        // whose cwd gives the relative spelling its meaning, so it
        // absolutizes before sending.
        let a = parse_cli_args(["sub/rel.mcr"]);
        let forwarded = a.forwarded_file_arg().expect("file forwarded");
        assert!(
            Path::new(&forwarded).is_absolute(),
            "forwarded relative path {forwarded:?}"
        );
        assert!(
            forwarded.ends_with("rel.mcr"),
            "forwarded {forwarded:?} lost the file name"
        );
    }

    #[test]
    fn parse_headless_play() {
        let a = parse_cli_args(["--play", "/tmp/x.mcr"]);
        assert_eq!(a.headless_play.as_deref(), Some(OsStr::new("/tmp/x.mcr")));
        // --play must be the FIRST arg; and it needs a second argument.
        let a = parse_cli_args(["x.mcr", "--play", "y.mcr"]);
        assert_eq!(a.headless_play, None);
        assert_eq!(a.file.as_deref(), Some(OsStr::new("x.mcr")));
        let a = parse_cli_args(["--play"]);
        assert_eq!(a.headless_play, None);
        // Case-sensitive.
        let a = parse_cli_args(["--PLAY", "x.mcr"]);
        assert_eq!(a.headless_play, None);
    }

    #[test]
    fn info_flag_only_as_first_arg() {
        assert_eq!(info_flag(Some(OsStr::new("--help"))), Some(InfoFlag::Help));
        assert_eq!(info_flag(Some(OsStr::new("-h"))), Some(InfoFlag::Help));
        assert_eq!(
            info_flag(Some(OsStr::new("--version"))),
            Some(InfoFlag::Version)
        );
        assert_eq!(info_flag(Some(OsStr::new("-V"))), Some(InfoFlag::Version));
        assert_eq!(info_flag(Some(OsStr::new("x.mcr"))), None);
        assert_eq!(info_flag(Some(OsStr::new("--play"))), None);
        assert_eq!(info_flag(None), None);
        assert!(version_line("openrecorder").starts_with("openrecorder 0."));
    }

    #[test]
    fn option_suggestion_names_near_miss_only() {
        let known = ["-o", "--output", "--abortkey", "--abortkeymod", "--help"];
        // Typo, abbreviation, single-dash/slash long form, case.
        assert_eq!(option_suggestion("--outpu", &known), Some("--output"));
        assert_eq!(option_suggestion("-output", &known), Some("--output"));
        assert_eq!(option_suggestion("/help", &known), Some("--help"));
        assert_eq!(option_suggestion("-O", &known), Some("-o"));
        assert_eq!(option_suggestion("--abortky", &known), Some("--abortkey"));
        // Abbreviation resolves to the longer option it prefixes,
        // not the shorter one that prefixes the typed text.
        assert_eq!(
            option_suggestion("--abortkeym", &known),
            Some("--abortkeymod")
        );
        // An `=value` tail does not hide the option name.
        assert_eq!(
            option_suggestion("--outputx=x.exe", &known),
            Some("--output")
        );
        // Nothing close: no guess, however short or long the input.
        assert_eq!(option_suggestion("--bogus", &known), None);
        assert_eq!(option_suggestion("-x", &known), None);
        assert_eq!(option_suggestion("-", &known), None);
        assert_eq!(option_suggestion("", &known), None);
        assert_eq!(
            option_suggestion(&format!("--{}", "o".repeat(200)), &known),
            None
        );
    }

    #[test]
    fn unknown_arg_hint_suggests_gui_and_launcher_near_misses() {
        // The GUI binary's public options (`--play` takes a value,
        // the rest do not) and the launcher's (none take a value).
        let gui = [
            "/a",
            "/c",
            "/sched",
            "--play",
            "-h",
            "--help",
            "-V",
            "--version",
        ];
        let gui_no_value = [
            "/a",
            "/c",
            "/sched",
            "/restart-admin",
            "-h",
            "--help",
            "-V",
            "--version",
        ];
        let launcher = ["nominimize", "-h", "--help", "-V", "--version"];
        // Near-miss typo / wrong prefix / case names the likely
        // option, like the compile/runner usage errors already do.
        for (arg, want) in [
            ("--playy", "--play"),
            ("--ply", "--play"),
            ("-play", "--play"),
            ("--sched", "/sched"),
            ("/schd", "/sched"),
            ("/A", "/a"),
            ("-a", "/a"),
            ("--hel", "--help"),
            ("--verson", "--version"),
            // An `=value` tail does not hide a near-miss name.
            ("--playy=x.mcr", "--play"),
        ] {
            assert_eq!(
                unknown_arg_hint(arg, &gui, &gui_no_value),
                Some(UnknownArgHint::DidYouMean(want)),
                "{arg}"
            );
        }
        for (arg, want) in [
            ("nominimze", "nominimize"),
            ("NoMinimize", "nominimize"),
            ("--nominimize", "nominimize"),
            ("nominimise", "nominimize"),
            ("--hel", "--help"),
        ] {
            assert_eq!(
                unknown_arg_hint(arg, &launcher, &launcher),
                Some(UnknownArgHint::DidYouMean(want)),
                "{arg}"
            );
        }
        // Genuinely unknown / far arguments get no guess, and an
        // exact known spelling in a position where it is not
        // accepted (after `--`, or a second `nominimize`) is not
        // "suggested" back at the user.
        for arg in [
            "--bogus",
            "--minimised",
            "notes.txt",
            "x.mcr",
            "/a",
            "--help",
        ] {
            assert_eq!(unknown_arg_hint(arg, &gui, &gui_no_value), None, "{arg}");
        }
        for arg in ["--bogus", "--minimised", "x.mcr", "nominimize"] {
            assert_eq!(unknown_arg_hint(arg, &launcher, &launcher), None, "{arg}");
        }
        // A known flag handed an `=value` it does not take is
        // reported as such, not as an unknown argument; `--play`
        // DOES take a value, so it is never reported this way.
        for (arg, want) in [
            ("/a=1", "/a"),
            ("/sched=x", "/sched"),
            ("--help=x", "--help"),
            ("-V=x", "-V"),
        ] {
            assert_eq!(
                unknown_arg_hint(arg, &gui, &gui_no_value),
                Some(UnknownArgHint::DoesNotTakeValue(want)),
                "{arg}"
            );
        }
        assert_eq!(
            unknown_arg_hint("nominimize=1", &launcher, &launcher),
            Some(UnknownArgHint::DoesNotTakeValue("nominimize"))
        );
        // `--play` DOES take an `=value`, so `--play=x.mcr` is an
        // exact known spelling: it only reaches the unknown-arg
        // error in a position where it is not accepted (after the
        // file), and suggesting `--play` back at
        // the user would be nonsense — no hint, like the bare
        // exact spelling above.
        assert_eq!(unknown_arg_hint("--play=x.mcr", &gui, &gui_no_value), None);
        assert_eq!(unknown_arg_hint("--play=", &gui, &gui_no_value), None);
        // The hint only ever carries a known option name, never
        // any part of the typed argument: a value (or name) full
        // of controls / zero-width chars cannot forge a line or
        // smuggle escapes through the hint. The caller renders
        // the typed argument itself through its bounded escaped
        // line helper, as before.
        for arg in [
            "--help=\nforged\u{1b}[31m",
            "/a=\u{200b}\u{202e}x",
            "--play\u{200b}",
        ] {
            match unknown_arg_hint(arg, &gui, &gui_no_value) {
                Some(UnknownArgHint::DidYouMean(name))
                | Some(UnknownArgHint::DoesNotTakeValue(name)) => {
                    assert!(
                        gui.contains(&name) || gui_no_value.contains(&name),
                        "{arg:?} -> {name:?}"
                    );
                    assert!(
                        !name.contains(['\n', '\u{1b}', '\u{200b}', '\u{202e}']),
                        "{name:?}"
                    );
                }
                None => {}
            }
        }
        assert_eq!(
            unknown_arg_hint("--help=\nforged", &gui, &gui_no_value),
            Some(UnknownArgHint::DoesNotTakeValue("--help"))
        );
    }

    #[test]
    fn bare_play_flag_is_a_usage_error_not_a_gui_launch() {
        // `--play` with no file must be distinguishable from "no
        // headless request" so `main` exits 1 with usage instead of
        // launching the GUI (a scheduled `--play` whose file argument
        // expanded away hung / exited 0 and never played).
        assert!(parse_cli_args(["--play"]).headless_play_missing_file());
        assert!(!parse_cli_args(["--play", "x.mcr"]).headless_play_missing_file());
        assert!(!parse_cli_args(Vec::<String>::new()).headless_play_missing_file());
        assert!(!parse_cli_args(["x.mcr"]).headless_play_missing_file());
        // Only the FIRST arg counts, like headless_play itself.
        assert!(!parse_cli_args(["x.mcr", "--play"]).headless_play_missing_file());
    }

    #[test]
    fn play_empty_file_arg_is_missing_file_usage_error() {
        // `--play ""` (a shell variable that expanded away) must be
        // the same missing-file usage error as `--play=`: it used to
        // become a file named "" and fail later with a bare
        // "cannot read : ..." — after the macOS permission prompts
        // in `main`, which run before the file is even opened.
        let a = parse_cli_args(["--play", ""]);
        assert_eq!(a.headless_play, None);
        assert!(a.headless_play_missing_file());
        assert!(!a.headless_play_extra_args());
        assert_eq!(a.unknown_arg(), None);
        // Still missing (not extra) when more args follow the empty
        // value — `main` reports the usage error either way.
        let a = parse_cli_args(["--play", "", "x.mcr"]);
        assert!(a.headless_play_missing_file());
    }

    #[test]
    fn play_quoted_empty_file_arg_is_missing_file_usage_error() {
        // The quoted-empty spelling (`--play '""'`, copied from a
        // script/task definition with nested quoting) strips to
        // the empty path in `main`, so it must be the same
        // missing-file usage error as `--play ""` / `--play=` —
        // the runner and compile binaries already treat their
        // quoted-empty path arguments that way. It used to become
        // a file named `""`, strip to `` in `main`, and fail with
        // a bare "cannot read : ..." instead of the usage error.
        for args in [
            vec!["--play", "\"\""],
            vec!["--play=\"\""],
            vec!["--play", "--", "\"\""],
        ] {
            let a = parse_cli_args(args.clone());
            assert_eq!(a.headless_play, None, "{args:?}");
            assert!(a.headless_play_missing_file(), "{args:?}");
            assert!(!a.headless_play_extra_args(), "{args:?}");
            assert_eq!(a.unknown_arg(), None, "{args:?}");
        }
        // Still missing (not extra) when more args follow.
        let a = parse_cli_args(["--play", "\"\"", "x.mcr"]);
        assert!(a.headless_play_missing_file());
        // A quoted real path still plays (one pair stripped in
        // `main`), and a double-quoted name keeps its inner pair.
        let a = parse_cli_args(["--play", "\"x.mcr\""]);
        assert_eq!(a.headless_play.as_deref(), Some(OsStr::new("\"x.mcr\"")));
        assert!(!a.headless_play_missing_file());
        let a = parse_cli_args(["--play=\"\"x.mcr\"\""]);
        assert_eq!(
            a.headless_play.as_deref(),
            Some(OsStr::new("\"\"x.mcr\"\""))
        );
        assert!(!a.headless_play_missing_file());
    }

    #[test]
    fn play_detached_equals_value_is_a_usage_error_not_a_file() {
        // `--play =x.mcr` (a space inside the documented
        // `--play=<file>` spelling) used to play a file literally
        // named `=x.mcr` — or fail with a bare cannot-read for
        // that name — instead of the usage error the compile
        // tool's value options already give for their detached
        // `=value` tail. The quoted spellings compose the same
        // way (`="x.mcr"`, `"=x.mcr"`), and a bare `=` names no
        // file at all.
        for args in [
            vec!["--play", "=x.mcr"],
            vec!["--play", "=\"x.mcr\""],
            vec!["--play", "\"=x.mcr\""],
            vec!["--play", "="],
        ] {
            let a = parse_cli_args(args.clone());
            assert_eq!(a.headless_play, None, "{args:?}");
            assert!(a.headless_play_missing_file(), "{args:?}");
            assert_eq!(
                a.headless_play_detached_equals_arg(),
                Some(OsStr::new(args[1])),
                "{args:?}"
            );
            assert!(!a.headless_play_extra_args(), "{args:?}");
            assert_eq!(a.unknown_arg(), None, "{args:?}");
        }
        // A file genuinely starting with `=` still plays via the
        // inline spelling, after the `--` separator, or with a
        // directory prefix; `=` later in a name is untouched.
        for (args, want) in [
            (vec!["--play==x.mcr"], "=x.mcr"),
            (vec!["--play", "--", "=x.mcr"], "=x.mcr"),
            (vec!["--play", "./=x.mcr"], "./=x.mcr"),
            (vec!["--play", "x=1.mcr"], "x=1.mcr"),
        ] {
            let a = parse_cli_args(args.clone());
            assert_eq!(
                a.headless_play.as_deref(),
                Some(OsStr::new(want)),
                "{args:?}"
            );
            assert!(!a.headless_play_missing_file(), "{args:?}");
            assert_eq!(a.headless_play_detached_equals_arg(), None, "{args:?}");
        }
    }

    #[test]
    fn play_equals_form_plays_instead_of_launching_gui() {
        // `--play=x.mcr` (the `--name=value` spelling the compile
        // tool accepts) used to match neither `--play` nor `.mcr`,
        // so a scheduled invocation launched the GUI — hanging the
        // job or exiting 0 via the second-instance forward with the
        // macro never played, the bare-`--play` failure mode.
        let a = parse_cli_args(["--play=/tmp/x.mcr"]);
        assert_eq!(a.headless_play.as_deref(), Some(OsStr::new("/tmp/x.mcr")));
        assert!(!a.headless_play_missing_file());
        assert!(!a.headless_play_extra_args());
        // A value containing '=' survives (split on the first '=').
        let a = parse_cli_args(["--play=/tmp/a=b.mcr"]);
        assert_eq!(a.headless_play.as_deref(), Some(OsStr::new("/tmp/a=b.mcr")));
        // Empty value is the missing-file usage error, not "".
        let a = parse_cli_args(["--play="]);
        assert_eq!(a.headless_play, None);
        assert!(a.headless_play_missing_file());
        // Only the FIRST arg counts.
        let a = parse_cli_args(["x.mcr", "--play=y.mcr"]);
        assert_eq!(a.headless_play, None);
    }

    #[test]
    fn play_extra_args_are_a_usage_error_not_silently_dropped() {
        // Playback injects input: a second file or a typo'd flag
        // after `--play <file>` must fail loudly (exit 1 via main)
        // instead of playing the first file and exiting 0 — the
        // runner template already rejects both shapes.
        assert!(parse_cli_args(["--play", "a.mcr", "b.mcr"]).headless_play_extra_args());
        assert!(parse_cli_args(["--play", "a.mcr", "--bogus"]).headless_play_extra_args());
        assert!(parse_cli_args(["--play", "a.mcr", "/a"]).headless_play_extra_args());
        assert!(parse_cli_args(["--play=a.mcr", "b.mcr"]).headless_play_extra_args());
        // The plain forms have no leftovers.
        assert!(!parse_cli_args(["--play", "a.mcr"]).headless_play_extra_args());
        assert!(!parse_cli_args(["--play=a.mcr"]).headless_play_extra_args());
        // No headless request -> nothing extra, whatever follows.
        assert!(!parse_cli_args(["--play"]).headless_play_extra_args());
        assert!(!parse_cli_args(["x.mcr", "/a", "/c"]).headless_play_extra_args());
        assert!(!parse_cli_args(Vec::<String>::new()).headless_play_extra_args());
    }

    #[test]
    fn play_separator_and_extra_arg_naming() {
        // `--play -- <file>` is the separator spelling every other
        // surface accepts before a dash-leading path; it used to
        // be an extra-argument usage error (`--` taken as the
        // file, the real file dropped as the leftover).
        let a = parse_cli_args(["--play", "--", "-odd.mcr"]);
        assert_eq!(a.headless_play.as_deref(), Some(OsStr::new("-odd.mcr")));
        assert!(!a.headless_play_missing_file());
        assert!(!a.headless_play_extra_args());
        assert_eq!(a.headless_play_extra_arg(), None);
        // A file literally named `--` stays reachable after the
        // separator (and via the `=` form).
        let a = parse_cli_args(["--play", "--", "--"]);
        assert_eq!(a.headless_play.as_deref(), Some(OsStr::new("--")));
        let a = parse_cli_args(["--play=--"]);
        assert_eq!(a.headless_play.as_deref(), Some(OsStr::new("--")));
        // Separator with nothing (or an empty expansion) after it
        // is the missing-file usage error, not a file named `--`.
        for args in [vec!["--play", "--"], vec!["--play", "--", ""]] {
            let a = parse_cli_args(args.clone());
            assert_eq!(a.headless_play, None, "{args:?}");
            assert!(a.headless_play_missing_file(), "{args:?}");
            assert_eq!(a.headless_play_extra_arg(), None, "{args:?}");
        }
        // The extra argument is NAMED so the usage error can say
        // which argument to drop — second file, typo'd flag and
        // the separator form alike.
        for (args, extra) in [
            (vec!["--play", "a.mcr", "--bogus"], "--bogus"),
            (vec!["--play", "a.mcr", "b.mcr"], "b.mcr"),
            (vec!["--play=a.mcr", "--bogus"], "--bogus"),
            (vec!["--play", "--", "a.mcr", "--bogus"], "--bogus"),
            (vec!["--play", "a.mcr", "--"], "--"),
        ] {
            let a = parse_cli_args(args.clone());
            assert!(a.headless_play_extra_args(), "{args:?}");
            assert_eq!(
                a.headless_play_extra_arg(),
                Some(OsStr::new(extra)),
                "{args:?}"
            );
        }
        // No headless request -> nothing extra to name.
        assert_eq!(
            parse_cli_args(["x.mcr", "--bogus"]).headless_play_extra_arg(),
            None
        );
        assert_eq!(parse_cli_args(["--play"]).headless_play_extra_arg(), None);
    }

    #[test]
    fn headless_directory_input_exits_1_and_extensionless_text_plays() {
        // A directory as the `--play` file fails fast (exit 1,
        // nothing played) instead of a bare OS read error or a
        // hang; a plain-text macro without the `.mcr` extension
        // still plays under the plain recorder contract (the
        // empty-`.txt` exit-1 half is pinned with the pack test).
        let dir = std::env::temp_dir().join(format!("or_cli_test_dirin_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(
            play_file_headless_with(&dir, Box::new(eng::HeadlessHost::new())),
            1
        );
        let named_dir = dir.join("looks.mcr");
        std::fs::create_dir_all(&named_dir).unwrap();
        assert_eq!(
            play_file_headless_with(&named_dir, Box::new(eng::HeadlessHost::new())),
            1
        );
        for name in ["macro", "macro.txt", "macro.MCR"] {
            let f = dir.join(name);
            std::fs::write(&f, "DELAY : 1\n").unwrap();
            assert_eq!(
                play_file_headless_with(&f, Box::new(eng::HeadlessHost::new())),
                0,
                "{name}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Non-UTF-8 path arguments (legal on Unix) must survive argv
    /// parsing byte-for-byte in every spelling: the lossy argv
    /// baked U+FFFD into the name, so `--play` and the GUI open
    /// read a different file than named — and played/opened a
    /// same-mangled-name macro when one existed.
    #[cfg(unix)]
    #[test]
    fn non_utf8_path_args_survive_verbatim() {
        use std::os::unix::ffi::OsStringExt;
        let raw_path = OsString::from_vec(b"/tmp/bad-\xff-name.mcr".to_vec());
        // GUI positional `.mcr` arg.
        let a = parse_cli_args([raw_path.clone()]);
        assert_eq!(a.file.as_deref(), Some(raw_path.as_os_str()));
        assert_eq!(a.unknown_arg(), None);
        // Forwarded to the running instance verbatim (absolute).
        assert_eq!(a.forwarded_file_arg(), Some(PathBuf::from(&raw_path)));
        // `--play <file>` and `--play=<file>`.
        let a = parse_cli_args([OsString::from("--play"), raw_path.clone()]);
        assert_eq!(a.headless_play.as_deref(), Some(raw_path.as_os_str()));
        let mut eq = OsString::from("--play=");
        eq.push(&raw_path);
        let a = parse_cli_args([eq]);
        assert_eq!(a.headless_play.as_deref(), Some(raw_path.as_os_str()));
        // Relative forwarded path absolutizes without mangling.
        let rel = OsString::from_vec(b"sub/bad-\xff.mcr".to_vec());
        let a = parse_cli_args([rel.clone()]);
        let forwarded = a.forwarded_file_arg().expect("file forwarded");
        assert!(forwarded.is_absolute(), "{forwarded:?}");
        assert!(forwarded
            .as_os_str()
            .as_encoded_bytes()
            .ends_with(rel.as_encoded_bytes()));
        // A non-UTF-8 non-`.mcr` arg is still an unknown-argument
        // usage error, never silently dropped or flag-matched.
        let bad = OsString::from_vec(b"--\xff".to_vec());
        let a = parse_cli_args([bad.clone()]);
        assert_eq!(a.unknown_arg(), Some(bad.as_os_str()));
        assert_eq!(a.file, None);
    }

    /// The culture-aware `.mcr` suffix check must not stop applying
    /// just because the stem is non-UTF-8: a name carrying a
    /// collation-ignorable in/after the suffix (`x.mcr<ZWSP>`,
    /// `x.m<SHY>cr`) opens when the stem is UTF-8, so its
    /// non-UTF-8 twin must open too instead of landing in the
    /// unknown-argument usage error — and a `-psn_…` spelling of
    /// such a name is a real file, not the LaunchServices
    /// argument to silently swallow. An invalid byte after the
    /// suffix is significant, not ignorable, and the check stays
    /// case-sensitive.
    #[cfg(unix)]
    #[test]
    fn non_utf8_mcr_suffix_keeps_culture_ignorable_rules() {
        use std::os::unix::ffi::OsStringExt;
        // ZWSP (U+200B) after the suffix, soft hyphen (U+00AD)
        // inside it — both collation-ignorable.
        for raw in [
            OsString::from_vec(b"/tmp/bad-\xff.mcr\xe2\x80\x8b".to_vec()),
            OsString::from_vec(b"bad-\xff.m\xc2\xadcr".to_vec()),
            OsString::from_vec(b"-psn_bad-\xff.mcr\xe2\x80\x8b".to_vec()),
        ] {
            let a = parse_cli_args([raw.clone()]);
            assert_eq!(a.file.as_deref(), Some(raw.as_os_str()), "{raw:?}");
            assert_eq!(a.unknown_arg(), None, "{raw:?}");
        }
        // Forwarding keeps the exact bytes, ignorable included.
        let raw = OsString::from_vec(b"/tmp/bad-\xff.mcr\xe2\x80\x8b".to_vec());
        let a = parse_cli_args([raw.clone()]);
        assert_eq!(a.forwarded_file_arg(), Some(PathBuf::from(&raw)));
        // An invalid byte after `.mcr` is a significant character,
        // not an ignorable: still not a macro file argument.
        let bad = OsString::from_vec(b"bad-\xff.mcr\xff".to_vec());
        let a = parse_cli_args([bad.clone()]);
        assert_eq!(a.file, None);
        assert_eq!(a.unknown_arg(), Some(bad.as_os_str()));
        // Case-sensitive even with an ignorable tail.
        let upper = OsString::from_vec(b"bad-\xff.MCR\xe2\x80\x8b".to_vec());
        let a = parse_cli_args([upper.clone()]);
        assert_eq!(a.file, None);
        assert_eq!(a.unknown_arg(), Some(upper.as_os_str()));
    }

    #[test]
    fn unknown_args_are_usage_errors_not_silent_gui_launches() {
        // Typo'd flags, non-.mcr files and extra positionals used to
        // be dropped while the GUI opened empty (hanging scheduled
        // jobs / exiting 0 via the second-instance forward).
        for (args, bad) in [
            (vec!["--ply", "x.mcr"], "--ply"),
            (vec!["--bogus"], "--bogus"),
            (vec!["/A", "x.mcr"], "/A"),
            (vec!["x.mcr", "/autoplay"], "/autoplay"),
            (vec!["notes.txt"], "notes.txt"),
            (vec!["X.MCR"], "X.MCR"),
            (vec!["a.mcr", "b.mcr"], "b.mcr"),
            // `--play` is only accepted as the first argument, in
            // either spelling.
            (vec!["x.mcr", "--play=y.mcr"], "--play=y.mcr"),
            (vec!["/a", "x.mcr"], "x.mcr"),
            (vec![""], ""),
            (vec!["x.mcr", ""], ""),
            (vec!["--", "--help"], "--help"),
            (vec!["--", "x.mcr", "/a"], "/a"),
            (vec!["--", "notes.txt"], "notes.txt"),
            // Help/version are only honoured as the first argument
            // and only ignored after a file: after a switch (or the
            // LaunchServices prefix) with no file they used to be
            // silently dropped while the GUI opened empty.
            (vec!["/a", "--help"], "--help"),
            (vec!["/c", "--version"], "--version"),
            (vec!["/sched", "-V"], "-V"),
            (vec!["-psn_0_12345", "--help"], "--help"),
        ] {
            assert_eq!(
                parse_cli_args(args.clone()).unknown_arg(),
                Some(OsStr::new(bad)),
                "{args:?}"
            );
        }
        // Everything documented stays accepted.
        for args in [
            vec![],
            vec!["x.mcr"],
            vec!["x.mcr", "/a", "/c"],
            vec!["/sched"],
            vec!["/a", "/c"],
            vec!["x.mcr", "/sched", "/restart-admin"],
            vec!["-odd.mcr"],
            vec!["--", "-odd.mcr"],
            vec!["--", "x.mcr"],
            vec!["--"],
            // Only the first argument triggers help/version; after
            // the file they stay ignored (specified behaviour).
            vec!["x.mcr", "--help"],
            vec!["x.mcr", "/a", "-V"],
            vec!["-psn_0_12345", "x.mcr", "--help"],
            vec!["--help"],
            vec!["--version"],
            // macOS LaunchServices injects -psn_… into bundled apps.
            vec!["-psn_0_12345"],
            vec!["-psn_0_12345", "x.mcr", "/a"],
            // --play errors are owned by the headless checks.
            vec!["--play", "x.mcr", "--bogus"],
            vec!["--play"],
        ] {
            assert_eq!(parse_cli_args(args.clone()).unknown_arg(), None, "{args:?}");
        }
        // The separator / -psn_ prefix still finds the file.
        assert_eq!(
            parse_cli_args(["--", "-odd.mcr"]).file.as_deref(),
            Some(OsStr::new("-odd.mcr"))
        );
        assert_eq!(
            parse_cli_args(["-psn_0_12345", "x.mcr"]).file.as_deref(),
            Some(OsStr::new("x.mcr"))
        );
        let a = parse_cli_args(["--", "sub/rel.mcr"]);
        assert!(a.forwarded_file_arg().unwrap().ends_with("rel.mcr"));
    }

    #[test]
    fn quoted_empty_gui_arg_is_the_empty_argument_error() {
        // The quoted-empty spelling (`openrecorder '""'`, copied
        // from a script/task definition with nested quoting) is
        // the same expanded-away variable as a bare empty
        // argument: the runner/compile surfaces and `--play`
        // already report it as the empty/missing argument, and
        // the GUI caller prints its "empty argument" line for an
        // empty `unknown_arg`. It used to be reported as an
        // unknown argument literally named `""`, in every
        // position — positional, extra after the file/switch,
        // after `--`, and extra after the `--play` file.
        for args in [
            vec!["\"\""],
            vec!["x.mcr", "\"\""],
            vec!["/a", "\"\""],
            vec!["--", "\"\""],
            vec!["-psn_0_12345", "\"\""],
        ] {
            let a = parse_cli_args(args.clone());
            assert_eq!(a.unknown_arg(), Some(OsStr::new("")), "{args:?}");
        }
        assert_eq!(parse_cli_args(["\"\""]).file, None);
        for args in [
            vec!["--play", "x.mcr", "\"\""],
            vec!["--play=x.mcr", "\"\""],
        ] {
            let a = parse_cli_args(args.clone());
            assert_eq!(
                a.headless_play_extra_arg(),
                Some(OsStr::new("")),
                "{args:?}"
            );
        }
        // Only ONE quote pair is the empty spelling: a
        // double-quoted empty name and a lone quote stay unknown
        // arguments named verbatim, and a quoted real path keeps
        // the specified first-arg behaviour (the `.mcr` check
        // runs before any quote strip, so it is not opened).
        assert_eq!(
            parse_cli_args(["\"\"\"\""]).unknown_arg(),
            Some(OsStr::new("\"\"\"\""))
        );
        assert_eq!(
            parse_cli_args(["x.mcr", "\""]).unknown_arg(),
            Some(OsStr::new("\""))
        );
        let a = parse_cli_args(["\"x.mcr\""]);
        assert_eq!(a.file, None);
        assert_eq!(a.unknown_arg(), Some(OsStr::new("\"x.mcr\"")));
        assert_eq!(
            parse_cli_args(["--play", "x.mcr", "\"y.mcr\""]).headless_play_extra_arg(),
            Some(OsStr::new("\"y.mcr\""))
        );
    }

    #[test]
    fn separator_and_psn_are_skipped_at_most_once() {
        // Only ONE leading `--` is the separator and only one
        // leading `-psn_…` is the LaunchServices argument: a second
        // one is a positional the launch does not understand, not
        // something to silently swallow on the way to the file.
        assert_eq!(
            parse_cli_args(["--", "--"]).unknown_arg(),
            Some(OsStr::new("--"))
        );
        assert_eq!(
            parse_cli_args(["--", "--", "x.mcr"]).unknown_arg(),
            Some(OsStr::new("--"))
        );
        assert_eq!(
            parse_cli_args(["--", "-psn_0_12345"]).unknown_arg(),
            Some(OsStr::new("-psn_0_12345"))
        );
        assert_eq!(
            parse_cli_args(["-psn_0_1", "-psn_0_2", "x.mcr"]).unknown_arg(),
            Some(OsStr::new("-psn_0_2"))
        );
        // The single-skip forms still find the file, and repeated
        // known switches stay accepted (idempotent) — but after a
        // `--` separator only the file itself is allowed, so a
        // switch after it is still an unknown argument.
        let a = parse_cli_args(["-psn_0_12345", "--", "-odd.mcr"]);
        assert_eq!(a.file.as_deref(), Some(OsStr::new("-odd.mcr")));
        assert_eq!(a.unknown_arg(), None);
        let a = parse_cli_args(["x.mcr", "/a", "/a"]);
        assert!(a.autoplay_flag);
        assert_eq!(a.unknown_arg(), None);
        // `--play` takes its file verbatim, dash-leading included.
        let a = parse_cli_args(["--play", "-odd.mcr"]);
        assert_eq!(a.headless_play.as_deref(), Some(OsStr::new("-odd.mcr")));
        assert!(!a.headless_play_extra_args());
    }

    // ---------- gating matrix ----------

    #[test]
    fn autoplay_requires_file_flag_or_setting_and_not_sched() {
        let s_off = settings();
        let s_on = eng::Settings {
            auto_play_shell_open: true,
            ..eng::Settings::default()
        };

        // No file -> never autoplay.
        let a = parse_cli_args(["/a"]);
        assert!(!is_autoplay_file_on_start(&a, false));
        assert!(!is_autoplay_file_on_start(&a, true));

        // File + neither /a nor setting -> no autoplay.
        let a = parse_cli_args(["x.mcr"]);
        assert!(!is_autoplay_file_on_start(&a, s_off.auto_play_shell_open));
        // File + /a -> autoplay.
        let a = parse_cli_args(["x.mcr", "/a"]);
        assert!(is_autoplay_file_on_start(&a, false));
        // File + AutoPlayShellOpen -> autoplay.
        let a = parse_cli_args(["x.mcr"]);
        assert!(is_autoplay_file_on_start(&a, s_on.auto_play_shell_open));
        // /sched vetoes autoplay even with /a and the setting.
        let a = parse_cli_args(["x.mcr", "/a", "/sched"]);
        assert!(!is_autoplay_file_on_start(&a, false));
        assert!(!is_autoplay_file_on_start(&a, true));
        // Switches before the file still count (Contains scans all args),
        // but the file must still be args[0].
        let a = parse_cli_args(["x.mcr", "/a", "/c"]);
        assert!(is_autoplay_file_on_start(&a, false));
    }

    #[test]
    fn autoclose_requires_file_and_flag_or_setting() {
        // No file -> _bAutoClose stays false (C# assigns inside file branch).
        let a = parse_cli_args(["/c"]);
        assert!(!is_autoclose_after_playback(&a, false));
        assert!(!is_autoclose_after_playback(&a, true));
        // File alone -> false with default settings.
        let a = parse_cli_args(["x.mcr"]);
        assert!(!is_autoclose_after_playback(&a, false));
        // File + /c.
        let a = parse_cli_args(["x.mcr", "/c"]);
        assert!(is_autoclose_after_playback(&a, false));
        // File + AutoCloseShellOpen setting.
        let a = parse_cli_args(["x.mcr"]);
        assert!(is_autoclose_after_playback(
            &a,
            eng::Settings {
                auto_close_shell_open: true,
                ..eng::Settings::default()
            }
            .auto_close_shell_open
        ));
    }

    #[test]
    fn ui_launch_bundles_flags() {
        let s = eng::Settings {
            auto_play_shell_open: true,
            auto_close_shell_open: true,
            ..eng::Settings::default()
        };
        let a = parse_cli_args(["x.mcr", "/c"]);
        let l = ui_launch(&a, &s);
        assert_eq!(l.file.as_deref(), Some(OsStr::new("x.mcr")));
        assert!(l.autoplay); // setting supplies /a
        assert!(l.autoclose);
        assert!(!l.scheduler);

        let a = parse_cli_args(["x.mcr", "/sched"]);
        let l = ui_launch(&a, &s);
        assert!(!l.autoplay); // /sched vetoes autoplay
        assert!(l.autoclose);
        assert!(l.scheduler);

        let a = parse_cli_args(["/sched"]);
        let l = ui_launch(&a, &s);
        assert_eq!(l.file, None);
        assert!(!l.autoplay && !l.autoclose);
        assert!(l.scheduler);
    }

    // ---------- headless --play ----------

    #[test]
    fn headless_status_notice_covers_blocking_states_only() {
        // Paused / waiting-for-user block indefinitely with no strip
        // to show it — those surface on stderr. Playing stays silent.
        assert!(headless_status_is_notice(
            "Paused. Ctrl+P to resume, Ctrl+Q to abort"
        ));
        assert!(headless_status_is_notice("Waiting for user..."));
        assert!(!headless_status_is_notice(
            "Playing... Ctrl+Q to abort, Ctrl+P to pause"
        ));
        assert!(!headless_status_is_notice("Stopped."));
    }

    #[test]
    fn headless_runs_commands_to_finished() {
        // MockHost stands in for both platform and playback roles; the
        // engine worker executes DELTAs and emits Finished.
        let commands = crate::parse_commands_tolerant("DELAY : 1\nDELAY : 1\n").commands;
        assert_eq!(commands.len(), 2);

        let platform = eng::MockHost::new();
        let playback = eng::MockHost::new();
        playback.set_is_stopped(false);

        let outcome =
            run_headless_playback(commands, settings(), Box::new(platform), Box::new(playback));
        assert!(outcome.finished);
        assert_eq!(outcome.last_cmd_played, 2);
    }

    #[test]
    fn headless_empty_macro_exits_1() {
        assert_eq!(play_text_headless(""), 1);
        assert_eq!(play_text_headless("   \n  \n"), 1);
        assert_eq!(play_text_headless("NOT A COMMAND\n"), 1);
    }

    #[test]
    fn headless_file_missing_exits_1() {
        let dir = std::env::temp_dir().join(format!("or_cli_test_missing_{}", std::process::id()));
        let missing = dir.join("does-not-exist.mcr");
        assert_eq!(play_file_headless(&missing), 1);
    }

    #[test]
    fn headless_oversize_file_exits_1_without_playing() {
        // A macro over the engine byte cap must fail clearly (exit 1,
        // nothing played) instead of being read into RAM whole
        // before the parse cap applies. Sparse file: the metadata
        // check rejects it without a 256 MiB read.
        let dir = std::env::temp_dir().join(format!("or_cli_test_huge_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let huge = dir.join("huge.mcr");
        std::fs::File::create(&huge)
            .unwrap()
            .set_len(eng::mcr::MAX_MACRO_FILE_BYTES + 1)
            .unwrap();
        assert_eq!(
            play_file_headless_with(&huge, Box::new(eng::HeadlessHost::new())),
            1
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `--play` on an ordinary FIFO (the `/dev/stdin` shape) still
    /// reads to EOF and plays — the byte cap bounds the stream.
    /// Devices/sockets/directories fail fast instead (pinned in the
    /// app lib reader tests); only the FIFO is exempt.
    #[cfg(unix)]
    #[test]
    fn headless_fifo_macro_plays_to_completion() {
        let dir = std::env::temp_dir().join(format!("or_cli_test_fifo_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let fifo = dir.join("macro.mcr");
        let _ = std::fs::remove_file(&fifo);
        assert!(std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success());
        let writer_fifo = fifo.clone();
        let writer = std::thread::spawn(move || {
            std::fs::write(&writer_fifo, "DELAY : 1\n").unwrap();
        });
        assert_eq!(
            play_file_headless_with(&fifo, Box::new(eng::HeadlessHost::new())),
            0
        );
        writer.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn headless_file_plays_to_completion() {
        let dir = std::env::temp_dir().join(format!("or_cli_test_play_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mcr = dir.join("tiny.mcr");
        std::fs::write(&mcr, "DELAY : 1\nCOMMENT : hi\nDELAY : 1\n").unwrap();
        // Inject a headless platform host — the public entry points use the
        // real OS backend, which a unit test must not touch.
        assert_eq!(
            play_file_headless_with(&mcr, Box::new(eng::HeadlessHost::new())),
            0
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn headless_play_mcrpack_uses_runner_semantics() {
        // `--play file.mcrpack` must agree with `openrecorder-run
        // file.mcrpack` (APP-8 same-macro contract): the trailer is
        // consumed as playback settings and an empty/trailer-only pack
        // exits 0 (extp has no empty check), instead of the trailer
        // being skipped as an unknown line under full recorder
        // settings and empty exiting 1 like a plain `.mcr`.
        let dir = std::env::temp_dir().join(format!("or_cli_test_pack_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let trailer = "abortkey=65;abortkeymod=0;pausekey=66;pausekeymod=0;\
                       hideplaybox=1;blockinput=1";
        for (name, text) in [
            ("empty.mcrpack", String::new()),
            ("trailer.mcrpack", trailer.to_string()),
            ("keys.MCRPACK", format!("DELAY : 1\n{trailer}")),
            // A file literally named `.mcrpack` is a pack too:
            // `Path::extension()` is `None` for leading-dot names,
            // so an extension-only check misclassifies it as plain
            // text (full recorder settings, exit-1-on-empty) while
            // the runner plays the same file as a pack.
            (".mcrpack", String::new()),
            (".MCRPACK", trailer.to_string()),
        ] {
            let pack = dir.join(name);
            std::fs::write(&pack, &text).unwrap();
            assert_eq!(
                play_file_headless_with(&pack, Box::new(eng::HeadlessHost::new())),
                0,
                "{name}"
            );
        }
        // A malformed pack still fails the strict parse, like the runner.
        let bad = dir.join("bad.mcrpack");
        std::fs::write(&bad, format!("DELAY : notanint\n{trailer}")).unwrap();
        assert_eq!(
            play_file_headless_with(&bad, Box::new(eng::HeadlessHost::new())),
            1
        );
        // Plain `.mcr`/other text keeps the recorder contract: empty
        // exits 1 (no widening to arbitrary extensions).
        for name in ["empty.mcr", "empty.txt"] {
            let f = dir.join(name);
            std::fs::write(&f, "").unwrap();
            assert_eq!(
                play_file_headless_with(&f, Box::new(eng::HeadlessHost::new())),
                1,
                "{name}"
            );
        }
        // Off Windows the trailing dot is literal: `empty.mcrpack.`
        // is a different file from the pack `empty.mcrpack` and
        // keeps the plain-text exit-1-on-empty contract (only the
        // Windows namespace strips it to the canonical name).
        #[cfg(not(windows))]
        {
            let f = dir.join("empty.mcrpack.");
            std::fs::write(&f, "").unwrap();
            assert_eq!(
                play_file_headless_with(&f, Box::new(eng::HeadlessHost::new())),
                1
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn headless_play_compiled_exe_extracts_payload() {
        // `--play compiled.exe` must play the embedded payload (tolerant
        // runner parse, trailer settings, exit 0 on empty), not decode
        // the binary as macro text and play whatever command-looking
        // strings happen to be inside it. A foreign exe (no payload)
        // fails instead of garbage-parsing to "Empty macro."
        let dir = std::env::temp_dir().join(format!("or_cli_test_exe_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let trailer = "abortkey=65;abortkeymod=0;pausekey=66;pausekeymod=0;\
                       hideplaybox=1;blockinput=0";
        let compiled = dir.join("macro.exe");
        std::fs::write(
            &compiled,
            crate::append_payload(
                b"MZfake-template",
                format!("DELAY : 1\n{trailer}").as_bytes(),
            ),
        )
        .unwrap();
        assert_eq!(
            play_file_headless_with(&compiled, Box::new(eng::HeadlessHost::new())),
            0
        );
        let empty_compiled = dir.join("empty.exe");
        std::fs::write(
            &empty_compiled,
            crate::append_payload(b"MZfake-template", trailer.as_bytes()),
        )
        .unwrap();
        assert_eq!(
            play_file_headless_with(&empty_compiled, Box::new(eng::HeadlessHost::new())),
            0
        );
        let foreign = dir.join("foreign.exe");
        std::fs::write(&foreign, b"\x7fELF\x02\x01\x01\x00FAKE").unwrap();
        assert_eq!(
            play_file_headless_with(&foreign, Box::new(eng::HeadlessHost::new())),
            1
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---------- headless --play playback lock (APP-10) ----------

    #[test]
    fn headless_play_refused_while_playback_lock_held() {
        // The platform host must never be created: a refused run injects
        // nothing and starts no engine.
        let created = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let created2 = std::sync::Arc::clone(&created);
        let code = play_text_headless_platform(
            "DELAY : 1\n",
            None,
            move || {
                created2.store(true, std::sync::atomic::Ordering::SeqCst);
                Box::new(eng::HeadlessHost::new())
            },
            || Err(eng::AcquireError::AlreadyRunning),
            || {},
        );
        assert_eq!(code, 1);
        assert!(!created.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn headless_play_proceeds_when_lock_io_fails() {
        // Degraded-run policy (same as the UI Io fallback): warn and
        // play unguarded rather than wedging scheduled playback.
        let code = play_text_headless_platform(
            "DELAY : 1\n",
            None,
            || Box::new(eng::HeadlessHost::new()),
            || {
                Err(eng::AcquireError::Io(std::io::Error::new(
                    std::io::ErrorKind::Other,
                    "test lock failure",
                )))
            },
            || {},
        );
        assert_eq!(code, 0);
    }

    /// The GUI binary's macOS permission prompts ride the
    /// `before_playback` hook: they must fire only after the file
    /// has been read, parsed, found non-empty and the playback lock
    /// taken — never for a missing/corrupt/empty file (exit 1), an
    /// empty pack (exit 0, nothing to play) or a lock refusal — and
    /// always before the platform host is created.
    #[test]
    fn headless_play_before_playback_fires_only_after_validation() {
        use std::cell::RefCell;
        use std::rc::Rc;
        let dir = std::env::temp_dir().join(format!("or_cli_test_before_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let trailer = "abortkey=65;abortkeymod=0;pausekey=66;pausekeymod=0;                       hideplaybox=1;blockinput=0";
        let write = |name: &str, bytes: &[u8]| {
            let f = dir.join(name);
            std::fs::write(&f, bytes).unwrap();
            f
        };
        // (file, expected exit, expected hook/host events)
        let cases: Vec<(std::path::PathBuf, i32, Vec<&str>)> = vec![
            (dir.join("missing.mcr"), 1, vec![]),
            (write("empty.mcr", b""), 1, vec![]),
            (write("bad.mcr", b"DELAY : notanint\n"), 1, vec![]),
            (
                write(
                    "bad.mcrpack",
                    format!("DELAY : notanint\n{trailer}").as_bytes(),
                ),
                1,
                vec![],
            ),
            (
                write("foreign.exe", b"\x7fELF\x02\x01\x01\x00FAKE"),
                1,
                vec![],
            ),
            (write("empty.mcrpack", b""), 0, vec![]),
            (write("ok.mcr", b"DELAY : 1\n"), 0, vec!["before", "host"]),
            (
                write("ok.mcrpack", format!("DELAY : 1\n{trailer}").as_bytes()),
                0,
                vec!["before", "host"],
            ),
        ];
        for (file, want_code, want_events) in cases {
            let events: Rc<RefCell<Vec<&'static str>>> = Rc::default();
            let host_events = Rc::clone(&events);
            let hook_events = Rc::clone(&events);
            let code = play_file_headless_platform(
                &file,
                move || {
                    host_events.borrow_mut().push("host");
                    Box::new(eng::HeadlessHost::new())
                },
                || Ok(None),
                move || hook_events.borrow_mut().push("before"),
            );
            assert_eq!(code, want_code, "{}", file.display());
            assert_eq!(*events.borrow(), want_events, "{}", file.display());
        }
        // A valid macro refused by the playback lock plays nothing,
        // so it must not prompt (or create a host) either.
        let events: Rc<RefCell<Vec<&'static str>>> = Rc::default();
        let host_events = Rc::clone(&events);
        let hook_events = Rc::clone(&events);
        let code = play_file_headless_platform(
            &dir.join("ok.mcr"),
            move || {
                host_events.borrow_mut().push("host");
                Box::new(eng::HeadlessHost::new())
            },
            || Err(eng::AcquireError::AlreadyRunning),
            move || hook_events.borrow_mut().push("before"),
        );
        assert_eq!(code, 1);
        assert!(events.borrow().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn headless_play_excluded_by_real_playback_lock() {
        let dir = std::env::temp_dir().join(format!("or_cli_test_playlock_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // Hold the lock for this dir like a concurrent --play run would.
        let _held = eng::SingleInstanceGuard::try_acquire_playback_in(&dir).unwrap();
        let dir2 = dir.clone();
        let code = play_text_headless_platform(
            "DELAY : 1\n",
            None,
            || Box::new(eng::HeadlessHost::new()),
            move || eng::SingleInstanceGuard::try_acquire_playback_in(&dir2).map(Some),
            || {},
        );
        assert_eq!(code, 1);
        drop(_held);
        // Released: the same acquire now succeeds and the macro plays.
        let dir3 = dir.clone();
        let code = play_text_headless_platform(
            "DELAY : 1\n",
            None,
            || Box::new(eng::HeadlessHost::new()),
            move || eng::SingleInstanceGuard::try_acquire_playback_in(&dir3).map(Some),
            || {},
        );
        assert_eq!(code, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
