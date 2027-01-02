//! `openrecorder-compile` — compile a `.mcr` into a standalone exe
//! (internal design notes E5). Port of the the specification CLI surface:
//!
//! ```text
//! openrecorder-compile <input.mcr> -o <output.exe>
//!     [--runner <path/to/openrecorder-run>]
//!     [--abortkey <vk|name>] [--abortkeymod <0-15|names>]
//!     [--pausekey <vk|name>] [--pausekeymod <0-15|names>]
//!     [--hideplaybox[=true|false]] [--blockinput[=true|false]]
//!     [--licensed[=true|false]] [--force]
//! ```
//!
//! Key arguments accept a Windows VK code or a key name understood by
//! `vk_by_key_name` (e.g. `--abortkey Q --abortkeymod 2`). A VK code
//! is a byte (0..=255): the runner's trailer parser drops anything
//! above 255 to unbound, so larger values are rejected here instead
//! of compiling into a hotkey that can never fire. The LWin/RWin
//! codes 91/92 are rejected the same way: the trailer writer drops
//! them to unbound (a bare Win press is the Win modifier, not a
//! capturable hotkey key), so accepting `--abortkey 91` would
//! silently compile an exe with no abort hotkey. `0`, `none`/`None`,
//! `KeyCode0` and negative values are legal explicit unbinds — the
//! engine's `vk <= 0` guard skips registration, failing closed.
//! Abort and pause on the same chord (alias
//! spellings included) are likewise rejected: the runner arms
//! abort first, so pause would silently never fire.
//! Long options also accept the `--name=value` form; a detached
//! `=value` token after a value option (`--output =out.exe`, a
//! space inside that spelling) is rejected instead of naming a
//! file literally called `=out.exe`. Path
//! arguments (input, `-o`/`--output`, `--runner`) strip one
//! surrounding quote pair, like `--play` and the runner
//! positional, so a quoted spelling copied from a script or
//! task definition names the same file on every surface;
//! the key/modifier/bool option values strip one pair too,
//! so a definition that quotes every value parses whole.
//! Defaults come from `CompiledExeSettings::default()` (Q+Ctrl abort,
//! P+Ctrl pause).
//!
//! The `--hideplaybox` / `--blockinput` flags default from the live
//! `settings.json` (the specified behaviour embeds the live Settings), so a bare
//! flag only ever SETS them — pass `=false` to unset a seeded value
//! (e.g. `--hideplaybox=false` when `settings.json` has
//! `hideplaybox=1`). `--licensed` overrides the persisted licence
//! check for the 30-command trial cap (bare = licensed); `--force`
//! skips the overwrite confirmation for an existing `-o` output.

use std::ffi::{OsStr, OsString};
use std::io::{self, BufRead, Read as _, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{bail, Context, Result};
use openrecorder_app as app;
use openrecorder_engine as eng;

#[derive(Debug)]
struct Args {
    input: PathBuf,
    output: Option<PathBuf>,
    runner: Option<PathBuf>,
    settings: eng::CompiledExeSettings,
    /// `--licensed[=true|false]` — when `Some`, overrides the persisted
    /// licence check for the trial cap instead of reading the store.
    licensed_override: Option<bool>,
    /// `--force` — replace an existing `-o` output without asking.
    force: bool,
}

const USAGE: &str = "usage: openrecorder-compile <input.mcr> -o|--output <output.exe> \
     [--runner <path>] [--abortkey <vk|name>] [--abortkeymod <n|names>] \
     [--pausekey <vk|name>] [--pausekeymod <n|names>] \
     [--hideplaybox[=true|false]] [--blockinput[=true|false]] \
     [--licensed[=true|false]] [--force]\n\
     (long options also accept --name=value; use -- before a dash-leading \
     input path; VK codes must be within -65535..=255)";

/// Whether `s` is shaped like a decimal integer (optional sign,
/// then digits) — used to tell an overflowing VK code apart from
/// an unrecognised key name when `i32` parsing fails.
fn is_integer_shaped(s: &str) -> bool {
    let digits = s.strip_prefix(|c| c == '+' || c == '-').unwrap_or(s);
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

fn parse_key(value: &str, flag: &str) -> Result<i32> {
    // `.NET int.TryParse` accepts surrounding whitespace — trim so
    // `--abortkey " 81 "` behaves like the specified behaviour.
    let trimmed = value.trim();
    if trimmed.is_empty() {
        bail!("{flag} requires a non-empty value");
    }
    let vk = if let Ok(vk) = trimmed.parse::<i32>() {
        vk
    } else if is_integer_shaped(trimmed) {
        // A plain integer that `i32` cannot hold is an out-of-range
        // VK code, not an unrecognised key name.
        bail!(
            "{flag}: VK code `{}` out of range — expected -65535..=255",
            app::bounded_display_line(trimmed)
        );
    } else {
        let vk = eng::vk_by_key_name(trimmed);
        if vk != 0 {
            vk
        } else if eng::is_unbound_key_name(trimmed)
            || eng::keycode_escape_tail(trimmed)
                .is_some_and(|tail| tail.trim().parse::<i32>() == Ok(0))
        {
            // `vk_by_key_name` returns 0 both for an unknown name
            // and for the recognised unbound spellings — `none`
            // (the name shown for VK 0) and the `KeyCode0` escape,
            // exactly as the edit dialog keeps both valid. They
            // mean the same explicit unbind as `--abortkey 0`, so
            // they must not bail as "unrecognised". Recognition
            // goes through the lookup's own escape tail, so the
            // Kelvin-sign spelling it accepts for other codes
            // (`\u{212A}eyCode5`) is accepted for 0 too, while a
            // collation-ignorable in the prefix stays unrecognised
            // like one inside any other key name.
            0
        } else if eng::keycode_escape_tail(trimmed)
            .is_some_and(|tail| is_integer_shaped(tail.trim()))
        {
            // `KeyCode<digits>` past `i32` range: recognised shape,
            // out-of-range code (in-range tails returned above via
            // `vk_by_key_name`, including the range check below).
            bail!(
                "{flag}: VK code `{}` out of range — expected -65535..=255",
                app::bounded_display_line(trimmed)
            );
        } else {
            bail!(
                "{flag}: unrecognised key `{}` — pass a VK code or a key name",
                app::bounded_display_line(value)
            )
        }
    };
    // A VK code is a byte: the runner's trailer parser sanitizes
    // anything above 255 to unbound (0), so accepting e.g. `300`
    // (or `KeyCode300`) here would compile "successfully" into an
    // exe whose abort/pause hotkey silently never fires. Reject it
    // at compile time instead. Negatives stay legal:
    // `PlaybackEngine` skips `vk <= 0` registration, so `-1` fails
    // closed as an explicit unbind.
    if !(-0xFFFF..=0xFF).contains(&vk) {
        bail!("{flag}: VK code {vk} out of range — expected -65535..=255");
    }
    // LWin/RWin (91/92) are in byte range but still cannot be a
    // hotkey key: the trailer writer/reader sanitize them to
    // unbound (0), as the settings store does — a bare Win press
    // is the Win modifier, so no capture control can produce them
    // as the key of a chord. Accepting `--abortkey 91` (or the
    // `LWin`/`KeyCode91` spellings) here compiled "successfully"
    // into an exe whose abort hotkey silently never fires, the
    // same dead-hotkey outcome the range check above rejects.
    // Fail fast and point at the two spellings that do mean
    // something: explicit unbind, or Win as a modifier bit.
    if vk == 91 || vk == 92 {
        let name = if vk == 91 { "LWin" } else { "RWin" };
        bail!(
            "{flag}: VK code {vk} ({name}) cannot be a hotkey key — \
             the Win key is a modifier, so the compiled exe would \
             silently have no hotkey; pass 0 or none to leave it \
             unbound, or pick another key and add the Win modifier \
             with {flag}mod 8"
        );
    }
    Ok(vk)
}

fn parse_mod(value: &str, flag: &str) -> Result<i32> {
    // Trim like `parse_key`: `.NET int.TryParse` accepts surrounding
    // whitespace, so `--abortkeymod " 2"` works like `--abortkey " 81 "`.
    if value.trim().is_empty() {
        bail!("{flag} requires a non-empty value");
    }
    // The modifier names from the chord label (`Ctrl+Alt`) load
    // as the bitmask they denote, like the settings/launcher
    // stores accept and like `parse_key` accepts the key name:
    // only the raw number worked here, so the spelling every
    // other surface shows failed. Unknown or contradictory
    // names (`Ctrl+Banana`, `None+Ctrl`) stay errors below.
    if let Some(v) = eng::settings_store::hotkey_modifiers_from_name(value.trim()) {
        return Ok(v);
    }
    // Name the flag the user actually typed (like `parse_bool_flag`
    // does) instead of a generic `--*mod`, and keep the message to
    // the expected shape rather than a raw integer-parse error.
    let v: i32 = value.trim().parse().map_err(|_| {
        anyhow::anyhow!(
            "{flag} expects a HotkeyModifiers bitmask 0-15 or modifier names \
             (e.g. Ctrl+Alt), got `{}`",
            app::bounded_display_line(value)
        )
    })?;
    if !(0..=15).contains(&v) {
        bail!(
            "{flag} expects a HotkeyModifiers bitmask 0-15 or modifier names \
             (e.g. Ctrl+Alt), got {v}"
        );
    }
    Ok(v)
}

/// Strip one surrounding quote pair from a non-path option
/// value, like the path arguments do: a script or task
/// definition that quotes every value (`--abortkey '"81"'`,
/// `--hideplaybox='"true"'`) names the same value here
/// instead of failing as an unrecognised spelling, and the
/// quoted-empty spelling becomes the empty value it names.
/// Surrounding whitespace is trimmed first, as the numeric
/// and bool parsers already allow it; only one pair goes.
fn unquote_value(value: &str) -> &str {
    app::cli::strip_surrounding_quote_pair(OsStr::new(value.trim()))
        .to_str()
        .unwrap_or(value)
}

/// The value after a detached `=` tail (`--abortkey =81`,
/// `--abortkey ="81"`, `--abortkey "=81"` — a space inside the
/// documented `--name=value` spelling), unquoted and trimmed, or
/// `None` when `value` is not such a tail. Only the space form
/// is judged: an inline `--abortkey==81` value reaches the
/// parsers as typed.
fn detached_equals_rest(value: &str) -> Option<String> {
    let rest = value.trim().strip_prefix('=')?;
    Some(unquote_value(rest).trim().to_string())
}

/// Parse a `--flag[=true|false]` value. Bare flags are handled
/// by the caller (they mean `true`); only the `=value` form
/// reaches here. The unambiguous spellings the persisted
/// stores load name the same value: `true`/`false` (any
/// case), `1`/`0` (this app's own settings/trailer spelling,
/// `hideplaybox=1`), and the word forms `yes`/`no`,
/// `on`/`off`, `enabled`/`disabled` (the shared
/// `settings_store::word_bool` grammar). Anything else —
/// garbage, `2`, the ambiguous single letters `y`/`n`/`t`/`f`
/// — errors instead of silently meaning something else.
fn parse_bool_flag(value: &str, flag: &str) -> Result<bool> {
    // Trim like the numeric parsers (`.NET bool.Parse` allows
    // surrounding whitespace): `--hideplaybox=" true "` is accepted.
    let value = unquote_value(value);
    if value.trim().is_empty() {
        bail!("{flag} requires a non-empty value\n{USAGE}");
    }
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "1" => Ok(true),
        "false" | "0" => Ok(false),
        other => match eng::settings_store::word_bool(other) {
            Some(b) => Ok(b),
            None => bail!(
                "{flag} expects true or false, got `{}`\n{USAGE}",
                app::bounded_display_line(value)
            ),
        },
    }
}

/// Ask before replacing an existing `-o` output — the UI compile path
/// has `confirm_save_overwrite` (`dialog_shell.rs`); the CLI used to
/// replace silently. Returns `true` when the compile may proceed.
/// `--force` skips the prompt; a non-interactive stdin (EOF) or
/// anything but `y`/`yes` declines. `stdin`/`stderr` are injected so
/// tests can drive the prompt without a terminal.
///
/// A prompt that cannot be delivered (stderr is a broken pipe or a
/// full disk — `2>/dev/full`, a closed log pipe under cron) declines
/// instead of erroring or blocking on an answer to a question nobody
/// saw; `--force` is the explicit escape. A stdin read error declines
/// the same way EOF does, rather than surfacing as a raw I/O error.
///
/// A symlinked output keeps the link and replaces its target (the
/// compile rename lands on the resolved path), so the prompt names
/// that target too: naming only the link asked the user to confirm
/// replacing `out.exe` while the file actually destroyed was the
/// differently-named target. A DANGLING link prompts for the same
/// reason one step earlier: `exists` follows the link and reads as
/// missing, so it used to compile unprompted — silently creating
/// the target, possibly in another directory, while the user
/// believed the exe was written to the path they named (the UI
/// save confirm prompts for a dangling pick the same way). A
/// symlinked parent directory hides the landing file the same
/// way, so a prompt that runs for another reason also names the
/// resolved landing path when it differs; a fresh output under a
/// symlinked parent still does not prompt, like any fresh output.
fn confirm_overwrite<R: BufRead, W: Write>(
    output: &Path,
    force: bool,
    stdin: &mut R,
    stderr: &mut W,
) -> bool {
    if force {
        return true;
    }
    let target = eng::resolve_symlink_target(output)
        .ok()
        .filter(|target| target != output);
    if !output.exists() && target.is_none() {
        return true;
    }
    let landing_note = match eng::resolved_landing_path(output) {
        Some(landing) => format!(
            " (resolves to {})",
            app::bounded_display_line(&landing.display().to_string())
        ),
        None => String::new(),
    };
    let prompt = match &target {
        Some(target) if !target.exists() => format!(
            "output {} is a symlink to {}{}, which does not exist yet — create it? [y/N] ",
            app::bounded_display_line(&output.display().to_string()),
            app::bounded_display_line(&target.display().to_string()),
            landing_note
        ),
        _ => {
            let target_note = match &target {
                Some(target) => format!(
                    " (symlink to {})",
                    app::bounded_display_line(&target.display().to_string())
                ),
                None => String::new(),
            };
            format!(
                "output {}{}{} already exists — overwrite? [y/N] ",
                app::bounded_display_line(&output.display().to_string()),
                target_note,
                landing_note
            )
        }
    };
    if writeln!(stderr, "{prompt}")
        .and_then(|()| stderr.flush())
        .is_err()
    {
        return false;
    }
    // Bound the answer line: an endless stdin with no newline must
    // decline, not grow the buffer without limit. Any real `y`/`yes`
    // answer fits far inside the bound.
    let mut line = String::new();
    match stdin.by_ref().take(8192).read_line(&mut line) {
        Ok(_) => matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes"),
        Err(_) => false,
    }
}

/// `parse_args_from` outcome: either a `--help` request (print `USAGE`,
/// exit 0) or fully-parsed arguments.
#[derive(Debug)]
enum Parsed {
    Help,
    Version,
    Args(Args),
}

impl Args {
    fn new(settings: eng::CompiledExeSettings) -> Self {
        Args {
            input: PathBuf::new(),
            output: None,
            runner: None,
            settings,
            licensed_override: None,
            force: false,
        }
    }
}

fn parse_args() -> Result<Parsed> {
    // `args_os`, not the lossy variant: a non-UTF-8 input/output
    // path (legal on Unix) used to get U+FFFD baked in, so compile
    // read a different file than named — or wrote the exe to a
    // mangled name while reporting success for it.
    let argv: Vec<OsString> = std::env::args_os().skip(1).collect();
    parse_args_lazy(&argv, || {
        // The specified behaviour embeds the LIVE Settings hotkeys/flags
        // (`MainForm.CompileToEXE` reads `Settings.AbortPlayKey` etc.), so
        // seed from the user's settings.json rather than bare defaults —
        // explicit --* flags still override in `parse_args_from`.
        Args::new(eng::CompiledExeSettings::from(&eng::load_settings()))
    })
}

/// Parse with the seeded [`Args`] produced lazily by `seed`.
///
/// Validation runs FIRST against bare defaults and only a fully
/// valid invocation seeds: seeding reads settings.json via
/// `load_settings`, which is not a pure read (it sweeps stale
/// config-dir orphans and, on Windows first run, imports the
/// registry store and writes settings.json), so `--help`,
/// `--version` and every usage error must answer without those
/// side effects. Argument validation never depends on the seeded
/// values (explicit flags override them), and `parse_args_from` is
/// pure, so the second pass over the same argv is exact.
fn parse_args_lazy(argv: &[OsString], seed: impl FnOnce() -> Args) -> Result<Parsed> {
    match parse_args_from(argv, Args::new(eng::CompiledExeSettings::default()))? {
        Parsed::Args(_) => parse_args_from(argv, seed()),
        other => Ok(other),
    }
}

/// Strip an ASCII prefix (`--output=`) from an OS string, keeping
/// the remainder's bytes verbatim — the value may be a non-UTF-8
/// path that `to_str` would reject whole.
fn strip_ascii_prefix_os(value: &OsStr, prefix: &str) -> Option<OsString> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        value
            .as_bytes()
            .strip_prefix(prefix.as_bytes())
            .map(|rest| OsString::from_vec(rest.to_vec()))
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        let wide: Vec<u16> = value.encode_wide().collect();
        let prefix_wide: Vec<u16> = prefix.encode_utf16().collect();
        wide.strip_prefix(prefix_wide.as_slice())
            .map(OsString::from_wide)
    }
    #[cfg(not(any(unix, windows)))]
    {
        value
            .to_str()
            .and_then(|s| s.strip_prefix(prefix))
            .map(OsString::from)
    }
}

fn parse_args_from(argv: &[OsString], mut args: Args) -> Result<Parsed> {
    let mut positional: Vec<OsString> = Vec::new();
    // A boolean-value token immediately after a BARE
    // `--flag[=true|false]` option almost certainly came from
    // the space form (`--hideplaybox false`), which only the
    // `=false` spelling accepts. Remember it so the error can
    // name that token: with another input present it is the
    // extra argument (not the real input after it), and as the
    // ONLY positional it must not silently become the input —
    // `--hideplaybox false -o out.exe` in a directory holding a
    // file named `false` would compile that file with the flag
    // set, the opposite of what was asked. `--force` takes no
    // value at all, so a separate boolean token after it is the
    // same mistake with worse stakes (`--force false` compiled a
    // same-named file WITH the overwrite prompt skipped). The
    // recognised spellings are the ones a boolean value is
    // commonly typed in — `true`/`false`, `1`/`0` (this app's
    // own settings/trailer spelling, `hideplaybox=1`), `yes`/`no`,
    // `on`/`off`, the single-letter `y`/`n` (`y` is this
    // binary's own overwrite-prompt spelling) and `t`/`f`, and
    // `enabled`/`disabled`/`enable`/`disable` — their space
    // forms must not silently become the input
    // either (`--licensed 0` compiled a same-named file
    // licensed, `--licensed n` and `--licensed disabled`
    // likewise). The detached `=value` tail (`--licensed
    // =false`, a space inside the documented spelling, quoted
    // value included: `--licensed ="false"`) is the same
    // mistake and trips the guard the same way. An input
    // genuinely
    // named e.g. `false`/`0`/`on`/`y` still parses before the
    // flag, after `--`, or after the `=value` spelling. The flag is
    // remembered with the token so the error can give the right
    // spelling for each (`=false` vs no value at all).
    let mut stray_bool_value: Option<(String, &'static str)> = None;
    let mut i = 0;
    // Option values must not swallow a following flag (`-o --runner x`
    // used to treat `--runner` as the output path). `inline_val`
    // carries a `--name=value` tail (split on the FIRST '=' so values
    // containing '=' survive); the `numeric` arm additionally accepts a
    // dash-leading next arg that parses as an integer, so
    // `--abortkey -1` works while `--abortkey --runner` still errors
    // instead of eating the flag. Empty values are rejected for every
    // value-taking option — `--output=`/`-o ""` would otherwise compile
    // to a hidden `.exe` in the cwd. When the next arg is present but
    // dash-leading the error names it and the `--name=value` spelling
    // that accepts it (`-o -x.exe` is not a missing value).
    macro_rules! opt_value {
        ($inline:expr, $flag:expr, numeric) => {{
            let space_form = $inline.is_none();
            let v = match $inline {
                Some(v) => v.to_string(),
                None => {
                    i += 1;
                    match argv.get(i) {
                        None => bail!("{} requires a value\n{USAGE}", $flag),
                        Some(v) => match v.to_str() {
                            Some(v) if !v.starts_with('-') || v.parse::<i32>().is_ok() => {
                                v.to_string()
                            }
                            Some(v) => bail!(
                                "{} requires a value; `{}` looks like an option \
                                 (use {}=<value> for a dash-leading value)\n{USAGE}",
                                $flag,
                                app::bounded_display_line(v),
                                $flag
                            ),
                            None => bail!(
                                "{} requires a value; `{}` is not valid UTF-8\n{USAGE}",
                                $flag,
                                app::bounded_display_line(&v.to_string_lossy())
                            ),
                        },
                    }
                }
            };
            // One surrounding quote pair goes, like the path
            // values: `--abortkey '"81"'` names VK 81 and the
            // quoted-empty spelling is the empty value.
            let v = unquote_value(&v).to_string();
            if v.trim().is_empty() {
                bail!("{} requires a non-empty value\n{USAGE}", $flag);
            }
            // A detached `=value` tail (`--abortkey =81`) is a
            // space inside the `--name=value` spelling, not a key
            // named `=81`: name the spellings that work instead
            // of reporting an unrecognised key/bitmask.
            if space_form {
                if let Some(rest) = detached_equals_rest(&v) {
                    let token = app::bounded_display_line(v.trim());
                    if rest.is_empty() {
                        bail!(
                            "`{0}` value `{token}` looks like a detached \
                             `=value` with nothing after the `=`; use \
                             `{0}=<value>` or `{0} <value>`\n{USAGE}",
                            $flag
                        );
                    }
                    let rest = app::bounded_display_line(&rest);
                    bail!(
                        "`{0}` value `{token}` looks like a detached \
                         `=value` (a space inside the `{0}=...` \
                         spelling); use `{0}={rest}` or `{0} {rest}`\n{USAGE}",
                        $flag
                    );
                }
            }
            v
        }};
    }
    // Path-valued options (`-o`, `--runner`): the next arg is taken
    // as an OS string (non-UTF-8 paths survive), minus one
    // surrounding quote pair — the spelling `--play` and the
    // runner positional accept, so a quoted path copied from a
    // script or task definition names the same file here instead
    // of a file literally named `"out.exe"`; the `--name=value`
    // forms are handled before the UTF-8 match below. `$inline`
    // is the long spelling for the dash-leading hint (`-o` itself
    // has no `=` form).
    macro_rules! opt_path_value {
        ($flag:expr, $inline:expr) => {{
            i += 1;
            let v = match argv.get(i) {
                None => bail!("{} requires a value\n{USAGE}", $flag),
                Some(v) if v.is_empty() => {
                    bail!("{} requires a non-empty value\n{USAGE}", $flag)
                }
                Some(v) if v.as_encoded_bytes().first() == Some(&b'-') => bail!(
                    "{} requires a value; `{}` looks like an option \
                     (use {}={} for a dash-leading path)\n{USAGE}",
                    $flag,
                    app::bounded_display_line(&v.to_string_lossy()),
                    $inline,
                    app::bounded_display_line(&v.to_string_lossy())
                ),
                Some(v) => v.clone(),
            };
            let v = app::cli::strip_surrounding_quote_pair(&v);
            if v.is_empty() {
                // The quoted-empty spelling `""` is the same
                // expanded-away variable as a bare empty value.
                bail!("{} requires a non-empty value\n{USAGE}", $flag);
            }
            // A detached `=value` tail (`--output =out.exe`,
            // `="out.exe"`, `"=out.exe"`) is a space inside the
            // `--name=value` spelling: taken literally it compiled
            // "successfully" to a file named `=out.exe`. Reject it
            // naming the spellings that work; a path genuinely
            // starting with `=` still parses inline
            // (`--output==out.exe`) or with a directory prefix.
            if let Some(rest) = strip_ascii_prefix_os(v, "=") {
                let token = app::bounded_display_line(&v.to_string_lossy());
                let rest_lossy = rest.to_string_lossy();
                let rest = unquote_value(&rest_lossy).trim().to_string();
                if rest.is_empty() {
                    bail!(
                        "`{}` value `{token}` looks like a detached \
                         `=value` with nothing after the `=`; use \
                         `{}=<path>` or `{} <path>`\n{USAGE}",
                        $flag,
                        $inline,
                        $flag
                    );
                }
                let rest = app::bounded_display_line(&rest);
                bail!(
                    "`{}` value `{token}` looks like a detached \
                     `=value` (a space inside the `{}=...` spelling); \
                     use `{}={rest}` or `{} {rest}` — or \
                     `{}={token}` for a path literally named \
                     `{token}`\n{USAGE}",
                    $flag,
                    $inline,
                    $inline,
                    $flag,
                    $inline
                );
            }
            PathBuf::from(v)
        }};
    }
    while i < argv.len() {
        // `--` ends option scanning (dash-leading input paths):
        // everything after the FIRST `--` is positional, including
        // a second `--`. Handled in-loop, not by pre-splitting, so
        // `-o -- -x.exe` reports the dash-leading value problem
        // instead of a plain missing value.
        if argv[i] == "--" {
            positional.extend(
                argv[i + 1..]
                    .iter()
                    .map(|v| app::cli::strip_surrounding_quote_pair(v).to_os_string()),
            );
            break;
        }
        // `--output=<path>` / `--runner=<path>` first, byte-wise, so
        // a non-UTF-8 value is not rejected (or mangled) by `to_str`.
        let mut handled_path_inline = false;
        for (prefix, slot) in [
            ("--output=", &mut args.output),
            ("--runner=", &mut args.runner),
        ] {
            if let Some(v) = strip_ascii_prefix_os(&argv[i], prefix) {
                let v = app::cli::strip_surrounding_quote_pair(&v);
                if v.is_empty() {
                    bail!(
                        "{} requires a non-empty value\n{USAGE}",
                        prefix.trim_end_matches('=')
                    );
                }
                *slot = Some(PathBuf::from(v));
                handled_path_inline = true;
                break;
            }
        }
        if handled_path_inline {
            i += 1;
            continue;
        }
        // A non-UTF-8 arg cannot be a known option. A plain one is
        // a path, but a dash-leading one is an unknown option like
        // its UTF-8 spelling (`-in.mcr` errors above the same way):
        // treating it as the input silently compiled a file named
        // e.g. `--abortkey=<non-utf8>` — or reported a confusing
        // extra/missing-argument error — instead of naming the
        // option problem. `--` still makes it positional.
        let Some(arg) = argv[i].to_str() else {
            if argv[i].as_encoded_bytes().first() == Some(&b'-') {
                let lossy = argv[i].to_string_lossy();
                if lossy.to_ascii_lowercase().ends_with(".mcr") {
                    bail!(
                        "unknown option `{0}` (for a dash-leading input path \
                         use `-- {0}`, with options before the `--`)\n{USAGE}",
                        app::bounded_display_line(&lossy)
                    );
                }
                bail!(
                    "unknown option `{}`\n{USAGE}",
                    app::bounded_display_line(&lossy)
                );
            }
            positional.push(app::cli::strip_surrounding_quote_pair(&argv[i]).to_os_string());
            i += 1;
            continue;
        };
        // `--name=value` — only long options split on '='; `-o=x` is
        // rejected below with the accepted spellings named.
        let (name, inline_val) = match arg.split_once('=') {
            Some((n, v)) if n.starts_with("--") => (n, Some(v)),
            _ => (arg, None),
        };
        if inline_val.is_none() && stray_bool_value.is_none() {
            let stray_flag = match name {
                "--hideplaybox" => Some("--hideplaybox"),
                "--blockinput" => Some("--blockinput"),
                "--licensed" => Some("--licensed"),
                "--force" => Some("--force"),
                _ => None,
            };
            if let Some(flag) = stray_flag {
                if let Some(next) = argv.get(i + 1).and_then(|v| v.to_str()) {
                    // Judge the spelling the positional will carry:
                    // path arguments strip one surrounding quote
                    // pair, so `--hideplaybox "false"` lands as the
                    // positional `false` and must trip this guard
                    // exactly like the unquoted token (only one
                    // pair goes — `""false""` stays a quoted name).
                    let next = app::cli::strip_surrounding_quote_pair(OsStr::new(next.trim()))
                        .to_str()
                        .unwrap_or_default()
                        .trim();
                    // A detached `=value` tail (`--licensed
                    // =false`) judges by the value after the `=`;
                    // the token kept for the error is the whole
                    // positional, as typed. The value there may
                    // itself be quoted (`--licensed ="false"` —
                    // the `=` kept the quote pair from being the
                    // token's surrounding pair above), so strip
                    // one pair from it too; without a detached
                    // `=` the pair already went above and a second
                    // strip would unquote `""false""` twice.
                    let (value, detached) = match next.strip_prefix('=') {
                        Some(detached) => (unquote_value(detached).trim(), true),
                        None => (next, false),
                    };
                    // A detached tail trips whatever follows the
                    // `=` (`=maybe`, `=2`, a bare `=`): the inline
                    // spelling rejects those values, so the space
                    // form must not compile a same-named file with
                    // the flag set instead. The one exception is a
                    // value still carrying its own quote pair after
                    // the one pair above went (`=""false""`) — a
                    // literal name, as before.
                    let detached_tail = detached
                        && !(value.len() >= 2
                            && value.starts_with('"')
                            && value.ends_with('"'));
                    if detached_tail
                        || [
                            "true", "false", "1", "0", "yes", "no", "on", "off", "y", "n", "t",
                            "f", "enabled", "disabled", "enable", "disable",
                        ]
                        .iter()
                        .any(|spelling| value.eq_ignore_ascii_case(spelling))
                    {
                        stray_bool_value = Some((next.to_string(), flag));
                    }
                }
            }
        }
        match name {
            "-o" | "--output" => {
                args.output = Some(opt_path_value!(name, "--output"));
            }
            "--runner" => {
                args.runner = Some(opt_path_value!(name, "--runner"));
            }
            "--abortkey" => {
                args.settings.abort_play_key =
                    parse_key(&opt_value!(inline_val, name, numeric), name)?;
            }
            "--abortkeymod" => {
                args.settings.abort_play_key_mod =
                    eng::HotkeyModifiers(parse_mod(&opt_value!(inline_val, name, numeric), name)?);
            }
            "--pausekey" => {
                args.settings.pause_play_key =
                    parse_key(&opt_value!(inline_val, name, numeric), name)?;
            }
            "--pausekeymod" => {
                args.settings.pause_play_key_mod =
                    eng::HotkeyModifiers(parse_mod(&opt_value!(inline_val, name, numeric), name)?);
            }
            "--hideplaybox" => {
                // Bare flag sets; `=false` unsets a value seeded from
                // settings.json (a bare flag could never unset it).
                args.settings.hide_play_wnd = match inline_val {
                    Some(v) => parse_bool_flag(v, name)?,
                    None => true,
                };
            }
            "--blockinput" => {
                args.settings.block_input_on_playback = match inline_val {
                    Some(v) => parse_bool_flag(v, name)?,
                    None => true,
                };
            }
            "--licensed" => {
                // Bare flag forces licensed; `=false` forces the trial
                // cap even when the store holds a valid licence.
                args.licensed_override = Some(match inline_val {
                    Some(v) => parse_bool_flag(v, name)?,
                    None => true,
                });
            }
            // Known options that take no value: `--force=true`
            // used to be reported as an unknown option, sending
            // the user hunting for a spelling mistake that is not
            // there.
            "--force" | "-h" | "--help" | "-V" | "--version" if inline_val.is_some() => {
                bail!("`{name}` does not take a value\n{USAGE}");
            }
            "--force" => args.force = true,
            // Short spellings of the no-value flags with an `=value`
            // tail (`-h=x`): only long options split on `=` above,
            // so these reached the unknown-option arm — say they
            // take no value, like `--help=x` does.
            _ if matches!(arg.split_once('='), Some(("-h" | "-V", _))) => {
                let name = arg.split('=').next().unwrap_or(arg);
                bail!("`{name}` does not take a value\n{USAGE}");
            }
            // `-o` does take a value, just not in the `=value`
            // spelling: say so and name the accepted forms instead
            // of the unknown-option arm, whose suggestion scan
            // strips the tail and "suggests" `-o` back at the user.
            _ if matches!(arg.split_once('='), Some(("-o", _))) => {
                bail!(
                    "`-o` does not take an `=value`; use `-o <path>` \
                     or `--output=<path>`\n{USAGE}"
                );
            }
            "-h" | "--help" => return Ok(Parsed::Help),
            "-V" | "--version" => return Ok(Parsed::Version),
            _ if name.starts_with('-') => {
                // A dash-leading `.mcr` name (or a bare `-`) is a
                // path the user forgot to separate, not a typo'd
                // flag: point at the `--` spelling (options first).
                if arg == "-" || arg.to_ascii_lowercase().ends_with(".mcr") {
                    bail!(
                        "unknown option `{0}` (for a dash-leading input path \
                         use `-- {0}`, with options before the `--`)\n{USAGE}",
                        app::bounded_display_line(arg)
                    );
                }
                // Near-miss typo/abbreviation (`--outpu`, `-output`):
                // name the likely option instead of only dumping
                // the full usage at the user.
                let suggestion = app::cli::option_suggestion(
                    arg,
                    &[
                        "-o",
                        "--output",
                        "--runner",
                        "--abortkey",
                        "--abortkeymod",
                        "--pausekey",
                        "--pausekeymod",
                        "--hideplaybox",
                        "--blockinput",
                        "--licensed",
                        "--force",
                        "-h",
                        "--help",
                        "-V",
                        "--version",
                    ],
                )
                .map(|s| format!(" (did you mean `{s}`?)"))
                .unwrap_or_default();
                bail!(
                    "unknown option `{}`{suggestion}\n{USAGE}",
                    app::bounded_display_line(arg)
                )
            }
            _ => positional
                .push(app::cli::strip_surrounding_quote_pair(OsStr::new(arg)).to_os_string()),
        }
        i += 1;
    }
    if positional.iter().any(|p| p.is_empty()) {
        // An empty input (a shell variable that expanded away)
        // otherwise fails later as `cannot read : ...`.
        bail!("input path must not be empty\n{USAGE}");
    }
    match positional.len() {
        0 => bail!("missing <input.mcr>\n{USAGE}"),
        1 => {
            // The sole positional is the stray space-form value:
            // the user named no input, so say that instead of
            // compiling a same-named file (see `stray_bool_value`).
            if let Some((stray, flag)) = &stray_bool_value {
                if *flag == "--force" {
                    bail!(
                        "unexpected argument `{0}` after `--force` \
                         (`--force` does not take a value); missing \
                         <input.mcr> (use `-- {0}` for an input file \
                         named `{0}`)\n{USAGE}",
                        app::bounded_display_line(stray)
                    );
                }
                bail!(
                    "unexpected argument `{0}` after a boolean option \
                     (boolean options take =true/=false, not a separate \
                     value); missing <input.mcr> (use `-- {0}` for an \
                     input file named `{0}`)\n{USAGE}",
                    app::bounded_display_line(stray)
                );
            }
        }
        _ => {
            // `--hideplaybox false in.mcr` leaves `false`
            // positional BEFORE the real input: name `false` as
            // the extra argument, not `in.mcr`.
            if let Some((stray, flag)) = &stray_bool_value {
                if *flag == "--force" {
                    bail!(
                        "unexpected extra argument `{}` (`--force` \
                         does not take a value)\n{USAGE}",
                        app::bounded_display_line(stray)
                    );
                }
                bail!(
                    "unexpected extra argument `{}` (boolean options \
                     take =true/=false, not a separate value)\n{USAGE}",
                    app::bounded_display_line(stray)
                );
            }
            let extra = positional[1].to_string_lossy();
            bail!(
                "unexpected extra argument `{}`\n{USAGE}",
                app::bounded_display_line(&extra)
            );
        }
    }
    args.input = PathBuf::from(positional[0].clone());
    let output = args
        .output
        .clone()
        .context(format!("missing -o <output.exe>\n{USAGE}"))?;
    args.output = Some(output);
    Ok(Parsed::Args(args))
}

/// Resolve the `-o` value to the actual output path.
///
/// `saveFileDialog1.DefaultExt = "exe"` — the UI path appends `.exe`
/// to an extension-less name; the CLI matches it. `Path.HasExtension`
/// compatibility: a leading-dot name like `.exe` HAS an extension (no
/// append -> `.exe.exe` would diverge), while a trailing-dot `foo.`
/// gets `.exe` appended (`foo..exe`, the the desktop UI quirk).
///
/// A value with NO file name (`-o ..`, `-o .`, `-o /`, `-o foo/..`)
/// is rejected: the old code fell back to an empty name and
/// `with_file_name(".exe")` silently wrote a hidden `.exe` into the
/// parent/root directory, reporting "Build successful" for a path
/// the user never named.
fn resolve_output_path(requested: &Path) -> Result<PathBuf> {
    // A trailing separator / `.` component names a DIRECTORY, but
    // `Path::file_name` normalizes it away (`foo/.` -> `foo`), so the
    // append below would silently write the sibling `foo.exe`.
    let raw = requested.as_os_str().as_encoded_bytes();
    let dir_like = raw.ends_with(b"/")
        || raw.ends_with(b"/.")
        || raw.ends_with(b"/..")
        || (cfg!(windows)
            && (raw.ends_with(b"\\") || raw.ends_with(b"\\.") || raw.ends_with(b"\\..")));
    let Some(file_name) = requested.file_name().filter(|_| !dir_like) else {
        bail!(
            "output path has no file name: {}",
            app::bounded_display_line(&requested.display().to_string())
        );
    };
    let bytes = file_name.as_encoded_bytes();
    let has_extension = bytes
        .iter()
        .rposition(|&b| b == b'.')
        .map_or(false, |i| i + 1 < bytes.len());
    if has_extension {
        Ok(requested.to_path_buf())
    } else {
        let mut name = file_name.to_os_string();
        name.push(".exe");
        Ok(requested.with_file_name(name))
    }
}

/// Resolve the trial-cap licence gate: an explicit
/// `--licensed[=true|false]` override wins WITHOUT consulting the
/// persisted store (`load_persisted` is not called — loading it
/// sweeps config-dir orphans and, on Windows, can import the
/// registry licence and write `license.json`, which an override
/// invocation must not do); without an override the persisted
/// licence decides.
fn resolve_licensed(
    licensed_override: Option<bool>,
    load_persisted: impl FnOnce() -> bool,
) -> bool {
    match licensed_override {
        Some(v) => v,
        None => load_persisted(),
    }
}

fn run() -> Result<()> {
    let args = match parse_args()? {
        Parsed::Help => {
            openrecorder_engine::out_line!("{USAGE}");
            return Ok(());
        }
        Parsed::Version => {
            openrecorder_engine::out_line!(
                "{}",
                openrecorder_app::cli::version_line("openrecorder-compile")
            );
            return Ok(());
        }
        Parsed::Args(a) => a,
    };
    run_args(args, &mut io::stdin().lock(), &mut io::stderr())
}

/// Compile with fully-parsed `args`; `stdin`/`stderr` carry the
/// overwrite prompt (injected so tests can drive it without a
/// terminal, like `confirm_overwrite`).
fn run_args<R: BufRead, W: Write>(args: Args, stdin: &mut R, stderr: &mut W) -> Result<()> {
    run_args_with_reader_cap(args, stdin, stderr, app::MAX_COMPILED_EXE_BYTES)
}

/// [`run_args`] with an explicit compiled-exe reader cap (the seam
/// its tests use, so an oversize compile needs no hundreds of
/// megabytes of template + payload).
fn run_args_with_reader_cap<R: BufRead, W: Write>(
    args: Args,
    stdin: &mut R,
    stderr: &mut W,
    reader_cap: u64,
) -> Result<()> {
    let input = args.input;
    let requested = args.output.clone().expect("checked in parse_args");
    let output = resolve_output_path(&requested)?;
    // A name Windows would mangle (`-o out.exe:hidden` is an
    // alternate data stream, `-o "out.exe "` loses its trailing
    // space) or that names a reserved device (`-o nul.exe`) is
    // refused before the overwrite prompt below can ask about —
    // or skip — a file that is not the one named
    // (`compile_commands` guards this too for API/UI callers).
    app::ensure_compile_output_name_not_mangled(&output)?;
    app::ensure_output_differs(&input, &output)?;
    // `-o` naming an existing directory: fail before the overwrite
    // prompt below asks to "overwrite" a directory it can never
    // replace (`compile_commands` guards this too for API callers).
    if output.is_dir() {
        bail!(
            "output path is a directory: {}",
            app::bounded_display_line(&output.display().to_string())
        );
    }
    // `-o` naming this compiler binary (or a shipped sibling: GUI,
    // launcher, runner) must never be rename-replaced by the
    // compiled macro — reject before the overwrite prompt below
    // asks to confirm it, and `--force` does not override it
    // (`compile_commands` guards this too for API/UI callers).
    app::ensure_compile_output_not_app_binary(&output)?;
    // A FIFO / hard-linked `-o` can never be rename-replaced —
    // refuse it before the overwrite prompt below asks the user
    // to confirm replacing it (`compile_commands` re-checks the
    // resolved target before writing and before the rename).
    app::ensure_compile_output_replaceable_path(&output)?;
    // `-o` under a nonexistent directory: name it now, before the
    // input read, the runner-template lookup (whose "cannot find
    // openrecorder-run" otherwise masks the typo'd output path)
    // and the overwrite prompt; the chain is never created.
    app::ensure_compile_output_parent_exists(&output)?;

    // `MainForm.CompileToEXE` shows the trial reminder BEFORE touching
    // the runner template (the specification precedes
    // `AssemblyDefinition.ReadAssembly` at :1164), so it appears even
    // when the template is missing. `compile_macro` is
    // read+parse+`compile_commands` — do the read/parse here so the
    // command count (and the reminder) are known up front.
    // Bytes + `decode_csharp_bytes` (same StreamReader decode
    // `read_text_csharp` performs) — avoids `to_string_lossy` baking
    // U+FFFD into a non-UTF-8 input path before the open (zmp).
    // An executable image is not a `.mcr` document: reject it
    // instead of lossy-decoding the image and reporting success
    // for whatever command-looking strings are inside it.
    let bytes = app::read_macro_file_bytes(&input).with_context(|| {
        format!(
            "cannot read {}",
            app::bounded_display_line(&input.display().to_string())
        )
    })?;
    app::ensure_compile_input_not_executable(&bytes, &input)?;
    let text = eng::mcr::decode_csharp_bytes(&bytes);
    let commands = eng::mcr::parse_commands(&text).map_err(|e| {
        anyhow::anyhow!(
            "cannot parse {}: {}",
            app::bounded_display_line(&input.display().to_string()),
            app::bounded_display_line(&e.to_string())
        )
    })?;
    // `verifyResult != VerifyResult.OK` gates the 30-command cap — the
    // CLI reads the same persisted licence (`license.json` / HKCU
    // import) the UI uses, unless `--licensed[=true|false]` overrides
    // it (scripted/CI builds where the store isn't the licence to
    // consult — e.g. `--licensed` on a licensed build machine whose
    // licence lives outside this VM's store). The store is loaded
    // only when no override was given, and only after the input
    // parsed: `load_license` is not a pure read (orphan sweep, and
    // on Windows a registry import that writes `license.json`), so
    // an override — or a missing/corrupt input — must not touch it.
    let licensed = resolve_licensed(args.licensed_override, || {
        let record = eng::load_license();
        eng::verify_credentials(&record.email, &record.code) == eng::VerifyResult::Ok
    });
    if !licensed && commands.len() > app::TRIAL_COMMAND_LIMIT {
        openrecorder_engine::err_line!("{}", app::TRIAL_LIMIT_MESSAGE);
    }

    let runner = match &args.runner {
        Some(p) => {
            // Any executable-magic file passes `compile_commands`'s
            // runner check (compatibility: the specified
            // `AssemblyDefinition.ReadAssembly` accepts any .NET
            // assembly the same way), but only the `openrecorder-run`
            // binary knows how to play the appended payload — warn on
            // explicit overrides that aren't the resolved default.
            let is_default = app::default_runner_template().is_some_and(|d| app::paths_same(p, &d));
            if !is_default {
                openrecorder_engine::err_line!(
                    "warning: --runner {} — the template must be the `openrecorder-run` binary",
                    app::bounded_display_line(&p.display().to_string())
                );
            }
            p.clone()
        }
        None => app::default_runner_template().context(
            "cannot find `openrecorder-run` next to this executable — \
             pass --runner <path> or build the workspace",
        )?,
    };
    // `-o` naming the runner template would overwrite it with
    // template+payload, corrupting every future compile (and making a
    // bare `openrecorder-run` self-play that macro). `paths_same`
    // normalizes `.`/`..` spellings so `subdir/../openrecorder-run`
    // can't bypass the check for a not-yet-existing output.
    if app::paths_same(&output, &runner) {
        bail!(
            "output path is the runner template: {}",
            app::bounded_display_line(&output.display().to_string())
        );
    }
    // Abort == pause chord can never compile (`compile_commands`
    // guards this too for API callers) — reject before the
    // overwrite prompt asks the user to confirm a doomed compile.
    app::ensure_compile_hotkeys_distinct(&args.settings)?;
    // Read and validate the runner template BEFORE the overwrite
    // prompt, like every other doomed-compile check above: the
    // template used to be read inside `compile_commands`, after
    // the prompt, so a typo'd `--runner` (missing, foreign, or
    // already-compiled template) asked the user to confirm
    // overwriting the existing output and only then failed.
    // The validated bytes are handed to the compile below, so
    // the template is not read twice and a swap while the user
    // reads the prompt cannot change what gets compiled.
    let template = app::read_runner_template(&runner)?;
    // Size-check the framed exe BEFORE the overwrite prompt too:
    // the guard inside `compile_commands` runs before anything is
    // written (an oversize compile never clobbered the existing
    // output), but after the prompt, so the user confirmed
    // replacing the output and only then learned the compile was
    // doomed. The exact template bytes validated above are sized,
    // with the payload serialized exactly as the compile embeds
    // it (trial truncation included); the compile re-checks
    // before writing regardless.
    app::ensure_compile_within_reader_cap(
        &commands,
        &output,
        template.len(),
        &args.settings,
        licensed,
        reader_cap,
    )?;
    // Snapshot the output BEFORE the overwrite prompt: the
    // compile re-verifies it before the final rename, so a file
    // created after a "no existing output" check — or swapped
    // in while the user reads the prompt — fails the compile
    // instead of being clobbered unasked. `--force`
    // pre-authorizes replacing whatever file is there, but
    // still pins the symlink-resolved target so a retargeted
    // link cannot land the exe on the old target under a
    // success message for the link path.
    let expectation = if args.force {
        app::CompileOutputExpectation::any_for(&output)
    } else {
        app::CompileOutputExpectation::capture(&output)
    };
    // Overwrite confirmation (UI compatibility: `confirm_save_overwrite`) —
    // after every validation error above (template and size
    // included), so the user is only asked about a compile that
    // can proceed.
    // A non-interactive stdin (EOF) declines rather than hanging.
    if !confirm_overwrite(&output, args.force, stdin, stderr) {
        bail!(
            "aborted: not writing to {} (pass --force to skip the prompt)",
            app::bounded_display_line(&output.display().to_string())
        );
    }

    let report = app::compile_commands_with_expectation_and_template(
        &commands,
        &output,
        &runner,
        &args.settings,
        licensed,
        &expectation,
        &template,
    )?;
    openrecorder_engine::out_line!(
        "Build successful: {} command(s) compiled to {}",
        report.compiled_commands,
        app::bounded_display_line(&output.display().to_string())
    );
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            // Printed verbatim: every untrusted splice in the
            // chain (argv values, paths, the parser's raw line)
            // is bounded where it is spliced in, and the usage
            // text in parse errors is deliberately multi-line.
            openrecorder_engine::err_line!("openrecorder-compile: {e:#}");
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

    fn fresh_args() -> Args {
        Args {
            input: PathBuf::new(),
            output: None,
            runner: None,
            settings: eng::CompiledExeSettings::default(),
            licensed_override: None,
            force: false,
        }
    }

    fn parse(parts: &[&str]) -> Result<Parsed> {
        parse_args_from(&argv(parts), fresh_args())
    }

    /// Parse with `hideplaybox`/`blockinput` SEEDED on, as
    /// `parse_args` does from a `settings.json` with both set — the
    /// case a bare flag could never unset before `=false` existed.
    fn parse_seeded(parts: &[&str]) -> Result<Parsed> {
        let mut args = fresh_args();
        args.settings.hide_play_wnd = true;
        args.settings.block_input_on_playback = true;
        parse_args_from(&argv(parts), args)
    }

    fn args_of(parsed: Parsed) -> Args {
        match parsed {
            Parsed::Args(a) => a,
            Parsed::Help => panic!("expected Args, got Help"),
            Parsed::Version => panic!("expected Args, got Version"),
        }
    }

    #[test]
    fn long_option_inline_value() {
        let a = args_of(parse(&["in.mcr", "--output=out.exe", "--abortkey=-1"]).unwrap());
        assert_eq!(a.input, PathBuf::from("in.mcr"));
        assert_eq!(a.output, Some(PathBuf::from("out.exe")));
        assert_eq!(a.settings.abort_play_key, -1);
    }

    #[test]
    fn quoted_path_arguments_strip_one_quote_pair_like_play_and_runner() {
        // `--play '"x.mcr"'` and the runner positional strip one
        // surrounding quote pair (a quoted spelling copied from a
        // script or task definition), but compile took every path
        // verbatim: a quoted input failed to read a file literally
        // named `"in.mcr"`, and a quoted `-o` silently wrote the
        // exe to a file literally named `"out.exe"` while
        // reporting success for it. Every path argument (input,
        // `-o`/`--output`, `--runner`, space and `=value` forms)
        // must agree.
        let a = args_of(
            parse(&[
                "\"my macro.mcr\"",
                "-o",
                "\"my macro.exe\"",
                "--runner",
                "\"runner bin\"",
            ])
            .unwrap(),
        );
        assert_eq!(a.input, PathBuf::from("my macro.mcr"));
        assert_eq!(a.output, Some(PathBuf::from("my macro.exe")));
        assert_eq!(a.runner, Some(PathBuf::from("runner bin")));
        let a = args_of(parse(&["in.mcr", "--output=\"out.exe\"", "--runner=\"runner\""]).unwrap());
        assert_eq!(a.output, Some(PathBuf::from("out.exe")));
        assert_eq!(a.runner, Some(PathBuf::from("runner")));
        // After `--` too, and only ONE pair goes (a file really
        // named `"in.mcr"` stays reachable double-quoted).
        let a = args_of(parse(&["-o", "out.exe", "--", "\"\"in.mcr\"\""]).unwrap());
        assert_eq!(a.input, PathBuf::from("\"in.mcr\""));
        // A quoted-empty spelling is the empty-argument error in
        // every position, not a path named `""`.
        for parts in [
            vec!["\"\"", "-o", "out.exe"],
            vec!["in.mcr", "-o", "\"\""],
            vec!["in.mcr", "--output=\"\""],
            vec!["in.mcr", "-o", "out.exe", "--runner", "\"\""],
        ] {
            assert!(parse(&parts).is_err(), "{parts:?} must be rejected");
        }
    }

    #[test]
    fn quoted_non_path_option_values_strip_one_quote_pair() {
        // Path arguments strip one surrounding quote pair (a
        // quoted spelling copied from a script or task
        // definition), but the key/modifier/bool values took
        // theirs verbatim: `--abortkey '"81"'` failed as an
        // unrecognised key name and `--hideplaybox='"true"'`
        // as neither true nor false, while the quoted-empty
        // spelling got those same misleading errors instead
        // of the non-empty-value error a bare empty value
        // gets. Every value-taking option must agree.
        let a = args_of(
            parse(&[
                "in.mcr",
                "-o",
                "out.exe",
                "--abortkey",
                "\"81\"",
                "--abortkeymod=\"2\"",
                "--pausekey",
                "\"F9\"",
                "--pausekeymod",
                "\"0\"",
                "--hideplaybox=\"true\"",
                "--blockinput=\"false\"",
            ])
            .unwrap(),
        );
        assert_eq!(a.settings.abort_play_key, 81);
        assert_eq!(a.settings.abort_play_key_mod.0, 2);
        assert_eq!(a.settings.pause_play_key, eng::vk_by_key_name("F9"));
        assert_eq!(a.settings.pause_play_key_mod.0, 0);
        assert!(a.settings.hide_play_wnd);
        assert!(!a.settings.block_input_on_playback);
        // Quoted-empty is the non-empty-value error, in both
        // the space and `=value` spellings.
        for parts in [
            vec!["in.mcr", "-o", "out.exe", "--abortkey", "\"\""],
            vec!["in.mcr", "-o", "out.exe", "--abortkeymod=\"\""],
            vec!["in.mcr", "-o", "out.exe", "--hideplaybox=\"\""],
        ] {
            let err = parse(&parts).unwrap_err();
            assert!(
                format!("{err:#}").contains("requires a non-empty value"),
                "{parts:?}: {err:#}"
            );
        }
        // Only ONE pair goes: a double-quoted value stays an
        // unrecognised spelling, not silently unquoted twice.
        assert!(parse(&["in.mcr", "-o", "out.exe", "--abortkey", "\"\"81\"\""]).is_err());
        assert!(parse(&["in.mcr", "-o", "out.exe", "--hideplaybox=\"\"true\"\""]).is_err());
    }

    #[test]
    fn short_output_rejects_inline_value() {
        // Neither `-o=x` nor the attached `-ox` form is accepted;
        // both are loud errors, never a silent output. The `=`
        // form must say so and name the accepted spellings: it
        // used to fall into the unknown-option arm, whose
        // suggestion scan strips the `=value` tail and reported
        // "unknown option `-o=x` (did you mean `-o`?)" — suggesting
        // the very flag the user typed, without saying the `=`
        // spelling is the problem (every other `=value` misuse,
        // `--force=true` / `-h=x`, is reported that way). The
        // usage line must likewise name `--output`, the long
        // spelling the error points at.
        assert!(parse(&["in.mcr", "-oout.exe"]).is_err());
        for flag in ["-o=out.exe", "-o="] {
            let err = parse(&["in.mcr", flag]).unwrap_err();
            let msg = format!("{err:#}");
            assert!(
                msg.contains("`-o` does not take an `=value`"),
                "{flag}: {msg}"
            );
            assert!(msg.contains("-o <path>"), "{flag}: {msg}");
            assert!(msg.contains("--output=<path>"), "{flag}: {msg}");
            assert!(!msg.contains("did you mean"), "{flag}: {msg}");
            assert!(!msg.contains("unknown option"), "{flag}: {msg}");
        }
        assert!(USAGE.contains("-o|--output <output.exe>"), "{USAGE}");
        // The accepted spellings still parse.
        for parts in [
            vec!["in.mcr", "-o", "out.exe"],
            vec!["in.mcr", "--output", "out.exe"],
            vec!["in.mcr", "--output=out.exe"],
        ] {
            let a = args_of(parse(&parts).unwrap());
            assert_eq!(a.output, Some(PathBuf::from("out.exe")), "{parts:?}");
        }
    }

    #[test]
    fn empty_inline_output_rejected() {
        let err = parse(&["in.mcr", "--output="]).unwrap_err();
        assert!(
            format!("{err:#}").contains("--output requires a non-empty value"),
            "{err:#}"
        );
        // `-o ""` via the next-arg path is rejected too.
        let err = parse(&["in.mcr", "-o", ""]).unwrap_err();
        assert!(
            format!("{err:#}").contains("-o requires a non-empty value"),
            "{err:#}"
        );
    }

    #[test]
    fn bool_flag_value_spellings_load_as_denoted() {
        // The unambiguous boolean spellings the persisted
        // stores load (`1`/`0` — this app's own settings and
        // trailer spelling, `hideplaybox=1` — and the word
        // forms `yes`/`no`, `on`/`off`, `enabled`/`disabled`)
        // name the same value here instead of failing the
        // compile. Garbage and the ambiguous single letters
        // still error, naming the expected spellings.
        for (spelling, want) in [
            ("1", true),
            ("yes", true),
            ("on", true),
            ("enabled", true),
            ("0", false),
            ("no", false),
            ("off", false),
            ("disabled", false),
        ] {
            let a = args_of(
                parse(&[
                    "in.mcr",
                    "-o",
                    "out.exe",
                    &format!("--hideplaybox={spelling}"),
                    &format!("--licensed={spelling}"),
                ])
                .unwrap(),
            );
            assert_eq!(a.settings.hide_play_wnd, want, "{spelling}");
            assert_eq!(a.licensed_override, Some(want), "{spelling}");
        }
        for spelling in ["2", "y", "n", "enable", "maybe"] {
            let err = parse(&[
                "in.mcr",
                "-o",
                "out.exe",
                &format!("--hideplaybox={spelling}"),
            ])
            .unwrap_err();
            assert!(
                format!("{err:#}").contains("--hideplaybox expects true or false"),
                "{spelling}: {err:#}"
            );
        }
        // `--force=...` is a known option that takes no value.
        let err = parse(&["in.mcr", "-o", "out.exe", "--force=true"]).unwrap_err();
        assert!(
            format!("{err:#}").contains("`--force` does not take a value"),
            "{err:#}"
        );
    }

    #[test]
    fn bool_flag_false_unsets_seeded_flag() {
        // Seeded on (settings.json) + `=false` -> off: the APP-7 gap
        // (a bare flag could only ever set).
        let a = args_of(
            parse_seeded(&[
                "in.mcr",
                "-o",
                "out.exe",
                "--hideplaybox=false",
                "--blockinput=false",
            ])
            .unwrap(),
        );
        assert!(!a.settings.hide_play_wnd);
        assert!(!a.settings.block_input_on_playback);
        // Bare flag still sets, and `=true` is accepted (any case).
        let a = args_of(parse(&["in.mcr", "-o", "out.exe", "--hideplaybox"]).unwrap());
        assert!(a.settings.hide_play_wnd);
        let a = args_of(
            parse_seeded(&["in.mcr", "-o", "out.exe", "--hideplaybox=TRUE"]).unwrap(),
        );
        assert!(a.settings.hide_play_wnd);
        // Without the flag the seeded value survives untouched.
        let a = args_of(parse_seeded(&["in.mcr", "-o", "out.exe"]).unwrap());
        assert!(a.settings.hide_play_wnd);
        assert!(a.settings.block_input_on_playback);
    }

    #[test]
    fn licensed_and_force_flags_parse() {
        let a = args_of(parse(&["in.mcr", "-o", "out.exe", "--licensed"]).unwrap());
        assert_eq!(a.licensed_override, Some(true));
        assert!(!a.force);
        let a = args_of(
            parse(&["in.mcr", "-o", "out.exe", "--licensed=false", "--force"]).unwrap(),
        );
        assert_eq!(a.licensed_override, Some(false));
        assert!(a.force);
        // No flag -> no override (persisted licence decides).
        let a = args_of(parse(&["in.mcr", "-o", "out.exe"]).unwrap());
        assert_eq!(a.licensed_override, None);
    }

    #[test]
    fn licensed_override_does_not_load_persisted_store() {
        // `--licensed[=true|false]` means "the store isn't the
        // licence to consult": resolving it must not load the
        // persisted licence at all (that load sweeps orphans and,
        // on Windows, can import + write `license.json`).
        use std::cell::Cell;
        for (override_value, want) in [(Some(true), true), (Some(false), false)] {
            let loaded = Cell::new(false);
            let got = resolve_licensed(override_value, || {
                loaded.set(true);
                !want
            });
            assert_eq!(got, want);
            assert!(
                !loaded.get(),
                "override {override_value:?} loaded the store"
            );
        }
        // No override: the persisted licence decides, loaded once.
        let loaded = Cell::new(0);
        let got = resolve_licensed(None, || {
            loaded.set(loaded.get() + 1);
            true
        });
        assert!(got);
        assert_eq!(loaded.get(), 1);
    }

    #[test]
    fn confirm_overwrite_prompts_only_for_existing_output() {
        use std::io::Cursor;
        let dir = std::env::temp_dir()
            .join(format!("or_compile_confirm_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let existing = dir.join("out.exe");
        std::fs::write(&existing, b"x").unwrap();
        let fresh = dir.join("new.exe");

        // Fresh output: no prompt, proceeds.
        let mut err = Vec::new();
        assert!(confirm_overwrite(&fresh, false, &mut Cursor::new(b""), &mut err));
        assert!(err.is_empty());

        // Existing + "y" -> proceeds; prompt went to stderr.
        let mut err = Vec::new();
        assert!(
            confirm_overwrite(&existing, false, &mut Cursor::new(b"y\n"), &mut err)
        );
        assert!(String::from_utf8_lossy(&err).contains("already exists"));

        // Existing + "yes" (any case) -> proceeds; "n" / EOF decline.
        assert!(confirm_overwrite(
            &existing,
            false,
            &mut Cursor::new(b"YES\n"),
            &mut Vec::new()
        ));
        assert!(!confirm_overwrite(
            &existing,
            false,
            &mut Cursor::new(b"n\n"),
            &mut Vec::new()
        ));
        assert!(!confirm_overwrite(
            &existing,
            false,
            &mut Cursor::new(b""),
            &mut Vec::new()
        ));
        // `--force` skips the prompt entirely, even for existing output.
        let mut err = Vec::new();
        assert!(confirm_overwrite(&existing, true, &mut Cursor::new(b""), &mut err));
        assert!(err.is_empty());

        // Undeliverable prompt (broken/full stderr): decline rather
        // than error or block waiting for an unseen answer — even
        // though stdin would have said yes.
        struct FailingWriter;
        impl Write for FailingWriter {
            fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed"))
            }
            fn flush(&mut self) -> io::Result<()> {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed"))
            }
        }
        assert!(!confirm_overwrite(
            &existing,
            false,
            &mut Cursor::new(b"y\n"),
            &mut FailingWriter
        ));

        // Stdin read error declines like EOF, not a raw I/O error.
        struct FailingReader;
        impl io::Read for FailingReader {
            fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::new(io::ErrorKind::Other, "unreadable"))
            }
        }
        impl BufRead for FailingReader {
            fn fill_buf(&mut self) -> io::Result<&[u8]> {
                Err(io::Error::new(io::ErrorKind::Other, "unreadable"))
            }
            fn consume(&mut self, _amt: usize) {}
        }
        assert!(!confirm_overwrite(
            &existing,
            false,
            &mut FailingReader,
            &mut Vec::new()
        ));

        // Endless stdin with no newline declines instead of growing
        // the answer buffer without limit.
        struct EndlessReader;
        impl io::Read for EndlessReader {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                buf.fill(b'x');
                Ok(buf.len())
            }
        }
        impl BufRead for EndlessReader {
            fn fill_buf(&mut self) -> io::Result<&[u8]> {
                Ok(b"x")
            }
            fn consume(&mut self, _amt: usize) {}
        }
        assert!(!confirm_overwrite(
            &existing,
            false,
            &mut EndlessReader,
            &mut Vec::new()
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A symlinked `-o` keeps the link and replaces its TARGET
    /// (the compile rename lands on the resolved path), so the
    /// overwrite prompt must name that target: naming only the
    /// link asked the user to confirm replacing `out.exe` while
    /// the file actually destroyed was the differently-named
    /// target. A plain existing output keeps the plain prompt.
    #[cfg(unix)]
    #[test]
    fn confirm_overwrite_names_symlink_target() {
        use std::io::Cursor;
        let dir =
            std::env::temp_dir().join(format!("or_compile_confirm_link_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("important.txt");
        std::fs::write(&target, b"IMPORTANT").unwrap();
        let link = dir.join("out.exe");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let mut err = Vec::new();
        assert!(!confirm_overwrite(
            &link,
            false,
            &mut Cursor::new(b"n\n"),
            &mut err
        ));
        let prompt = String::from_utf8_lossy(&err).into_owned();
        assert!(
            prompt.contains(&target.display().to_string()),
            "prompt must name the symlink target {target:?}: {prompt}"
        );
        assert_eq!(std::fs::read(&target).unwrap(), b"IMPORTANT");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A dangling symlinked `-o` reads as missing (`exists`
    /// follows the link), so it used to compile unprompted —
    /// silently creating the link's target, possibly in another
    /// directory, while the user believed the exe was written
    /// to the path they named. The prompt must name the target
    /// it will create, without claiming an overwrite, and a
    /// decline (or EOF) must stop the compile. `--force` still
    /// skips the prompt, as it does for an existing target.
    #[cfg(unix)]
    #[test]
    fn confirm_overwrite_prompts_for_dangling_symlink() {
        use std::io::Cursor;
        let dir = std::env::temp_dir()
            .join(format!("or_compile_confirm_dangle_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("elsewhere")).unwrap();
        let target = dir.join("elsewhere").join("created.exe");
        let link = dir.join("out.exe");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(!link.exists(), "dangling link reads as missing");

        // Decline: prompt names the target to be created.
        let mut err = Vec::new();
        assert!(!confirm_overwrite(
            &link,
            false,
            &mut Cursor::new(b"n\n"),
            &mut err
        ));
        let prompt = String::from_utf8_lossy(&err).into_owned();
        assert!(
            prompt.contains(&target.display().to_string()),
            "prompt must name the dangling target {target:?}: {prompt}"
        );
        assert!(prompt.contains("does not exist yet"), "{prompt}");
        assert!(!prompt.contains("already exists"), "{prompt}");
        assert!(!target.exists());

        // EOF declines too; "y" proceeds; `--force` never asks.
        assert!(!confirm_overwrite(
            &link,
            false,
            &mut Cursor::new(b""),
            &mut Vec::new()
        ));
        assert!(confirm_overwrite(
            &link,
            false,
            &mut Cursor::new(b"y\n"),
            &mut Vec::new()
        ));
        let mut err = Vec::new();
        assert!(confirm_overwrite(&link, true, &mut Cursor::new(b""), &mut err));
        assert!(err.is_empty(), "--force must not prompt");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A symlinked parent directory hides the file an existing
    /// `-o` actually replaces: `linkdir/out.exe` destroys
    /// `realdir/out.exe`, which a prompt naming only the typed
    /// path never named. The prompt names the resolved landing
    /// path too. A fresh output under the same parent still
    /// does not prompt, like any fresh output.
    #[cfg(unix)]
    #[test]
    fn confirm_overwrite_names_symlinked_parent_landing() {
        use std::io::Cursor;
        let dir = std::env::temp_dir()
            .join(format!("or_compile_confirm_parent_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let realdir = dir.join("realdir");
        std::fs::create_dir_all(&realdir).unwrap();
        let realdir = realdir.canonicalize().unwrap();
        let linkdir = dir.join("linkdir");
        std::os::unix::fs::symlink(&realdir, &linkdir).unwrap();
        std::fs::write(realdir.join("out.exe"), b"IMPORTANT").unwrap();

        let mut err = Vec::new();
        assert!(!confirm_overwrite(
            &linkdir.join("out.exe"),
            false,
            &mut Cursor::new(b"n\n"),
            &mut err
        ));
        let prompt = String::from_utf8_lossy(&err).into_owned();
        assert!(
            prompt.contains(&realdir.join("out.exe").display().to_string()),
            "prompt must name the landing file: {prompt}"
        );
        assert_eq!(std::fs::read(realdir.join("out.exe")).unwrap(), b"IMPORTANT");

        // Fresh output under the symlinked parent: no prompt.
        let mut err = Vec::new();
        assert!(confirm_overwrite(
            &linkdir.join("new.exe"),
            false,
            &mut Cursor::new(b""),
            &mut err
        ));
        assert!(err.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn numeric_opt_does_not_swallow_next_flag() {
        let err = parse(&["in.mcr", "-o", "out.exe", "--abortkey", "--runner", "r"]).unwrap_err();
        assert!(
            format!("{err:#}").contains("--abortkey requires a value"),
            "{err:#}"
        );
        // But a dash-leading integer next arg is still accepted.
        let a = args_of(parse(&["in.mcr", "-o", "out.exe", "--abortkey", "-1"]).unwrap());
        assert_eq!(a.settings.abort_play_key, -1);
    }

    #[test]
    fn help_returns_parsed_help() {
        assert!(matches!(parse(&["--help"]), Ok(Parsed::Help)));
        assert!(matches!(parse(&["-h"]), Ok(Parsed::Help)));
        assert!(matches!(parse(&["--version"]), Ok(Parsed::Version)));
        assert!(matches!(parse(&["-V"]), Ok(Parsed::Version)));
        assert!(parse(&["--version=x"]).is_err());
        // Help wins over an incomplete invocation, but an unknown
        // option BEFORE it still errors (options are scanned in
        // order, so a typo is not masked by a later `--help`).
        assert!(matches!(parse(&["in.mcr", "--help"]), Ok(Parsed::Help)));
        assert!(parse(&["--bogus", "--help"]).is_err());
    }

    #[test]
    fn mod_and_bool_values_whitespace_trimmed() {
        // Same `.NET TryParse` whitespace tolerance `parse_key` has:
        // `--abortkeymod " 2"` / `--hideplaybox=" true "` must not
        // error while `--abortkey " 81 "` succeeds.
        let a = args_of(
            parse(&[
                "in.mcr",
                "-o",
                "out.exe",
                "--abortkeymod",
                " 2",
                "--hideplaybox= true ",
            ])
            .unwrap(),
        );
        assert_eq!(a.settings.abort_play_key_mod.0, 2);
        assert!(a.settings.hide_play_wnd);
    }

    #[test]
    fn output_without_file_name_is_rejected_not_redirected() {
        // `-o ..` used to write a hidden `../.exe` and report success:
        // the empty-name fallback fed `with_file_name(".exe")`.
        for bad in ["..", ".", "/", "foo/..", "../", "foo/.", "foo/", "out.exe/"] {
            let err = resolve_output_path(Path::new(bad)).unwrap_err();
            assert!(
                format!("{err:#}").contains("no file name"),
                "{bad}: {err:#}"
            );
        }
        // Normal names keep the DefaultExt behaviour.
        assert_eq!(
            resolve_output_path(Path::new("out")).unwrap(),
            PathBuf::from("out.exe")
        );
        assert_eq!(
            resolve_output_path(Path::new("dir/out.exe")).unwrap(),
            PathBuf::from("dir/out.exe")
        );
        assert_eq!(
            resolve_output_path(Path::new(".exe")).unwrap(),
            PathBuf::from(".exe")
        );
        assert_eq!(
            resolve_output_path(Path::new("foo.")).unwrap(),
            PathBuf::from("foo..exe")
        );
    }

    /// Non-UTF-8 paths (legal on Unix) must survive argv parsing
    /// byte-for-byte: the lossy argv baked U+FFFD into the name, so
    /// compile read a different input than named — or wrote the exe
    /// to a mangled output name while reporting success for it.
    #[cfg(unix)]
    #[test]
    fn non_utf8_paths_survive_argv_parsing() {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        let input = OsString::from_vec(b"in-\xff.mcr".to_vec());
        let output = OsString::from_vec(b"out-\xfe.exe".to_vec());
        // Positional input + `-o <value>` form.
        let a = args_of(
            parse_args_from(
                &[input.clone(), OsString::from("-o"), output.clone()],
                fresh_args(),
            )
            .unwrap(),
        );
        assert_eq!(a.input.as_os_str().as_bytes(), b"in-\xff.mcr");
        assert_eq!(a.output.unwrap().as_os_str().as_bytes(), b"out-\xfe.exe");
        // `--output=<value>` inline form.
        let mut inline = OsString::from("--output=");
        inline.push(&output);
        let a = args_of(parse_args_from(&[input, inline], fresh_args()).unwrap());
        assert_eq!(a.output.unwrap().as_os_str().as_bytes(), b"out-\xfe.exe");
    }

    #[test]
    fn special_character_paths_and_flags_verbatim() {
        // Leading/trailing spaces, a colon, CR/LF and unicode in
        // the input/output names are the user's file names, not
        // whitespace to trim or punctuation to normalize: argv
        // parsing keeps them byte-for-byte, alongside the boolean
        // compile flags.
        let a = args_of(
            parse(&[
                " đầu vào\r\n.mcr",
                "--output= ra: ü\n.exe ",
                "--hideplaybox",
                "--blockinput=false",
                "--licensed=false",
                "--force",
            ])
            .unwrap(),
        );
        assert_eq!(a.input, PathBuf::from(" đầu vào\r\n.mcr"));
        assert_eq!(a.output, Some(PathBuf::from(" ra: ü\n.exe ")));
        assert!(a.settings.hide_play_wnd);
        assert!(!a.settings.block_input_on_playback);
        assert_eq!(a.licensed_override, Some(false));
        assert!(a.force);
        // The extension-less append preserves a trailing space
        // inside the name instead of trimming it away.
        assert_eq!(
            resolve_output_path(Path::new(" out ")).unwrap(),
            PathBuf::from(" out .exe")
        );
    }

    #[test]
    fn win_key_vks_rejected_not_silently_unbound() {
        // LWin/RWin (91/92) pass the byte-range check, but the
        // trailer writer sanitizes them to unbound (0) — a bare
        // Win press is the Win modifier, not a capturable hotkey
        // key. Accepting `--abortkey 91` therefore compiled an
        // exe with no abort hotkey while reporting success.
        // Every spelling that resolves to 91/92 (numeric, key
        // name, KeyCode escape) must fail fast on both flags,
        // while the neighbouring codes and the explicit unbind
        // stay legal.
        for flag in ["--abortkey", "--pausekey"] {
            for bad in [
                "91",
                "92",
                " 91 ",
                "+92",
                "LWin",
                "RWin",
                "LWindows",
                "RWindows",
                "KeyCode91",
                "KeyCode92",
            ] {
                let err = parse(&["in.mcr", "-o", "out.exe", flag, bad]).unwrap_err();
                let msg = format!("{err:#}");
                assert!(msg.contains(flag), "{flag} {bad}: {msg}");
                assert!(
                    msg.contains("cannot be a hotkey key"),
                    "{flag} {bad}: {msg}"
                );
            }
        }
        for (flag, good, vk) in [
            ("--abortkey", "90", 90),
            ("--abortkey", "93", 93),
            ("--pausekey", "90", 90),
            ("--pausekey", "93", 93),
            ("--abortkey", "0", 0),
            ("--pausekey", "0", 0),
        ] {
            let a = args_of(
                parse(&["in.mcr", "-o", "out.exe", flag, good])
                    .unwrap_or_else(|e| panic!("{flag} {good}: {e:#}")),
            );
            let got = if flag == "--abortkey" {
                a.settings.abort_play_key
            } else {
                a.settings.pause_play_key
            };
            assert_eq!(got, vk, "{flag} {good}");
        }
    }

    #[test]
    fn vk_above_byte_range_rejected_not_silently_unbound() {
        // A VK is a byte code: the runner's trailer parser drops
        // values above 255 to unbound (0), so accepting `--abortkey
        // 300` here compiled "successfully" into an exe whose abort
        // hotkey could never fire. Reject at compile time instead;
        // the byte boundary and the negative fail-closed form stay
        // legal.
        for bad in ["256", "300", "65535", "KeyCode300"] {
            let err = parse(&["in.mcr", "-o", "out.exe", "--abortkey", bad]).unwrap_err();
            assert!(
                format!("{err:#}").contains("out of range"),
                "{bad}: {err:#}"
            );
        }
        let err = parse(&["in.mcr", "-o", "out.exe", "--pausekey", "256"]).unwrap_err();
        assert!(format!("{err:#}").contains("out of range"), "{err:#}");
        let a = args_of(parse(&["in.mcr", "-o", "out.exe", "--abortkey", "255"]).unwrap());
        assert_eq!(a.settings.abort_play_key, 255);
        let a = args_of(parse(&["in.mcr", "-o", "out.exe", "--abortkey", "-1"]).unwrap());
        assert_eq!(a.settings.abort_play_key, -1);
    }

    #[test]
    fn abort_and_pause_key_accept_displayed_and_common_aliases() {
        // The same spellings `.mcr` Keyboard lines and the edit
        // dialog accept — menu labels, hotkey-capture names, common
        // spellings and bare modifiers — must work for
        // `--abortkey`/`--pausekey` instead of bailing as
        // unrecognised.
        for (name, vk) in [
            ("PgUp", 33),
            ("PgDn", 34),
            ("Ins", 45),
            ("Del", 46),
            ("Backspace", 8),
            ("CapsLock", 20),
            ("ScrollLock", 145),
            ("Esc", 27),
            ("Spacebar", 32),
            ("Shift", 16),
            ("Control", 17),
            ("Ctrl", 17),
            ("Alt", 18),
        ] {
            let a = args_of(
                parse(&["in.mcr", "-o", "out.exe", "--abortkey", name])
                    .unwrap_or_else(|e| panic!("--abortkey {name}: {e:#}")),
            );
            assert_eq!(a.settings.abort_play_key, vk, "--abortkey {name}");
            let a = args_of(
                parse(&["in.mcr", "-o", "out.exe", "--pausekey", name])
                    .unwrap_or_else(|e| panic!("--pausekey {name}: {e:#}")),
            );
            assert_eq!(a.settings.pause_play_key, vk, "--pausekey {name}");
        }
        // A genuinely unknown name still bails.
        assert!(parse(&["in.mcr", "-o", "out.exe", "--abortkey", "Bogus"]).is_err());
    }

    #[test]
    fn unbound_key_spellings_accepted_and_errors_name_the_flag() {
        // `vk_by_key_name` returns 0 for an unknown name AND for
        // the recognised unbound spellings, so `--abortkey
        // KeyCode0` / `--abortkey none` used to bail as
        // "unrecognised key" while `--abortkey 0` and
        // `--abortkey KeyCode-1` compiled as the explicit unbind
        // they are. Every spelling of unbound must behave alike,
        // for both hotkeys.
        for spelling in [
            "0",
            "-0",
            "KeyCode0",
            "keycode0",
            "KeyCode-0",
            "KeyCode+0",
            "KeyCode00",
            "KeyCode 0",
            " KeyCode0 ",
            "none",
            "None",
            "NONE",
            "nOnE",
            " None ",
        ] {
            let a = args_of(
                parse(&["in.mcr", "-o", "out.exe", "--abortkey", spelling])
                    .unwrap_or_else(|e| panic!("--abortkey {spelling:?}: {e:#}")),
            );
            assert_eq!(a.settings.abort_play_key, 0, "--abortkey {spelling:?}");
            let a = args_of(
                parse(&["in.mcr", "-o", "out.exe", "--pausekey", spelling])
                    .unwrap_or_else(|e| panic!("--pausekey {spelling:?}: {e:#}")),
            );
            assert_eq!(a.settings.pause_play_key, 0, "--pausekey {spelling:?}");
        }
        // A typo still bails instead of silently unbinding, and
        // the error names the flag that was actually typed.
        for (flag, bad) in [
            ("--abortkey", "Bogus"),
            ("--pausekey", "Bogus"),
            ("--abortkey", "KeyCode"),
            ("--abortkey", "KeyCode5x"),
        ] {
            let err = parse(&["in.mcr", "-o", "out.exe", flag, bad]).unwrap_err();
            let msg = format!("{err:#}");
            assert!(
                msg.contains(&format!("{flag}: unrecognised key `{bad}`")),
                "{flag} {bad}: {msg}"
            );
        }
        // An integer past `i32` range is an out-of-range VK code,
        // not an unrecognised name, in both spellings.
        for bad in ["99999999999999999999", "KeyCode99999999999999999999"] {
            let err = parse(&["in.mcr", "-o", "out.exe", "--abortkey", bad]).unwrap_err();
            let msg = format!("{err:#}");
            assert!(msg.contains("--abortkey: VK code"), "{bad}: {msg}");
            assert!(msg.contains("out of range"), "{bad}: {msg}");
            assert!(!msg.contains("unrecognised"), "{bad}: {msg}");
        }
        // Whitespace-only values are empty values, not a key/mod
        // named by invisible characters.
        for flag in ["--abortkey", "--pausekeymod"] {
            let err = parse(&["in.mcr", "-o", "out.exe", flag, "  "]).unwrap_err();
            assert!(
                format!("{err:#}").contains(&format!("{flag} requires a non-empty value")),
                "{flag}: {err:#}"
            );
        }
        // `--*mod` errors name the typed flag too, without leaking
        // a raw integer-parse error.
        for (flag, bad) in [("--pausekeymod", "bogus"), ("--abortkeymod", "16")] {
            let err = parse(&["in.mcr", "-o", "out.exe", flag, bad]).unwrap_err();
            let msg = format!("{err:#}");
            assert!(
                msg.contains(&format!(
                    "{flag} expects a HotkeyModifiers bitmask 0-15 or modifier names"
                )),
                "{flag} {bad}: {msg}"
            );
            assert!(!msg.contains("--*mod"), "{flag} {bad}: {msg}");
            assert!(!msg.contains("invalid digit"), "{flag} {bad}: {msg}");
        }
        // The boolean neighbours already name their flag and the
        // expected values; pin `--licensed` alongside the existing
        // `--hideplaybox`/`--blockinput` checks.
        let err = parse(&["in.mcr", "-o", "out.exe", "--licensed=1"]).unwrap_err();
        assert!(
            format!("{err:#}").contains("--licensed expects true or false, got `1`"),
            "{err:#}"
        );
    }

    #[test]
    fn modifier_name_spellings_load_as_named() {
        // The key options accept the key name the chord label
        // shows (`--abortkey Q`), and the settings/launcher
        // stores accept the modifier names from that same label
        // (`Ctrl+Alt`), but the modifier options only took the
        // raw bitmask: `--abortkeymod Ctrl+Alt` failed even
        // though it names the chord plainly. The named forms
        // load as the bitmask they denote, for both hotkeys;
        // numeric values and unknown/contradictory names keep
        // their existing readings and errors.
        for (spelling, expected) in [
            ("Ctrl", 2),
            ("control", 2),
            ("Ctrl+Alt", 3),
            ("Shift+Ctrl+Alt+Windows", 15),
            ("win", 8),
            ("none", 0),
            (" Ctrl + Alt ", 3),
            ("2", 2),
            ("0", 0),
        ] {
            let a = args_of(
                parse(&["in.mcr", "-o", "out.exe", "--abortkeymod", spelling])
                    .unwrap_or_else(|e| panic!("--abortkeymod {spelling:?}: {e:#}")),
            );
            assert_eq!(
                a.settings.abort_play_key_mod.0, expected,
                "--abortkeymod {spelling:?}"
            );
            let a = args_of(
                parse(&[
                    "in.mcr",
                    "-o",
                    "out.exe",
                    &format!("--pausekeymod={spelling}"),
                ])
                .unwrap_or_else(|e| panic!("--pausekeymod={spelling:?}: {e:#}")),
            );
            assert_eq!(
                a.settings.pause_play_key_mod.0, expected,
                "--pausekeymod={spelling:?}"
            );
        }
        for bad in ["bogus", "Ctrl+Banana", "None+Ctrl", "16", "-1"] {
            let err = parse(&["in.mcr", "-o", "out.exe", "--abortkeymod", bad]).unwrap_err();
            assert!(
                format!("{err:#}").contains("--abortkeymod expects"),
                "{bad}: {err:#}"
            );
        }
    }

    #[test]
    fn key_spellings_with_invisible_chars_match_name_lookup() {
        // A collation-ignorable pasted into a key name is rejected
        // for ordinary names (`Ent\u{AD}er`) and the strict `.mcr`
        // path errors on `Key\u{AD}Code5`, so the `KeyCode0`
        // unbound spelling must not accept it either — that would
        // make only the zero tail valid. NBSP padding is plain
        // whitespace padding and stays accepted; NBSP inside the
        // name is not ignorable and breaks it.
        for spelling in [
            "\u{212A}eyCode0",
            "\u{212A}eyCode00",
            "\u{A0}KeyCode0\u{A0}",
            "\u{A0}none\u{A0}",
        ] {
            let a = args_of(
                parse(&["in.mcr", "-o", "out.exe", "--abortkey", spelling])
                    .unwrap_or_else(|e| panic!("--abortkey {spelling:?}: {e:#}")),
            );
            assert_eq!(a.settings.abort_play_key, 0, "--abortkey {spelling:?}");
            let a = args_of(
                parse(&["in.mcr", "-o", "out.exe", "--pausekey", spelling])
                    .unwrap_or_else(|e| panic!("--pausekey {spelling:?}: {e:#}")),
            );
            assert_eq!(a.settings.pause_play_key, 0, "--pausekey {spelling:?}");
        }
        for bad in [
            "Key\u{AD}Code0",
            "Key\u{200B}Code0",
            "\u{AD}KeyCode0",
            "KeyCode\u{AD}0",
            "KeyCode0\u{AD}",
            "no\u{AD}ne",
            "Ent\u{AD}er",
            "Key\u{A0}Code0",
        ] {
            for flag in ["--abortkey", "--pausekey"] {
                let err = parse(&["in.mcr", "-o", "out.exe", flag, bad]).unwrap_err();
                assert!(
                    format!("{err:#}").contains(&format!("{flag}: unrecognised key")),
                    "{flag} {bad:?}: {err:#}"
                );
            }
        }
        // The Kelvin-sign escape past `i32` range is an
        // out-of-range code, not an unrecognised name, matching
        // the verbatim `KeyCode<digits>` spelling.
        let err = parse(&[
            "in.mcr",
            "-o",
            "out.exe",
            "--abortkey",
            "\u{212A}eyCode99999999999999999999",
        ])
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("out of range"), "{msg}");
        assert!(!msg.contains("unrecognised"), "{msg}");
    }

    #[test]
    fn pause_key_accepted_for_compiled_pause_hotkey() {
        // The Settings dialog refuses the Pause key (VK 19) for
        // Play/Pause because the settings-store load migration
        // resets a stored `PausePlayKey == 19` to Ctrl+P. A
        // compiled exe does not persist through that store: the
        // chord rides in the trailer and the runner applies it to
        // in-memory settings it never saves back, so the migration
        // never sees it and Pause genuinely arms at playback (see
        // the engine's trailer/registration pin). The CLI must
        // therefore keep accepting it — by code and by name — and
        // emit it verbatim instead of refusing or rewriting it.
        for spelling in ["19", "Pause"] {
            let a = args_of(
                parse(&[
                    "in.mcr",
                    "-o",
                    "out.exe",
                    "--pausekey",
                    spelling,
                    "--pausekeymod",
                    "0",
                ])
                .unwrap(),
            );
            assert_eq!(a.settings.pause_play_key, 19, "{spelling}");
            assert!(
                a.settings
                    .trailer_line()
                    .contains("pausekey=19;pausekeymod=0"),
                "{spelling}: {}",
                a.settings.trailer_line()
            );
        }
    }

    #[test]
    fn key_value_whitespace_trimmed() {
        let a = args_of(parse(&["in.mcr", "-o", "out.exe", "--abortkey", " 81 "]).unwrap());
        assert_eq!(a.settings.abort_play_key, 81);
    }

    #[test]
    fn help_version_and_usage_errors_do_not_load_settings() {
        // Seeding reads settings.json via `load_settings`, which is
        // not a pure read: it sweeps stale config-dir orphans and,
        // on Windows first run, imports the registry store and
        // writes settings.json. `--help`/`--version` and every
        // usage error must answer without those side effects; only
        // a fully valid invocation may seed.
        use std::cell::Cell;
        for parts in [
            vec!["--help"],
            vec!["--version"],
            vec!["--bogus"],
            vec!["in.mcr"], // missing -o
            vec!["in.mcr", "other.mcr", "-o", "out.exe"], // two inputs
            vec!["in.mcr", "-o"], // missing value
        ] {
            let seeded = Cell::new(false);
            let _ = parse_args_lazy(&argv(&parts), || {
                seeded.set(true);
                fresh_args()
            });
            assert!(!seeded.get(), "{parts:?} loaded settings");
        }
        // A valid invocation seeds exactly once, and seeded values
        // still apply (here: hideplaybox seeded on, `=false` unset).
        let seeded = Cell::new(0);
        let a = args_of(
            parse_args_lazy(
                &argv(&["in.mcr", "-o", "out.exe", "--hideplaybox=false"]),
                || {
                    seeded.set(seeded.get() + 1);
                    let mut args = fresh_args();
                    args.settings.hide_play_wnd = true;
                    args
                },
            )
            .unwrap(),
        );
        assert_eq!(seeded.get(), 1);
        assert!(!a.settings.hide_play_wnd);
    }

    #[test]
    fn dash_leading_path_value_error_points_at_equals_form() {
        // `-o -x.exe`: a value IS present, it just looks like an
        // option. Saying only "requires a value" sends the user
        // looking for a missing argument; the error must name the
        // dash-leading value and the spelling that accepts it.
        for (parts, want) in [
            (vec!["in.mcr", "-o", "-x.exe"], "--output=-x.exe"),
            (vec!["in.mcr", "--output", "-x.exe"], "--output=-x.exe"),
            (
                vec!["in.mcr", "-o", "out.exe", "--runner", "-run"],
                "--runner=-run",
            ),
            // A following known flag is not swallowed as the value,
            // and the hint still covers a file literally named so.
            (vec!["in.mcr", "-o", "--force"], "--output=--force"),
            // `--` is the separator, not an output value: `-o -- -x`
            // must not report a plain missing value either.
            (vec!["in.mcr", "-o", "--", "-x.exe"], "--output="),
        ] {
            let err = parse(&parts).unwrap_err();
            let msg = format!("{err:#}");
            assert!(msg.contains("requires a value"), "{parts:?}: {msg}");
            assert!(msg.contains(want), "{parts:?}: {msg}");
        }
        // The `=` forms accept dash-leading paths verbatim, and a
        // dash-leading input works after `--` (options before it).
        let a = args_of(parse(&["in.mcr", "--output=-x.exe", "--runner=-run"]).unwrap());
        assert_eq!(a.output, Some(PathBuf::from("-x.exe")));
        assert_eq!(a.runner, Some(PathBuf::from("-run")));
        let a = args_of(parse(&["-o", "out.exe", "--", "-in.mcr"]).unwrap());
        assert_eq!(a.input, PathBuf::from("-in.mcr"));
        let a = args_of(parse(&["in.mcr", "--output=--"]).unwrap());
        assert_eq!(a.output, Some(PathBuf::from("--")));
        // A second `--` is a positional input named `--`.
        let a = args_of(parse(&["-o", "out.exe", "--", "--"]).unwrap());
        assert_eq!(a.input, PathBuf::from("--"));
    }

    #[test]
    fn numeric_dash_value_error_names_the_flag_it_looks_like() {
        let err = parse(&["in.mcr", "-o", "out.exe", "--abortkey", "--runner"]).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("--abortkey requires a value"), "{msg}");
        assert!(msg.contains("--runner"), "{msg}");
        assert!(msg.contains("--abortkey="), "{msg}");
        // Genuinely missing at end of argv: plain missing value.
        let err = parse(&["in.mcr", "-o", "out.exe", "--abortkey"]).unwrap_err();
        assert!(
            format!("{err:#}").contains("--abortkey requires a value"),
            "{err:#}"
        );
    }

    #[test]
    fn empty_missing_and_extra_positionals_are_named() {
        // An empty input (a shell variable that expanded away) used
        // to parse fine and fail later as `cannot read : ...`.
        for parts in [vec!["", "-o", "out.exe"], vec!["-o", "out.exe", "--", ""]] {
            let err = parse(&parts).unwrap_err();
            assert!(format!("{err:#}").contains("empty"), "{parts:?}: {err:#}");
        }
        // No input at all says so, not just the usage line.
        for parts in [vec![], vec!["-o", "out.exe"]] {
            let err = parse(&parts).unwrap_err();
            assert!(
                format!("{err:#}").contains("missing <input.mcr>"),
                "{parts:?}: {err:#}"
            );
        }
        // Extra positionals are named so the user can see which
        // argument to drop.
        let err = parse(&["a.mcr", "b.mcr", "-o", "out.exe"]).unwrap_err();
        assert!(
            format!("{err:#}").contains("unexpected extra argument `b.mcr`"),
            "{err:#}"
        );
        // `--hideplaybox false` (space form) leaves `false` as an
        // extra positional: point at the `=false` spelling.
        let err = parse(&["in.mcr", "--hideplaybox", "false", "-o", "out.exe"]).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("unexpected extra argument `false`"), "{msg}");
        assert!(msg.contains("=false"), "{msg}");
    }

    #[test]
    fn bare_bool_flag_space_value_is_not_the_input() {
        // `--hideplaybox false -o out.exe` names no input: the
        // space-form value must not silently become the input
        // (compiling a same-named file with the flag SET, the
        // opposite of what was asked). Any case `=value` accepts
        // counts, for every boolean option.
        for parts in [
            vec!["--hideplaybox", "false", "-o", "out.exe"],
            vec!["--licensed", "False", "-o", "out.exe"],
            vec!["--blockinput", " TRUE ", "-o", "out.exe"],
        ] {
            let err = parse(&parts).unwrap_err();
            let msg = format!("{err:#}");
            assert!(msg.contains("=true/=false"), "{parts:?}: {msg}");
            assert!(msg.contains("missing <input.mcr>"), "{parts:?}: {msg}");
        }
        // With the real input after it, the stray value — not
        // the input — is the extra argument named.
        let err = parse(&["--hideplaybox", "false", "in.mcr", "-o", "out.exe"]).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("unexpected extra argument `false`"), "{msg}");
        assert!(msg.contains("=false"), "{msg}");
        // An input genuinely named `false` still parses before
        // the flag, after `--`, and after the `=value` spelling.
        for parts in [
            vec!["false", "--hideplaybox", "-o", "out.exe"],
            vec!["--hideplaybox", "-o", "out.exe", "--", "false"],
            vec!["--hideplaybox=false", "false", "-o", "out.exe"],
        ] {
            let a = args_of(parse(&parts).unwrap());
            assert_eq!(a.input, PathBuf::from("false"), "{parts:?}");
        }
    }

    #[test]
    fn force_space_value_is_not_the_input() {
        // `--force` takes no value at all (`--force=false` is
        // rejected as such), so a separate `true`/`false` after it
        // is the same space-form mistake as after a boolean
        // option — but it used to slip past the stray-value check:
        // as the only positional it silently became the input
        // (compiling a same-named file WITH the overwrite prompt
        // skipped, the opposite of `--force false`), and with a
        // real input after it the extra-argument error named the
        // input instead of the stray token.
        for parts in [
            vec!["--force", "false", "-o", "out.exe"],
            vec!["--force", "True", "-o", "out.exe"],
        ] {
            let err = parse(&parts).unwrap_err();
            let msg = format!("{err:#}");
            assert!(
                msg.contains("`--force` does not take a value"),
                "{parts:?}: {msg}"
            );
            assert!(msg.contains("missing <input.mcr>"), "{parts:?}: {msg}");
        }
        let err = parse(&["--force", "false", "in.mcr", "-o", "out.exe"]).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("unexpected extra argument `false`"), "{msg}");
        assert!(msg.contains("`--force` does not take a value"), "{msg}");
        // An input genuinely named `false` still parses before
        // the flag and after `--`.
        for parts in [
            vec!["false", "--force", "-o", "out.exe"],
            vec!["--force", "-o", "out.exe", "--", "false"],
        ] {
            let a = args_of(parse(&parts).unwrap());
            assert_eq!(a.input, PathBuf::from("false"), "{parts:?}");
            assert!(a.force, "{parts:?}");
        }
    }

    #[test]
    fn bare_bool_flag_other_space_values_are_not_the_input() {
        // The stray-value guard only recognised `true`/`false`, so
        // the other spellings a boolean value is commonly typed in
        // — `1`/`0` (this app's own settings/trailer spelling,
        // `hideplaybox=1`), `yes`/`no`, `on`/`off` — still became
        // the input as the only positional: `--licensed 0` compiled
        // a same-named file LICENSED (the bare flag set), the
        // opposite of what was asked, and `--force 1` compiled one
        // with the overwrite prompt skipped. The space forms
        // must not silently mean something else either.
        for parts in [
            vec!["--licensed", "0", "-o", "out.exe"],
            vec!["--hideplaybox", "1", "-o", "out.exe"],
            vec!["--blockinput", "off", "-o", "out.exe"],
            vec!["--hideplaybox", "YES", "-o", "out.exe"],
        ] {
            let err = parse(&parts).unwrap_err();
            let msg = format!("{err:#}");
            assert!(msg.contains("=true/=false"), "{parts:?}: {msg}");
            assert!(msg.contains("missing <input.mcr>"), "{parts:?}: {msg}");
        }
        for parts in [
            vec!["--force", "1", "-o", "out.exe"],
            vec!["--force", "no", "-o", "out.exe"],
        ] {
            let err = parse(&parts).unwrap_err();
            let msg = format!("{err:#}");
            assert!(
                msg.contains("`--force` does not take a value"),
                "{parts:?}: {msg}"
            );
            assert!(msg.contains("missing <input.mcr>"), "{parts:?}: {msg}");
        }
        // With the real input after it, the stray token — not the
        // input — is the extra argument named.
        let err = parse(&["--hideplaybox", "0", "in.mcr", "-o", "out.exe"]).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("unexpected extra argument `0`"), "{msg}");
        assert!(msg.contains("=true/=false"), "{msg}");
        // An input genuinely named `0`/`on` still parses before
        // the flag, after `--`, and after the `=value` spelling.
        for parts in [
            vec!["0", "--licensed", "-o", "out.exe"],
            vec!["--licensed", "-o", "out.exe", "--", "0"],
            vec!["--hideplaybox=false", "on", "-o", "out.exe"],
            vec!["--force", "-o", "out.exe", "--", "1"],
        ] {
            let a = args_of(parse(&parts).unwrap());
            assert!(
                a.input == PathBuf::from("0")
                    || a.input == PathBuf::from("on")
                    || a.input == PathBuf::from("1"),
                "{parts:?}: {:?}",
                a.input
            );
        }
    }

    #[test]
    fn bare_bool_flag_single_letter_space_values_are_not_the_input() {
        // The stray-value guard recognised `true`/`false`, `1`/`0`,
        // `yes`/`no` and `on`/`off`, but not the single-letter
        // spellings `y`/`n` and `t`/`f` — `y` is even this binary's
        // own overwrite-prompt spelling. As the only positional
        // they became the input: `--licensed n` compiled a
        // same-named file LICENSED (the bare flag set), the
        // opposite of what was asked, and `--force n` compiled one
        // with the overwrite prompt skipped. Their `=value` forms
        // are already rejected (`--hideplaybox=n` expects
        // true/false), so the space forms must not silently mean
        // something else either.
        for parts in [
            vec!["--licensed", "n", "-o", "out.exe"],
            vec!["--hideplaybox", "Y", "-o", "out.exe"],
            vec!["--blockinput", "f", "-o", "out.exe"],
            vec!["--hideplaybox", "\"t\"", "-o", "out.exe"],
        ] {
            let err = parse(&parts).unwrap_err();
            let msg = format!("{err:#}");
            assert!(msg.contains("=true/=false"), "{parts:?}: {msg}");
            assert!(msg.contains("missing <input.mcr>"), "{parts:?}: {msg}");
        }
        let err = parse(&["--force", "n", "-o", "out.exe"]).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("`--force` does not take a value"), "{msg}");
        assert!(msg.contains("missing <input.mcr>"), "{msg}");
        // With the real input after it, the stray token — not the
        // input — is the extra argument named.
        let err = parse(&["--hideplaybox", "n", "in.mcr", "-o", "out.exe"]).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("unexpected extra argument `n`"), "{msg}");
        assert!(msg.contains("=true/=false"), "{msg}");
        // An input genuinely named `y`/`f` still parses before the
        // flag, after `--`, and after the `=value` spelling.
        for parts in [
            vec!["y", "--hideplaybox", "-o", "out.exe"],
            vec!["--licensed", "-o", "out.exe", "--", "y"],
            vec!["--hideplaybox=false", "f", "-o", "out.exe"],
            vec!["--force", "-o", "out.exe", "--", "n"],
        ] {
            let a = args_of(parse(&parts).unwrap());
            assert!(
                ["y", "f", "n"].contains(&a.input.to_str().unwrap_or_default()),
                "{parts:?}: {:?}",
                a.input
            );
        }
    }

    #[test]
    fn bare_bool_flag_enabled_disabled_space_values_are_not_the_input() {
        // The stray-value guard recognised the common boolean
        // spellings but not `enabled`/`disabled` — as the only
        // positional they became the input: `--licensed disabled`
        // compiled a same-named file LICENSED (the bare flag set),
        // the opposite of what was asked, and `--force disabled`
        // compiled one with the overwrite prompt skipped.
        // The space forms must not silently mean something else either.
        for parts in [
            vec!["--licensed", "disabled", "-o", "out.exe"],
            vec!["--hideplaybox", "ENABLED", "-o", "out.exe"],
            vec!["--blockinput", "\"disabled\"", "-o", "out.exe"],
        ] {
            let err = parse(&parts).unwrap_err();
            let msg = format!("{err:#}");
            assert!(msg.contains("=true/=false"), "{parts:?}: {msg}");
            assert!(msg.contains("missing <input.mcr>"), "{parts:?}: {msg}");
        }
        let err = parse(&["--force", "disabled", "-o", "out.exe"]).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("`--force` does not take a value"), "{msg}");
        assert!(msg.contains("missing <input.mcr>"), "{msg}");
        // With the real input after it, the stray token — not the
        // input — is the extra argument named.
        let err = parse(&["--hideplaybox", "disabled", "in.mcr", "-o", "out.exe"]).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("unexpected extra argument `disabled`"),
            "{msg}"
        );
        assert!(msg.contains("=true/=false"), "{msg}");
        // An input genuinely named `enabled`/`disabled` still
        // parses before the flag, after `--`, and after the
        // `=value` spelling.
        for parts in [
            vec!["enabled", "--hideplaybox", "-o", "out.exe"],
            vec!["--licensed", "-o", "out.exe", "--", "disabled"],
            vec!["--hideplaybox=false", "disabled", "-o", "out.exe"],
            vec!["--force", "-o", "out.exe", "--", "enabled"],
        ] {
            let a = args_of(parse(&parts).unwrap());
            assert!(
                ["enabled", "disabled"].contains(&a.input.to_str().unwrap_or_default()),
                "{parts:?}: {:?}",
                a.input
            );
        }
    }

    #[test]
    fn bare_bool_flag_detached_equals_and_enable_disable_are_not_the_input() {
        // Two more spellings of the same space-form mistake slipped
        // past the stray-value guard and became the input:
        // `--licensed =false` (the documented `=value` tail detached
        // by a space) compiled a same-named file LICENSED, and
        // `--licensed disable` did the same — while
        // `--hideplaybox=disable` is already rejected as not
        // true/false, so neither space form may silently mean the
        // opposite either.
        for parts in [
            vec!["--licensed", "=false", "-o", "out.exe"],
            vec!["--hideplaybox", "=0", "-o", "out.exe"],
            vec!["--blockinput", "\"=disabled\"", "-o", "out.exe"],
            vec!["--licensed", "disable", "-o", "out.exe"],
            vec!["--hideplaybox", "ENABLE", "-o", "out.exe"],
        ] {
            let err = parse(&parts).unwrap_err();
            let msg = format!("{err:#}");
            assert!(msg.contains("=true/=false"), "{parts:?}: {msg}");
            assert!(msg.contains("missing <input.mcr>"), "{parts:?}: {msg}");
        }
        let err = parse(&["--force", "=true", "-o", "out.exe"]).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("`--force` does not take a value"), "{msg}");
        assert!(msg.contains("missing <input.mcr>"), "{msg}");
        // With the real input after it, the stray token — not the
        // input — is the extra argument named.
        let err = parse(&["--hideplaybox", "=false", "in.mcr", "-o", "out.exe"]).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("unexpected extra argument `=false`"),
            "{msg}"
        );
        // Inputs genuinely named `enable`/`=false` still parse
        // before the flag, after `--`, and after the `=value`
        // spelling.
        for parts in [
            vec!["enable", "--hideplaybox", "-o", "out.exe"],
            vec!["--licensed", "-o", "out.exe", "--", "=false"],
            vec!["--hideplaybox=false", "disable", "-o", "out.exe"],
        ] {
            let a = args_of(parse(&parts).unwrap());
            assert!(
                ["enable", "disable", "=false"].contains(&a.input.to_str().unwrap_or_default()),
                "{parts:?}: {:?}",
                a.input
            );
        }
    }

    #[test]
    fn quoted_space_bool_value_is_not_the_input() {
        // Path arguments strip one surrounding quote pair, so a
        // quoted space-form boolean value (`--hideplaybox "false"`,
        // copied from a script or task definition) lands as the
        // positional `false` — the stray-value guard must judge the
        // unquoted spelling too, or it silently becomes the input
        // (compiling a same-named file with the flag SET, the
        // opposite of what was asked; `--force "false"` likewise
        // skips the overwrite prompt).
        for parts in [
            vec!["--hideplaybox", "\"false\"", "-o", "out.exe"],
            vec!["--licensed", "\"0\"", "-o", "out.exe"],
            vec!["--blockinput", "\" TRUE \"", "-o", "out.exe"],
        ] {
            let err = parse(&parts).unwrap_err();
            let msg = format!("{err:#}");
            assert!(msg.contains("=true/=false"), "{parts:?}: {msg}");
            assert!(msg.contains("missing <input.mcr>"), "{parts:?}: {msg}");
        }
        let err = parse(&["--force", "\"false\"", "-o", "out.exe"]).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("`--force` does not take a value"), "{msg}");
        assert!(msg.contains("missing <input.mcr>"), "{msg}");
        // With the real input after it, the stray token — not the
        // input — is the extra argument named, unquoted.
        let err = parse(&["--hideplaybox", "\"false\"", "in.mcr", "-o", "out.exe"]).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("unexpected extra argument `false`"), "{msg}");
        assert!(msg.contains("=false"), "{msg}");
        // Only ONE pair goes: a double-quoted token names a file
        // literally named `"false"` and still parses as the input,
        // as does a quoted `false` after `--`.
        let a = args_of(parse(&["--hideplaybox", "\"\"false\"\"", "-o", "out.exe"]).unwrap());
        assert_eq!(a.input, PathBuf::from("\"false\""));
        let a = args_of(parse(&["--hideplaybox", "-o", "out.exe", "--", "\"false\""]).unwrap());
        assert_eq!(a.input, PathBuf::from("false"));
    }

    #[test]
    fn bare_bool_flag_detached_quoted_equals_value_is_not_the_input() {
        // The detached `=value` tail and the quoted value compose:
        // `--licensed ="false"` (a space inside the documented
        // spelling, value quoted as task definitions quote every
        // value) slipped past the stray-value guard — the guard
        // stripped the `=` but judged the still-quoted `"false"` —
        // and became the input, compiling a same-named file
        // LICENSED, the opposite of what was asked. The quoted
        // whole tail (`"=false"`) already tripped the guard.
        for parts in [
            vec!["--licensed", "=\"false\"", "-o", "out.exe"],
            vec!["--hideplaybox", "=\"0\"", "-o", "out.exe"],
            vec!["--blockinput", "= \"disabled\"", "-o", "out.exe"],
        ] {
            let err = parse(&parts).unwrap_err();
            let msg = format!("{err:#}");
            assert!(msg.contains("=true/=false"), "{parts:?}: {msg}");
            assert!(msg.contains("missing <input.mcr>"), "{parts:?}: {msg}");
        }
        let err = parse(&["--force", "=\"true\"", "-o", "out.exe"]).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("`--force` does not take a value"), "{msg}");
        assert!(msg.contains("missing <input.mcr>"), "{msg}");
        // With the real input after it, the stray token — not the
        // input — is the extra argument named, as typed.
        let err = parse(&["--hideplaybox", "=\"false\"", "in.mcr", "-o", "out.exe"]).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("unexpected extra argument `=\"false\"`"),
            "{msg}"
        );
        // Only ONE quote pair goes: a double-quoted detached value
        // names a file literally named `=""false""` and still
        // parses as the input, as does `="false"` after `--` or
        // after the `=value` spelling.
        for parts in [
            vec!["--hideplaybox", "=\"\"false\"\"", "-o", "out.exe"],
            vec!["--licensed", "-o", "out.exe", "--", "=\"false\""],
            vec!["--hideplaybox=false", "=\"false\"", "-o", "out.exe"],
        ] {
            let a = args_of(parse(&parts).unwrap());
            assert!(
                ["=\"\"false\"\"", "=\"false\""].contains(&a.input.to_str().unwrap_or_default()),
                "{parts:?}: {:?}",
                a.input
            );
        }
    }

    #[test]
    fn detached_equals_value_for_value_option_is_rejected() {
        // A space inside the documented `--name=value` spelling
        // (`--output =out.exe`) used to be taken literally: the
        // compile "succeeded" writing a file named `=out.exe`
        // (likewise `="out.exe"` / `"=out.exe"`), and `--runner
        // =runner` looked up a template named `=runner`. The
        // numeric options failed, but as an unrecognised key /
        // bitmask rather than naming the spacing mistake. The
        // boolean options already reject their detached tail;
        // value options must too, naming the spellings that work.
        for (parts, hint) in [
            (vec!["in.mcr", "--output", "=out.exe"], "--output=out.exe"),
            (vec!["in.mcr", "-o", "=out.exe"], "--output=out.exe"),
            (vec!["in.mcr", "-o", "=\"out.exe\""], "--output=out.exe"),
            (vec!["in.mcr", "-o", "\"=out.exe\""], "--output=out.exe"),
            (
                vec!["in.mcr", "-o", "out.exe", "--runner", "=runner"],
                "--runner=runner",
            ),
            (
                vec!["in.mcr", "-o", "out.exe", "--abortkey", "=81"],
                "--abortkey=81",
            ),
            (
                vec!["in.mcr", "-o", "out.exe", "--abortkeymod", "=\"2\""],
                "--abortkeymod=2",
            ),
            (
                vec!["in.mcr", "-o", "out.exe", "--pausekey", "\"=81\""],
                "--pausekey=81",
            ),
        ] {
            let err = parse(&parts).unwrap_err();
            let msg = format!("{err:#}");
            assert!(msg.contains("detached"), "{parts:?}: {msg}");
            assert!(msg.contains(hint), "{parts:?}: {msg}");
        }
        // A bare detached `=` has no value after it at all.
        let err = parse(&["in.mcr", "-o", "="]).unwrap_err();
        assert!(format!("{err:#}").contains("detached"), "{err:#}");
        // A path genuinely starting with `=` still parses via the
        // inline spelling (the value after the first `=`) or a
        // directory prefix, and `=` later in a name is untouched.
        let a = args_of(parse(&["in.mcr", "--output==out.exe"]).unwrap());
        assert_eq!(a.output, Some(PathBuf::from("=out.exe")));
        let a = args_of(parse(&["in.mcr", "-o", "./=out.exe"]).unwrap());
        assert_eq!(a.output, Some(PathBuf::from("./=out.exe")));
        let a = args_of(parse(&["in.mcr", "-o", "out=1.exe"]).unwrap());
        assert_eq!(a.output, Some(PathBuf::from("out=1.exe")));
    }

    #[test]
    fn bare_bool_flag_detached_equals_any_value_is_not_the_input() {
        // The stray-value guard only judged detached tails whose
        // value was a recognised boolean spelling, so a detached
        // tail with any other value (`--licensed =maybe`, a typo
        // like `=fals`, `=2`, or a bare `=` / `=""` with nothing
        // after it) became the input and compiled a same-named
        // file with the flag SET — while the inline spelling
        // (`--licensed=maybe`) is rejected as not true/false.
        // A leading `=` right after a bare boolean/`--force` flag
        // is unambiguously the detached tail, whatever follows
        // it, like the value options' detached tails.
        for parts in [
            vec!["--licensed", "=maybe", "-o", "out.exe"],
            vec!["--hideplaybox", "=2", "-o", "out.exe"],
            vec!["--blockinput", "=", "-o", "out.exe"],
            vec!["--licensed", "=\"\"", "-o", "out.exe"],
            vec!["--licensed", "=\"maybe\"", "-o", "out.exe"],
        ] {
            let err = parse(&parts).unwrap_err();
            let msg = format!("{err:#}");
            assert!(msg.contains("=true/=false"), "{parts:?}: {msg}");
            assert!(msg.contains("missing <input.mcr>"), "{parts:?}: {msg}");
        }
        for parts in [
            vec!["--force", "=maybe", "-o", "out.exe"],
            vec!["--force", "=", "-o", "out.exe"],
        ] {
            let err = parse(&parts).unwrap_err();
            let msg = format!("{err:#}");
            assert!(
                msg.contains("`--force` does not take a value"),
                "{parts:?}: {msg}"
            );
            assert!(msg.contains("missing <input.mcr>"), "{parts:?}: {msg}");
        }
        // With the real input after it, the detached tail — not
        // the input — is the extra argument named.
        let err = parse(&["--hideplaybox", "=maybe", "in.mcr", "-o", "out.exe"]).unwrap_err();
        assert!(
            format!("{err:#}").contains("unexpected extra argument `=maybe`"),
            "{err:#}"
        );
        // A genuine `=name` input still parses before the flag,
        // after `--`, and after the `=value` spelling; a
        // double-quoted detached value stays a literal name
        // (only one quote pair goes, as before).
        for parts in [
            vec!["=maybe", "--licensed", "-o", "out.exe"],
            vec!["--licensed", "-o", "out.exe", "--", "=maybe"],
            vec!["--hideplaybox=false", "=maybe", "-o", "out.exe"],
            vec!["--hideplaybox", "=\"\"maybe\"\"", "-o", "out.exe"],
        ] {
            let a = args_of(parse(&parts).unwrap());
            assert!(
                ["=maybe", "=\"\"maybe\"\""].contains(&a.input.to_str().unwrap_or_default()),
                "{parts:?}: {:?}",
                a.input
            );
        }
    }

    #[test]
    fn unknown_dash_input_points_at_double_dash() {
        let err = parse(&["-in.mcr", "-o", "out.exe"]).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("unknown option `-in.mcr`"), "{msg}");
        assert!(msg.contains("-- -in.mcr"), "{msg}");
        // A typo'd long flag gets no dash-path hint.
        let err = parse(&["in.mcr", "-o", "out.exe", "--bogus"]).unwrap_err();
        assert!(!format!("{err:#}").contains("-- --bogus"), "{err:#}");
    }

    #[test]
    fn unknown_option_escapes_argv_but_keeps_usage_verbatim() {
        // The argv splice is one escaped line; the usage text
        // that follows it is deliberately multi-line.
        let evil = "--bogus\nforged\u{1b}[31m\u{202e}";
        let err = parse(&["in.mcr", "-o", "out.exe", evil]).unwrap_err();
        let msg = format!("{err:#}");
        assert!(!msg.contains("forged\u{1b}"), "{msg}");
        assert!(!msg.contains('\u{202e}'), "{msg}");
        assert!(msg.contains("unknown option `--bogus\\nforged"), "{msg}");
        assert!(msg.contains(USAGE), "{msg}");
    }

    #[test]
    fn duplicate_options_last_wins_and_unicode_paths_survive() {
        // Repeated value/bool options: the last occurrence wins
        // (script wrappers append overrides), options and the
        // positional may be interspersed in any order.
        let a = args_of(
            parse(&[
                "-o",
                "first.exe",
                "--abortkey",
                "81",
                "ünïcode-🎵.mcr",
                "--output=second-🎵.exe",
                "--abortkey=82",
                "--hideplaybox",
                "--hideplaybox=false",
                "--force",
                "--force",
            ])
            .unwrap(),
        );
        assert_eq!(a.input, PathBuf::from("ünïcode-🎵.mcr"));
        assert_eq!(a.output, Some(PathBuf::from("second-🎵.exe")));
        assert_eq!(a.settings.abort_play_key, 82);
        assert!(!a.settings.hide_play_wnd);
        assert!(a.force);
    }

    #[test]
    fn unknown_option_suggests_near_miss_and_value_flags_reject_values() {
        // A near-miss typo/abbreviation/single-dash long option used
        // to get only the full usage dump; name the likely option.
        for (parts, want) in [
            (
                vec!["in.mcr", "--outpu", "x.exe"],
                "did you mean `--output`",
            ),
            (
                vec!["in.mcr", "-output", "x.exe"],
                "did you mean `--output`",
            ),
            (vec!["in.mcr", "-O", "x.exe"], "did you mean `-o`"),
            (
                vec!["in.mcr", "-o", "x.exe", "--abortky", "81"],
                "did you mean `--abortkey`",
            ),
            (
                vec!["in.mcr", "-o", "x.exe", "--abortkeym", "2"],
                "did you mean `--abortkeymod`",
            ),
            (
                vec!["in.mcr", "-o", "x.exe", "--licenced"],
                "did you mean `--licensed`",
            ),
        ] {
            let err = parse(&parts).unwrap_err();
            let msg = format!("{err:#}");
            assert!(msg.contains(want), "{parts:?}: {msg}");
            assert!(msg.contains(USAGE), "{parts:?}: {msg}");
        }
        // A flag nowhere near a known option gets no guess.
        let err = parse(&["in.mcr", "-o", "x.exe", "--bogus"]).unwrap_err();
        assert!(!format!("{err:#}").contains("did you mean"), "{err:#}");
        // `--force`/`--help`/`--version` are KNOWN options that take
        // no value: say so instead of calling them unknown.
        for flag in ["--force=true", "--help=x", "--version=x", "-h=x", "-V=x"] {
            let err = parse(&["in.mcr", "-o", "x.exe", flag]).unwrap_err();
            let msg = format!("{err:#}");
            let name = flag.split('=').next().unwrap();
            assert!(
                msg.contains(&format!("`{name}` does not take a value")),
                "{flag}: {msg}"
            );
            assert!(!msg.contains("unknown option"), "{flag}: {msg}");
        }
    }

    /// A dash-leading non-UTF-8 arg is an unknown option, not the
    /// input positional: `--abortkey=<non-utf8>` used to become
    /// the input (extra/missing-argument confusion, or compiling
    /// a same-named file), while the UTF-8 spelling errors. After
    /// `--` it is still a positional path, byte-for-byte.
    #[cfg(unix)]
    #[test]
    fn dash_leading_non_utf8_arg_is_unknown_option_not_input() {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        for bad in [
            OsString::from_vec(b"--abortkey=\xff".to_vec()),
            OsString::from_vec(b"--bogus\xff".to_vec()),
            OsString::from_vec(b"-\xff.mcr".to_vec()),
        ] {
            let err = parse_args_from(
                &[bad, OsString::from("-o"), OsString::from("out.exe")],
                fresh_args(),
            )
            .unwrap_err();
            let msg = format!("{err:#}");
            assert!(msg.contains("unknown option"), "{msg}");
        }
        // The dash-leading `.mcr` form points at the `--` spelling,
        // and that spelling still accepts it as the input.
        let dash_input = OsString::from_vec(b"-\xff.mcr".to_vec());
        let err = parse_args_from(
            &[
                dash_input.clone(),
                OsString::from("-o"),
                OsString::from("out.exe"),
            ],
            fresh_args(),
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("-- -"), "{err:#}");
        let a = args_of(
            parse_args_from(
                &[
                    OsString::from("-o"),
                    OsString::from("out.exe"),
                    OsString::from("--"),
                    dash_input,
                ],
                fresh_args(),
            )
            .unwrap(),
        );
        assert_eq!(a.input.as_os_str().as_bytes(), b"-\xff.mcr");
    }

    /// A dangling symlinked `-o` prompts to create its target —
    /// but when that target's parent directory does not exist (or
    /// is a regular file), the compile can never land there: the
    /// directory chain is never created. The parent check used to
    /// stat only the LINK's parent, which exists, so the user was
    /// asked to confirm creating the target and only then told
    /// the directory was missing. Like every other doomed-compile
    /// check, the resolved target's parent must be validated
    /// before the prompt. A symlink loop is the same class: it
    /// resolves nowhere, so it must fail before the prompt too
    /// instead of after the template read. A dangling link into
    /// an existing directory still prompts and compiles.
    #[cfg(unix)]
    #[test]
    fn dangling_output_link_to_missing_parent_fails_before_prompt() {
        use std::io::Cursor;
        let dir = std::env::temp_dir().join(format!(
            "or_compile_dangle_parent_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let input = dir.join("in.mcr");
        std::fs::write(&input, "DELAY : 1\n").unwrap();
        let runner = dir.join("openrecorder-run");
        let mut template = b"MZ".to_vec();
        template.extend_from_slice(app::RUNNER_TEMPLATE_MARKER);
        std::fs::write(&runner, &template).unwrap();
        let plain_file = dir.join("plain-file");
        std::fs::write(&plain_file, b"x").unwrap();

        // (link target, error fragment) — relative target pins
        // resolution against the link's own directory.
        let cases: [(PathBuf, &str); 3] = [
            (
                PathBuf::from("no-such-dir").join("created.exe"),
                "output directory does not exist",
            ),
            (
                plain_file.join("created.exe"),
                "output parent is not a directory",
            ),
            (PathBuf::from("loop.exe"), "too many levels of symbolic links"),
        ];
        for (idx, (target, want)) in cases.into_iter().enumerate() {
            let link = dir.join(if idx == 2 { "loop.exe" } else { "out.exe" });
            let _ = std::fs::remove_file(&link);
            std::os::unix::fs::symlink(&target, &link).unwrap();
            let mut args = fresh_args();
            args.input = input.clone();
            args.output = Some(link.clone());
            args.runner = Some(runner.clone());
            args.licensed_override = Some(true);
            let mut stdin = Cursor::new(b"y\n".as_slice());
            let mut stderr = Vec::new();
            let err = run_args(args, &mut stdin, &mut stderr).unwrap_err();
            let msg = format!("{err:#}");
            assert!(msg.contains(want), "{target:?}: {msg}");
            assert!(
                stderr.is_empty(),
                "{target:?}: prompted before failing: {}",
                String::from_utf8_lossy(&stderr)
            );
            assert_eq!(stdin.position(), 0, "{target:?}: prompt answer read");
            assert!(
                std::fs::symlink_metadata(&link)
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "{target:?}: link replaced"
            );
        }
        assert!(
            !dir.join("no-such-dir").exists(),
            "directory chain created"
        );

        // A dangling link into an existing directory is not
        // doomed: it still prompts, and accepting creates the
        // target while keeping the link.
        std::fs::create_dir_all(dir.join("elsewhere")).unwrap();
        let target = dir.join("elsewhere").join("created.exe");
        let link = dir.join("good.exe");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let mut args = fresh_args();
        args.input = input;
        args.output = Some(link.clone());
        args.runner = Some(runner);
        args.licensed_override = Some(true);
        let mut stderr = Vec::new();
        run_args(args, &mut Cursor::new(b"y\n".as_slice()), &mut stderr).unwrap();
        assert!(
            String::from_utf8_lossy(&stderr).contains("does not exist yet"),
            "no prompt for a dangling link that can compile"
        );
        assert!(target.exists(), "target not created");
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "link replaced by a regular file"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_runner_template_fails_before_overwrite_prompt() {
        // Every other doomed-compile check (output directory,
        // app binary, hard link, missing parent, same hotkey
        // chord) runs before the overwrite prompt, but the runner
        // template was only read inside `compile_commands` —
        // after the prompt. A typo'd `--runner` therefore asked
        // the user to confirm overwriting the existing output
        // and only then reported the template problem. The
        // prompt must only fire for a compile that can proceed,
        // and the existing output stays untouched either way.
        use std::io::Cursor;
        let dir = std::env::temp_dir().join(format!(
            "or_compile_runner_prompt_{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let input = dir.join("in.mcr");
        std::fs::write(&input, "DELAY : 1\n").unwrap();
        let output = dir.join("out.exe");
        let foreign = dir.join("foreign-runner");
        std::fs::write(&foreign, b"not an executable").unwrap();

        for runner in [dir.join("no-such-runner"), foreign] {
            std::fs::write(&output, b"old").unwrap();
            let mut args = fresh_args();
            args.input = input.clone();
            args.output = Some(output.clone());
            args.runner = Some(runner.clone());
            args.licensed_override = Some(true);
            let mut stderr = Vec::new();
            let err = run_args(args, &mut Cursor::new(b"y\n"), &mut stderr).unwrap_err();
            let msg = format!("{err:#}");
            assert!(msg.contains("runner template"), "{runner:?}: {msg}");
            assert!(
                stderr.is_empty(),
                "{runner:?}: prompted before failing: {}",
                String::from_utf8_lossy(&stderr)
            );
            assert_eq!(std::fs::read(&output).unwrap(), b"old");
        }

        // A valid template still prompts for the existing output:
        // declining leaves it untouched, accepting replaces it.
        let runner = dir.join("openrecorder-run");
        let mut template = b"MZ".to_vec();
        template.extend_from_slice(app::RUNNER_TEMPLATE_MARKER);
        std::fs::write(&runner, &template).unwrap();
        for (answer, replaced) in [(b"n\n".as_slice(), false), (b"y\n".as_slice(), true)] {
            std::fs::write(&output, b"old").unwrap();
            let mut args = fresh_args();
            args.input = input.clone();
            args.output = Some(output.clone());
            args.runner = Some(runner.clone());
            args.licensed_override = Some(true);
            let mut stderr = Vec::new();
            let result = run_args(args, &mut Cursor::new(answer), &mut stderr);
            assert!(
                String::from_utf8_lossy(&stderr).contains("already exists"),
                "no prompt for a valid compile"
            );
            if replaced {
                result.unwrap();
                assert_ne!(std::fs::read(&output).unwrap(), b"old");
            } else {
                assert!(result.is_err());
                assert_eq!(std::fs::read(&output).unwrap(), b"old");
            }
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn oversize_compile_fails_before_overwrite_prompt() {
        // The compiled-exe size guard used to run only inside
        // `compile_commands` — after the overwrite prompt. An
        // oversize compile therefore asked the user to confirm
        // replacing the existing output and only then failed on
        // size. (The existing output was never clobbered: the
        // guard runs before the tmp write and rename.) Like the
        // template check above, the size check must run before
        // the prompt, so the user is only asked about a compile
        // that can proceed. A tiny reader cap stands in for a
        // template + payload over the real ~768 MiB bound.
        use std::io::Cursor;
        let dir =
            std::env::temp_dir().join(format!("or_compile_oversize_prompt_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let input = dir.join("in.mcr");
        std::fs::write(&input, "DELAY : 1\n").unwrap();
        let output = dir.join("out.exe");
        let runner = dir.join("openrecorder-run");
        let mut template = b"MZ".to_vec();
        template.extend_from_slice(app::RUNNER_TEMPLATE_MARKER);
        std::fs::write(&runner, &template).unwrap();

        // Prompted and --force alike: no prompt, the answer is
        // never read, and the existing output stays byte-identical.
        for force in [false, true] {
            std::fs::write(&output, b"old").unwrap();
            let mut args = fresh_args();
            args.input = input.clone();
            args.output = Some(output.clone());
            args.runner = Some(runner.clone());
            args.licensed_override = Some(true);
            args.force = force;
            let mut stdin = Cursor::new(b"y\n".as_slice());
            let mut stderr = Vec::new();
            let err = run_args_with_reader_cap(args, &mut stdin, &mut stderr, 1).unwrap_err();
            let msg = format!("{err:#}");
            assert!(msg.contains("too large"), "force={force}: {msg}");
            assert!(
                stderr.is_empty(),
                "force={force}: prompted before failing: {}",
                String::from_utf8_lossy(&stderr)
            );
            assert_eq!(stdin.position(), 0, "force={force}: prompt answer read");
            assert_eq!(std::fs::read(&output).unwrap(), b"old");
        }

        // The same compile under a cap it fits still prompts for
        // the existing output and replaces it on "y".
        std::fs::write(&output, b"old").unwrap();
        let mut args = fresh_args();
        args.input = input.clone();
        args.output = Some(output.clone());
        args.runner = Some(runner.clone());
        args.licensed_override = Some(true);
        let mut stderr = Vec::new();
        run_args_with_reader_cap(
            args,
            &mut Cursor::new(b"y\n".as_slice()),
            &mut stderr,
            u64::MAX,
        )
        .unwrap();
        assert!(
            String::from_utf8_lossy(&stderr).contains("already exists"),
            "no prompt for a compile that fits"
        );
        assert_ne!(std::fs::read(&output).unwrap(), b"old");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
