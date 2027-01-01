//! `.mcr` file association — implementation of `FileAssociate.CreateAssociation`
//! invoked from `Program.Main` on every
//! first-instance start.
//!
//! C# writes, under `HKCU\Software\Classes`:
//!
//! - `.mcr` default value = `"OpenMacroRecorder"` (prog id)
//! - `OpenMacroRecorder\DefaultIcon` default = `"<exe path>",0`
//! - `OpenMacroRecorder\shell\open\command` default = `"<exe path>" "%1"`
//!
//! The exe path is quoted in both values: the installer writes the
//! quoted form, and this launch-time registration overwrites it on
//! every start, so an unquoted value here would break double-click
//! for install folders containing spaces (e.g. under Program Files)
//! even though the installer had it right.
//!
//! internal design notes E2: Windows gets the identical HKCU writes (interop with
//! an installed specified is one-way but harmless — last writer wins, same
//! as running the specified behaviour). macOS association requires a bundled `.app`
//! (`Info.plist` `CFBundleDocumentTypes` / LaunchServices
//! `LSSetDefaultRoleHandlerForContentType`) and is deferred to the
//! bundling bead — [`register_mcr_association`] is a documented no-op
//! there. Linux writes the freedesktop equivalents instead (APP-1):
//! a shared-mime-info package for `*.mcr`, a `.desktop` entry whose
//! `Exec` opens the file with this exe, and a `mimeapps.list` default
//! handler entry; `update-mime-database` / `update-desktop-database`
//! are run best-effort afterwards (missing helpers are ignored).
//!
//! There is deliberately no unregister counterpart and no settings
//! toggle: registration is unconditional on every first-instance
//! start, so an in-app "remove association" action would be undone
//! by the next launch anyway. A moved or reinstalled binary heals
//! the stale `Exec` on its next launch (the desktop entry is
//! rewritten with the new exe path); only deleting the binary
//! without ever launching a replacement leaves the per-user files
//! behind, which the user removes by deleting the desktop entry /
//! mime package or picking another default in their desktop
//! environment — the same residue the Windows HKCU keys leave.

use std::ffi::OsString;
use std::io;
use std::path::Path;

/// Prog id / display name written as the `.mcr` default value — the specified
/// `"OpenMacroRecorder"` literal.
pub const MCR_PROG_ID: &str = "OpenMacroRecorder";
/// Extension registered by [`register_mcr_association`].
pub const MCR_EXTENSION: &str = ".mcr";

/// `std::env::current_exe()` on Windows can return a verbatim `\\?\`
/// path (long-path installs); `Assembly.GetExecutingAssembly().
/// Location` never does, so the prefix is stripped before the path is
/// formatted into registry values. The verbatim UNC form
/// `\\?\UNC\server\share` maps back to `\\server\share` — stripping
/// only `\\?\` would leave `UNC\server\share`, which Explorer cannot
/// open.
fn registry_exe_path(exe: &Path) -> OsString {
    // The value stays an `OsString` end to end: registry strings
    // are UTF-16 and can carry the exact exe path, including an
    // install folder whose name contains unpaired surrogates
    // (legal on NTFS, not representable in UTF-8). Formatting via
    // `display()` lossy-mangled such a path to U+FFFD, so the
    // association registered a command for a program that does
    // not exist while reporting success — and every launch
    // rewrote the same dead value. `winreg` encodes an
    // `OsString` with `encode_wide`, preserving those units.
    strip_verbatim_prefix(exe.as_os_str())
}

/// Strip a leading verbatim prefix at the native string-unit
/// level (wide units on Windows, bytes on Unix) so the remainder
/// is preserved exactly, whatever it contains.
#[cfg(windows)]
fn strip_verbatim_prefix(exe: &std::ffi::OsStr) -> OsString {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    let wide: Vec<u16> = exe.encode_wide().collect();
    const UNC: &[u16] = &[
        b'\\' as u16,
        b'\\' as u16,
        b'?' as u16,
        b'\\' as u16,
        b'U' as u16,
        b'N' as u16,
        b'C' as u16,
        b'\\' as u16,
    ];
    const VERBATIM: &[u16] = &[b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
    if let Some(rest) = wide.strip_prefix(UNC) {
        let mut out = vec![b'\\' as u16, b'\\' as u16];
        out.extend_from_slice(rest);
        return OsString::from_wide(&out);
    }
    if let Some(rest) = wide.strip_prefix(VERBATIM) {
        return OsString::from_wide(rest);
    }
    exe.to_os_string()
}

#[cfg(unix)]
fn strip_verbatim_prefix(exe: &std::ffi::OsStr) -> OsString {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    let bytes = exe.as_bytes();
    if let Some(rest) = bytes.strip_prefix(b"\\\\?\\UNC\\".as_slice()) {
        let mut out = b"\\\\".to_vec();
        out.extend_from_slice(rest);
        return OsString::from_vec(out);
    }
    if let Some(rest) = bytes.strip_prefix(b"\\\\?\\".as_slice()) {
        return OsString::from_vec(rest.to_vec());
    }
    exe.to_os_string()
}

#[cfg(not(any(windows, unix)))]
fn strip_verbatim_prefix(exe: &std::ffi::OsStr) -> OsString {
    exe.to_os_string()
}

/// `DefaultIcon` value: the quoted exe path followed by the icon
/// index. Quoting keeps install folders containing spaces parseable
/// (and matches what the installer writes before first launch).
pub fn icon_value(exe: &Path) -> OsString {
    let mut value = OsString::from("\"");
    value.push(registry_exe_path(exe));
    value.push("\",0");
    value
}

/// `shell\open\command` value: the quoted exe path followed by the
/// quoted `%1` file argument. The exe path must be quoted — this
/// value is rewritten on every launch, overwriting the installer's
/// quoted command, and an unquoted path containing spaces makes
/// Explorer split it and fail to find the program.
pub fn open_command_value(exe: &Path) -> OsString {
    let mut value = OsString::from("\"");
    value.push(registry_exe_path(exe));
    value.push("\" \"%1\"");
    value
}

/// Register `.mcr` -> `exe`. On Windows this performs the same HKCU writes
/// as `FileAssociate.CreateAssociation`; on Linux it writes the
/// freedesktop files (mime package, `.desktop` entry, `mimeapps.list`
/// default); on macOS it is a no-op (see module docs).
///
/// Errors are returned rather than swallowed so the caller can log them.
/// NOTE: unlike the specified path — where `RegistryKey.SetValue` failures throw
/// into `Program.Main`'s catch-all ExceptionForm — this implementation currently only
/// `eprintln!`s and continues (documented divergence, internal notes BE4).
pub fn register_mcr_association(exe: &Path) -> io::Result<()> {
    register_impl(exe)
}

/// Make a registration path absolute before it is persisted. A
/// relative exe path stored in the registry / `Exec` line resolves
/// against whatever cwd the file manager happens to use on
/// double-click, not the cwd at registration time, so the
/// association silently launches nothing (or the wrong program).
/// An empty path is an error rather than absolutising to the cwd
/// directory itself. Already-absolute paths pass through untouched
/// (verbatim Windows paths included).
#[cfg(any(windows, target_os = "linux"))]
fn absolutize_nonempty(path: &Path) -> io::Result<std::path::PathBuf> {
    if path.as_os_str().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "registration path is empty",
        ));
    }
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    std::path::absolute(path)
}

#[cfg(windows)]
fn register_impl(exe: &Path) -> io::Result<()> {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;

    let exe = &absolutize_nonempty(exe)?;
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let (classes, _) = hkcu.create_subkey("Software\\Classes")?;
    // Write the prog-id's icon and open command before
    // pointing the extension at it: the extension value is
    // the commit point, so a failure part-way leaves the
    // previous association in place instead of an extension
    // resolving to a prog-id with a missing or stale command.
    let (prog, _) = classes.create_subkey(MCR_PROG_ID)?;
    let (icon, _) = prog.create_subkey("DefaultIcon")?;
    icon.set_value("", &icon_value(exe))?;
    let (command, _) = prog.create_subkey("shell\\open\\command")?;
    command.set_value("", &open_command_value(exe))?;
    let (ext, _) = classes.create_subkey(MCR_EXTENSION)?;
    ext.set_value("", &MCR_PROG_ID)?;
    Ok(())
}

/// macOS: association is bundle-deferred (E2) — nothing to write.
#[cfg(target_os = "macos")]
fn register_impl(_exe: &Path) -> io::Result<()> {
    Ok(())
}

// ---------------------------------------------------------------------------
// Linux (freedesktop) — APP-1
// ---------------------------------------------------------------------------

/// MIME type registered for `.mcr` files on Linux. There is no IANA type
/// for OpenMacroRecorder macros; `application/x-*` is the freedesktop convention for
/// unregistered vendor types.
#[cfg(target_os = "linux")]
pub const MCR_MIME_TYPE: &str = "application/x-open-macro-recorder";
/// Desktop-entry file name — same stem as the Windows prog id so the
/// association is recognisable across platforms.
#[cfg(target_os = "linux")]
pub const MCR_DESKTOP_FILE: &str = "OpenMacroRecorder.desktop";
/// Shared-mime-info package file name (under `$XDG_DATA_HOME/mime/packages/`).
#[cfg(target_os = "linux")]
pub const MCR_MIME_PACKAGE_FILE: &str = "open-macro-recorder.xml";

/// Quote one argument for a desktop-entry `Exec` value (freedesktop
/// spec, verified against GLib's keyfile + shell-arg parsers):
/// `%` doubles to `%%` (field-code layer); an argument containing a
/// reserved character is double-quoted, and inside the quotes
/// `"`/`$`/backtick are written `\\"`/`\\$`/`\\`` in the file — the
/// keyfile layer unescapes `\\` to `\`, leaving the `\"`-style escape
/// the Exec layer expects. A bare `\"` in the file is an invalid
/// keyfile escape and makes GLib reject the whole entry. A literal
/// backslash needs FOUR backslashes in the file (the spec's string
/// escape rule applies before the Exec quoting rule): writing two
/// collapsed `\\` in a directory name to `\` and left `\"`
/// unparseable. Newline/tab use the keyfile `\n`/`\t` escapes.
#[cfg(target_os = "linux")]
pub fn desktop_exec_quote(arg: &str) -> String {
    let s = arg.replace('%', "%%");
    // The spec's reserved list, plus `=` and the bracket/brace
    // characters it omits: the spec prohibits `=` in the program
    // path (assignment-style parsers read a leading `name=value`
    // word as an environment assignment, not the program), and
    // `[`/`]`/`{`/`}` are shell pathname/brace expansion — a
    // launcher presenting the `Exec` line to a shell expanded an
    // unquoted `/opt/app[1]/openrecorder` to a sibling
    // `/opt/app1/openrecorder` when one existed, launching the
    // wrong program. Quoting keeps the path one literal program
    // token for shell and non-shell parsers alike.
    const RESERVED: &[char] = &[
        ' ', '\t', '\n', '\r', '"', '\'', '\\', '>', '<', '~', '|', '&', ';', '$', '*', '?', '#',
        '(', ')', '`', '=', '[', ']', '{', '}',
    ];
    // Other C0/DEL control characters (vertical tab, form feed,
    // escape, ...) are not in the spec's reserved list, but some
    // Exec parsers treat them as argument whitespace; quoting keeps
    // the path one argument everywhere. Inside the quotes they stay
    // literal, which GLib's keyfile + shell-arg parsers preserve.
    if !s.contains(RESERVED) && !s.chars().any(|c| c.is_control()) {
        return s;
    }
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\\\""),
            '$' => out.push_str("\\\\$"),
            '`' => out.push_str("\\\\`"),
            '\\' => out.push_str("\\\\\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

/// `Exec` value for the desktop entry: the exe path followed by `%f`
/// (single file argument, freedesktop spec) — like the quoted Windows
/// `open_command_value`, an unquoted Linux `Exec` with spaces
/// would split the path and break the association outright.
/// The desktop entry is UTF-8, so a non-UTF-8 exe path cannot be
/// represented: this returns `None` for one rather than rendering
/// it lossily (U+FFFD) into an `Exec` line for a program that does
/// not exist. [`register_linux_association`] rejects such an exe
/// before writing anything.
#[cfg(target_os = "linux")]
pub fn desktop_exec_value(exe: &Path) -> Option<String> {
    exe.to_str()
        .map(|exe| format!("{} %f", desktop_exec_quote(exe)))
}

/// The recorder app icon (256x256 PNG), embedded in the binary.
/// Registration installs it under the XDG data home (see
/// [`register_linux_association`]) — a shipped binary must not depend
/// on a sibling `app_icon.png` next to the exe, because nothing
/// installs one there and the `.desktop` entry silently fell back to
/// a generic icon.
#[cfg(target_os = "linux")]
pub const EMBEDDED_APP_ICON_PNG: &[u8] =
    include_bytes!("../../../assets/recorder/Icons/app_icon.png");

/// Installed-icon path relative to the XDG data home (hicolor theme
/// layout, matching the embedded PNG's 256x256 size).
#[cfg(target_os = "linux")]
pub const MCR_ICON_REL_PATH: &str = "icons/hicolor/256x256/apps/open-macro-recorder.png";

/// Themed icon name (the stem of [`MCR_ICON_REL_PATH`]). When the
/// data home itself is not valid UTF-8 its absolute icon path
/// cannot be written into the UTF-8 desktop entry, but this name
/// still resolves through the icon theme to the installed file.
#[cfg(target_os = "linux")]
pub const MCR_ICON_NAME: &str = "open-macro-recorder";

/// Escape a plain desktop-entry string value (keyfile layer only):
/// backslash doubles, newline/tab/CR use `\n`/`\t`/`\r`, and
/// leading/trailing spaces use `\s` so they survive value trimming.
/// Without this a backslash in the value is an invalid keyfile
/// escape (GLib rejects it) and a newline splits the entry,
/// injecting extra keys.
#[cfg(target_os = "linux")]
fn desktop_string_escape(value: &str) -> String {
    let chars: Vec<char> = value.chars().collect();
    let mut out = String::with_capacity(value.len());
    for (i, c) in chars.iter().enumerate() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ' ' if chars[..i].iter().all(|p| *p == ' ')
                || chars[i + 1..].iter().all(|p| *p == ' ') =>
            {
                out.push_str("\\s")
            }
            _ => out.push(*c),
        }
    }
    out
}

/// Full text of the `.desktop` entry, or `None` when `exe` is not
/// valid UTF-8 and so cannot be carried exactly by the UTF-8
/// entry (see [`desktop_exec_value`]). `Icon` points at the
/// installed embedded icon when registration wrote one; `None`
/// (the icon write failed) omits the key and the desktop falls
/// back to a generic icon rather than a dangling path. A
/// non-UTF-8 icon path is likewise omitted — the entry is UTF-8
/// and a lossy path would point nowhere; registration passes
/// [`MCR_ICON_NAME`] instead when the installed icon's own path
/// is the non-UTF-8 one.
#[cfg(target_os = "linux")]
pub fn desktop_entry_text(exe: &Path, icon: Option<&Path>) -> Option<String> {
    let mut text = String::from(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=OpenMacroRecorder\n\
         Comment=Play OpenMacroRecorder macros (.mcr)\n",
    );
    text.push_str(&format!("Exec={}\n", desktop_exec_value(exe)?));
    if let Some(icon) = icon.and_then(|p| p.to_str()) {
        text.push_str(&format!("Icon={}\n", desktop_string_escape(icon)));
    }
    text.push_str(&format!("MimeType={MCR_MIME_TYPE};\n"));
    text.push_str("Categories=Utility;\nTerminal=false\nStartupNotify=false\n");
    Some(text)
}

/// Whether a desktop-entry key is a plausible one the desktop
/// reads: an ASCII alphanumeric/`-` base with an optional
/// `[locale]` suffix. Anything else configures nothing, so a
/// preservation pass drops it rather than carrying it.
#[cfg(target_os = "linux")]
fn desktop_key_plausible(key: &str) -> bool {
    let (base, locale) = match key.split_once('[') {
        Some((base, rest)) => match rest.strip_suffix(']') {
            Some(locale) => (base, Some(locale)),
            None => return false,
        },
        None => (key, None),
    };
    !base.is_empty()
        && base.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        && locale.is_none_or(|locale| {
            !locale.is_empty()
                && locale
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '@' | '-'))
        })
}

/// Whether a raw desktop-entry value can be carried verbatim
/// into a rewritten entry: no control characters (a raw one
/// would corrupt the line structure) and only valid keyfile
/// escapes. An invalid escape makes the desktop reject the
/// whole entry, so carrying such a value would keep the
/// rewritten entry rejected; the key is dropped instead,
/// which loses nothing the desktop could ever have read.
#[cfg(target_os = "linux")]
fn desktop_value_carryable(value: &str) -> bool {
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some('\\' | 'n' | 't' | 'r' | 's' | ';') => {}
                _ => return false,
            },
            c if c.is_control() && c != '\t' => return false,
            _ => {}
        }
    }
    true
}

/// Insert `(key, value)` keeping last-key-wins semantics: an
/// earlier occurrence of the same key is removed, so the
/// rewritten entry never carries a duplicate key and the
/// value kept is the one the desktop would have used.
#[cfg(target_os = "linux")]
fn push_last_desktop_key(keys: &mut Vec<(String, String)>, key: String, value: String) {
    keys.retain(|(k, _)| *k != key);
    keys.push((key, value));
}

/// User configuration read back from an existing desktop
/// entry for [`desktop_entry_text_merged`]: comment lines,
/// `[Desktop Entry]` keys, extra MIME types and other groups
/// (`[Desktop Action ...]` above all), all verbatim with
/// last-key-wins.
#[cfg(target_os = "linux")]
#[derive(Default)]
struct PreservedDesktopEntry {
    preamble_comments: Vec<String>,
    entry_comments: Vec<String>,
    user_keys: Vec<(String, String)>,
    extra_mime_types: Vec<String>,
    extra_groups: Vec<(String, Vec<(String, String)>, Vec<String>)>,
}

/// Read the user configuration out of an existing desktop
/// entry, or `None` when it carries more than the caps below
/// (the caller then leaves the entry untouched and reports
/// the failure rather than splicing an unbounded file into
/// every launch's rewrite — or wiping the customisation a
/// canonical fallback would lose).
///
/// Registration runs on every launch, and this entry is
/// exactly the file Linux menu editors customise in place —
/// hiding it from menus (`NoDisplay`), renaming it, a custom
/// icon/categories, desktop actions, notes — so rewriting
/// the canonical text wholesale wiped all of that on the
/// next launch, the same loss the `mimeapps.list` merge,
/// the crontab block filter and the launchd plist rewrite
/// already avoid for their shared files. Carried verbatim:
/// every `[Desktop Entry]` key the rewrite does not own
/// (custom/localised `Name`/`Comment`, `Icon`, `Categories`,
/// `Terminal`, `StartupNotify`, `NoDisplay`, `OnlyShowIn`,
/// `Actions`, `Keywords`, `X-...`, ...), extra MIME types
/// the user associated with the entry, other groups, and
/// `#` comment lines. Never carried, because the rewrite
/// owns them or they would defeat it: `Type`/`Exec`
/// (rewritten, so a moved binary heals), `Hidden` (the
/// entry is re-registered unconditionally, like a deleted
/// entry being recreated), `DBusActivatable` (activation
/// would bypass the healed `Exec` entirely) and `TryExec`
/// (a guard naming the old binary's path would make the
/// desktop ignore the healed entry). Canonical-identical
/// presentation values are not carried either — the rewrite
/// re-emits them, refreshed (notably our own installed
/// `Icon` path). Lines the desktop cannot read (implausible
/// key, invalid escape, no `=`) configure nothing and are
/// dropped; blank lines and key order are formatting.
#[cfg(target_os = "linux")]
fn preserve_desktop_entry(
    existing: &str,
    canonical_icon: Option<&str>,
) -> Option<PreservedDesktopEntry> {
    // Caps bound what a rewrite splices in at startup;
    // exceeding one is the cannot-carry-faithfully `None`,
    // never a silent partial drop.
    const MAX_USER_KEYS: usize = 256;
    const MAX_COMMENT_LINES: usize = 256;
    const MAX_EXTRA_GROUPS: usize = 64;
    const MAX_KEY_LEN: usize = 128;
    const MAX_VALUE_LEN: usize = 4096;
    const MAX_CARRIED_BYTES: usize = 64 * 1024;
    /// Known boolean keys: a value that is neither `true` nor
    /// `false` (GLib also accepts `1`/`0`) is not a setting
    /// the desktop can read.
    const BOOLEAN_KEYS: &[&str] = &[
        "Terminal",
        "StartupNotify",
        "NoDisplay",
        "PrefersNonDefaultGPU",
        "SingleMainWindow",
        "X-KDE-SubstituteUID",
    ];
    let mut preserved = PreservedDesktopEntry::default();
    let mut carried_bytes = 0usize;
    let mut comment_line_count = 0usize;
    // Current group: `None` before the first header / inside
    // a group whose header cannot be carried, `Some(None)`
    // for `[Desktop Entry]` (a repeated header merges, like
    // the keyfile parser), `Some(Some(index))` into
    // `extra_groups`.
    let mut group: Option<Option<usize>> = None;
    for raw_line in existing.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('#') {
            if raw_line.len() > MAX_VALUE_LEN
                || raw_line.chars().any(|c| c.is_control() && c != '\t')
                || comment_line_count >= MAX_COMMENT_LINES
            {
                return None;
            }
            comment_line_count += 1;
            carried_bytes += raw_line.len() + 1;
            if carried_bytes > MAX_CARRIED_BYTES {
                return None;
            }
            match group {
                Some(None) => preserved.entry_comments.push(raw_line.to_string()),
                Some(Some(index)) => preserved.extra_groups[index].2.push(raw_line.to_string()),
                // Before the first header, or inside a group
                // whose header cannot be carried: the preamble
                // keeps the note without inventing a group.
                None => preserved.preamble_comments.push(raw_line.to_string()),
            }
            continue;
        }
        if line.starts_with('[') {
            // No trimming inside the brackets: spaces are part
            // of the group name, so `[ Desktop Entry ]` is a
            // different, inert group the desktop does not read
            // as this entry; carrying it verbatim keeps it
            // exactly as inert as it was found.
            let name = line
                .strip_prefix('[')
                .and_then(|rest| rest.strip_suffix(']'))
                .filter(|name| {
                    !name.is_empty()
                        && name.len() <= MAX_KEY_LEN
                        && !name
                            .chars()
                            .any(|c| c.is_control() || matches!(c, '[' | ']'))
                });
            let Some(name) = name else {
                group = None;
                continue;
            };
            if name == "Desktop Entry" {
                group = Some(None);
                continue;
            }
            group = Some(Some(
                match preserved
                    .extra_groups
                    .iter()
                    .position(|(existing, _, _)| existing == name)
                {
                    Some(index) => index,
                    None => {
                        if preserved.extra_groups.len() >= MAX_EXTRA_GROUPS {
                            return None;
                        }
                        carried_bytes += name.len();
                        if carried_bytes > MAX_CARRIED_BYTES {
                            return None;
                        }
                        preserved
                            .extra_groups
                            .push((name.to_string(), Vec::new(), Vec::new()));
                        preserved.extra_groups.len() - 1
                    }
                },
            ));
            continue;
        }
        let Some(group) = group else { continue };
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let (key, value) = (key.trim(), value.trim());
        if key.len() > MAX_KEY_LEN || value.len() > MAX_VALUE_LEN {
            return None;
        }
        if !desktop_key_plausible(key) {
            continue;
        }
        if !desktop_value_carryable(value) {
            // Last key wins even when the last occurrence is
            // malformed: drop any earlier carried occurrence,
            // or the rewrite would resurrect a value the user
            // superseded.
            match group {
                None => preserved.user_keys.retain(|(k, _)| k != key),
                Some(index) => preserved.extra_groups[index].1.retain(|(k, _)| k != key),
            }
            continue;
        }
        if group.is_none() {
            // Last key wins even when the last occurrence is a
            // form that is not carried (canonical name, empty
            // localised string, ...): drop any earlier carried
            // occurrence first.
            preserved.user_keys.retain(|(k, _)| k != key);
            let base = key.split('[').next().unwrap_or(key);
            match key {
                "Type" | "Exec" | "Hidden" | "DBusActivatable" | "TryExec" => continue,
                "MimeType" => {
                    // Extra types the user associated with this
                    // entry survive alongside ours; implausible
                    // tokens configure nothing and are dropped.
                    preserved.extra_mime_types = value
                        .split(';')
                        .map(str::trim)
                        .filter(|token| {
                            !token.is_empty()
                                && *token != MCR_MIME_TYPE
                                && token.contains('/')
                                && token.chars().all(|c| {
                                    c.is_ascii_alphanumeric()
                                        || matches!(
                                            c,
                                            '!' | '#'
                                                | '$'
                                                | '&'
                                                | '^'
                                                | '_'
                                                | '.'
                                                | '+'
                                                | '-'
                                                | '*'
                                                | '/'
                                        )
                                })
                        })
                        .fold(Vec::new(), |mut types: Vec<String>, token| {
                            if !types.iter().any(|t| t == token) {
                                types.push(token.to_string());
                            }
                            types
                        });
                    continue;
                }
                "Name" if value == "OpenMacroRecorder" => continue,
                "Comment" if value == "Play OpenMacroRecorder macros (.mcr)" => continue,
                "Categories" if value == "Utility;" || value == "Utility" => continue,
                "Terminal" | "StartupNotify"
                    if value.eq_ignore_ascii_case("false") || value == "0" =>
                {
                    continue;
                }
                "Icon"
                    if Some(value) == canonical_icon
                        || value == MCR_ICON_NAME
                        || value.ends_with(MCR_ICON_REL_PATH) =>
                {
                    continue;
                }
                _ => {}
            }
            if value.is_empty() && matches!(base, "Name" | "Comment" | "GenericName" | "Icon") {
                continue;
            }
            if BOOLEAN_KEYS.contains(&base)
                && !value.eq_ignore_ascii_case("true")
                && !value.eq_ignore_ascii_case("false")
                && value != "1"
                && value != "0"
            {
                continue;
            }
            if preserved.user_keys.len() >= MAX_USER_KEYS {
                return None;
            }
            carried_bytes += key.len() + value.len();
            if carried_bytes > MAX_CARRIED_BYTES {
                return None;
            }
            push_last_desktop_key(&mut preserved.user_keys, key.to_string(), value.to_string());
        } else if let Some(index) = group {
            let keys = &mut preserved.extra_groups[index].1;
            if keys.len() >= MAX_USER_KEYS && !keys.iter().any(|(k, _)| k == key) {
                return None;
            }
            carried_bytes += key.len() + value.len();
            if carried_bytes > MAX_CARRIED_BYTES {
                return None;
            }
            push_last_desktop_key(keys, key.to_string(), value.to_string());
        }
    }
    Some(preserved)
}

/// [`desktop_entry_text`] merged over an existing entry: the
/// canonical registration (`Type`/`Exec`/`MimeType`, plus
/// presentation defaults the user has not customised) with
/// the user's own keys/groups/comments preserved (see
/// [`preserve_desktop_entry`]). Merging is idempotent — the
/// merged text merges to itself — so re-registering an
/// already-correct customised entry rewrites nothing. An
/// existing entry that cannot be carried within the
/// preservation caps is an `Err`, not a canonical fallback:
/// falling back silently wiped every customisation in a
/// readable entry that merely exceeded a cap, the same loss
/// [`read_existing_desktop_entry`] refuses for an oversize or
/// unreadable one. The caller leaves such an entry
/// byte-for-byte as found and reports the error; only a
/// missing entry (`existing` is `None`) gets the canonical
/// text. The inner `None` is [`desktop_entry_text`]'s
/// non-UTF-8-`exe` case.
#[cfg(target_os = "linux")]
fn desktop_entry_text_merged(
    exe: &Path,
    icon: Option<&Path>,
    existing: Option<&str>,
) -> io::Result<Option<String>> {
    let canonical_icon = icon.and_then(|p| p.to_str()).map(desktop_string_escape);
    let Some(existing) = existing else {
        return Ok(desktop_entry_text(exe, icon));
    };
    let Some(preserved) = preserve_desktop_entry(existing, canonical_icon.as_deref()) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "existing desktop entry exceeds the preservation limits; \
             refusing to overwrite it",
        ));
    };
    // A preserved user key wins over the canonical value for
    // the same key: emitting both would duplicate the key,
    // and emitting only the canonical one is the loss this
    // preservation exists to prevent.
    let user_has = |key: &str| preserved.user_keys.iter().any(|(k, _)| k == key);
    let mut text = String::new();
    for comment in &preserved.preamble_comments {
        text.push_str(comment);
        text.push('\n');
    }
    text.push_str("[Desktop Entry]\n");
    for comment in &preserved.entry_comments {
        text.push_str(comment);
        text.push('\n');
    }
    text.push_str("Type=Application\n");
    if !user_has("Name") {
        text.push_str("Name=OpenMacroRecorder\n");
    }
    if !user_has("Comment") {
        text.push_str("Comment=Play OpenMacroRecorder macros (.mcr)\n");
    }
    let Some(exec) = desktop_exec_value(exe) else {
        return Ok(None);
    };
    text.push_str(&format!("Exec={exec}\n"));
    if !user_has("Icon") {
        if let Some(icon) = &canonical_icon {
            text.push_str(&format!("Icon={icon}\n"));
        }
    }
    text.push_str(&format!("MimeType={MCR_MIME_TYPE};"));
    for extra in &preserved.extra_mime_types {
        text.push_str(extra);
        text.push(';');
    }
    text.push('\n');
    if !user_has("Categories") {
        text.push_str("Categories=Utility;\n");
    }
    if !user_has("Terminal") {
        text.push_str("Terminal=false\n");
    }
    if !user_has("StartupNotify") {
        text.push_str("StartupNotify=false\n");
    }
    for (key, value) in &preserved.user_keys {
        text.push_str(&format!("{key}={value}\n"));
    }
    // Extra groups last: everything above belongs to
    // `[Desktop Entry]`, and a group header would end it.
    for (group, keys, comments) in &preserved.extra_groups {
        text.push_str(&format!("[{group}]\n"));
        for comment in comments {
            text.push_str(comment);
            text.push('\n');
        }
        for (key, value) in keys {
            text.push_str(&format!("{key}={value}\n"));
        }
    }
    Ok(Some(text))
}

/// The existing desktop entry's text for preservation, when
/// there is a plausibly-sized regular file to read. A missing
/// entry yields `Ok(None)` (registration writes the canonical
/// entry) and a non-regular one also yields `Ok(None)`, so the
/// atomic writer still refuses it exactly as before. An entry
/// that exists as a regular file but is oversize or unreadable
/// is an `Err` instead: it is the file menu editors customise
/// in place, and merging from nothing there silently wiped
/// every customisation in it on the next launch — the same
/// loss [`read_mimeapps`] refuses for the shared defaults
/// file. The caller leaves such an entry untouched and
/// reports the error.
#[cfg(target_os = "linux")]
fn read_existing_desktop_entry(path: &Path) -> io::Result<Option<String>> {
    const MAX_DESKTOP_ENTRY_BYTES: u64 = 256 * 1024;
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if !metadata.is_file() {
        return Ok(None);
    }
    if metadata.len() > MAX_DESKTOP_ENTRY_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "existing desktop entry {} is {} bytes, over the \
                 {MAX_DESKTOP_ENTRY_BYTES}-byte preservation limit; \
                 refusing to overwrite it",
                crate::bounded_path_line(path),
                metadata.len()
            ),
        ));
    }
    match openrecorder_engine::read_store_text(path) {
        Ok(text) => Ok(Some(text)),
        // Deleted between the metadata check and the read: the
        // canonical entry simply recreates it.
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Full text of the shared-mime-info package declaring `*.mcr`.
#[cfg(target_os = "linux")]
pub fn mime_package_text() -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <mime-info xmlns=\"http://www.freedesktop.org/standards/shared-mime-info\">\n\
         \x20 <mime-type type=\"{MCR_MIME_TYPE}\">\n\
         \x20   <comment>OpenMacroRecorder macro</comment>\n\
         \x20   <glob pattern=\"*.mcr\"/>\n\
         \x20 </mime-type>\n\
         </mime-info>\n"
    )
}

/// Whether a `mimeapps.list` key is one GKeyFile accepts. A key
/// containing `[`/`]` is rejected ("Invalid key name") unless it is
/// a localised key (`name[locale]`, locale drawn from
/// `[A-Za-z0-9_@.-]` — a space or slash in it is rejected too),
/// and an empty key is rejected; either makes GKeyFile refuse the
/// WHOLE file (see [`merge_mimeapps`]).
#[cfg(target_os = "linux")]
fn mimeapps_key_valid(key: &str) -> bool {
    if key.is_empty() {
        return false;
    }
    match key.find('[') {
        None => !key.contains(']'),
        Some(i) => {
            i > 0
                && !key[..i].contains(']')
                && key.ends_with(']')
                && key[i + 1..key.len() - 1]
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'@' | b'.' | b'-'))
                && i + 1 < key.len() - 1
        }
    }
}

/// Merge the default-handler line for our MIME type into a `mimeapps.list`
/// body: replace a stale value for the type, insert it into an existing
/// `[Default Applications]` section, or append a new section. Every other
/// VALID line is preserved byte-for-byte (other apps' defaults are
/// untouched), and running this twice is a no-op.
///
/// Consistency fixes beyond the plain replace:
/// - EVERY occurrence of our key in EVERY `[Default Applications]`
///   section is replaced. GKeyFile (what GIO parses mimeapps.list with)
///   merges duplicate groups/keys last-wins, so replacing only the
///   first occurrence left a later stale entry silently overriding the
///   registration on every launch.
/// - Our desktop id is removed from `[Removed Associations]` for our
///   type: an explicit-removal entry vetoes the default written here,
///   so registering while leaving it made double-click open something
///   else (or nothing) despite the fresh `[Default Applications]` line.
///   Registration already re-asserts the default on every launch, so
///   keeping the removal would only leave the file self-contradictory.
/// - Lines GKeyFile rejects are dropped instead of preserved. One
///   garbage line, a key before the first group, an empty/invalid
///   key, a malformed group header, a BOM, CR-only line endings,
///   or blank/comment/group lines padded with whitespace GKeyFile
///   does not skip (NBSP, vertical tab, ...) make GKeyFile refuse
///   the WHOLE file, so GIO ignored every
///   default in it — including the fresh line written here, on
///   every launch, while registration reported success. Those
///   lines were already having no effect; dropping them lets the
///   remaining valid defaults (ours and other apps') take effect
///   again. Keys under a malformed group header are dropped too:
///   their intended section is unknown, and keeping them would
///   silently reinterpret them under the previous section.
#[cfg(target_os = "linux")]
pub fn merge_mimeapps(existing: &str) -> String {
    let line = format!("{MCR_MIME_TYPE}={MCR_DESKTOP_FILE}");
    // Normalise the encodings GKeyFile refuses wholesale: a BOM
    // (even mid-file, before a group) and CR / CRLF line endings.
    let normalized = existing.replace("\r\n", "\n").replace('\r', "\n");
    let mut out: Vec<String> = Vec::new();
    let mut section = "";
    let mut inserted = false;
    let mut section_found = false;
    let mut seen_group = false;
    let mut in_invalid_group = false;
    for raw0 in normalized.lines() {
        let raw = raw0.trim_start_matches('\u{feff}');
        // Classify with the whitespace GKeyFile actually skips
        // (space/tab/form-feed), NOT Rust's Unicode `trim`: a
        // blank/comment/group line padded with NBSP, em-space,
        // U+2028 or vertical tab looks blank/comment/group after
        // `trim` and used to be preserved verbatim, and GKeyFile
        // then refused the whole file over it.
        let trimmed = raw.trim_matches([' ', '\t', '\u{c}']);
        if trimmed.is_empty() || trimmed.starts_with('#') {
            out.push(raw.to_string());
            continue;
        }
        // A line that only looks like a group header after
        // trimming whitespace GKeyFile does not skip (NBSP
        // padding, a form-feed after the `]`, ...) is a malformed
        // header below, not a key line to preserve.
        if trimmed.starts_with('[') || raw.trim().starts_with('[') {
            // Leading space/tab/form-feed is skipped by GKeyFile;
            // only space/tab may follow the `]`. A group name
            // containing an ASCII control (tab included) or a
            // bracket is invalid there too.
            let group_line = raw
                .trim_start_matches([' ', '\t', '\u{c}'])
                .trim_end_matches([' ', '\t']);
            let inner = group_line
                .strip_prefix('[')
                .and_then(|t| t.strip_suffix(']'))
                .filter(|inner| {
                    !inner.is_empty()
                        && !inner.contains(['[', ']'])
                        && !inner.chars().any(|c| c.is_ascii_control())
                });
            if let Some(inner) = inner {
                seen_group = true;
                in_invalid_group = false;
                section = match inner {
                    "Default Applications" => {
                        section_found = true;
                        "default"
                    }
                    "Removed Associations" => "removed",
                    _ => "",
                };
                out.push(raw.to_string());
                continue;
            }
            // `[foo]=bar` is an invalid KEY line (the `=` follows a
            // `]`): drop just it. Anything else starting with `[`
            // is a malformed group header: drop it and the keys
            // under it, whose section is unknowable.
            let eq_after_bracket = match (trimmed.find(']'), trimmed.find('=')) {
                (Some(bracket), Some(eq)) => eq > bracket,
                _ => false,
            };
            if !eq_after_bracket {
                in_invalid_group = true;
                section = "";
            }
            continue;
        }
        let Some((key, value)) = trimmed.split_once('=') else {
            // Not a key-value pair, group or comment: GKeyFile
            // rejects the whole file over this line.
            continue;
        };
        let key = key.trim();
        if !seen_group || in_invalid_group || !mimeapps_key_valid(key) {
            continue;
        }
        if key == MCR_MIME_TYPE {
            if section == "default" {
                // Replace the first occurrence, drop later
                // duplicates so exactly one entry remains.
                if !inserted {
                    out.push(line.clone());
                    inserted = true;
                }
                continue;
            }
            if section == "removed" && value.split(';').any(|id| id.trim() == MCR_DESKTOP_FILE) {
                // Drop only our id from the `;`-separated list;
                // other apps' removals stay. An emptied list drops
                // the whole line. Lines without our id pass through
                // byte-for-byte below.
                let kept: Vec<&str> = value
                    .split(';')
                    .map(str::trim)
                    .filter(|id| !id.is_empty() && *id != MCR_DESKTOP_FILE)
                    .collect();
                if !kept.is_empty() {
                    out.push(format!("{MCR_MIME_TYPE}={};", kept.join(";")));
                }
                continue;
            }
        }
        out.push(raw.to_string());
    }
    if !inserted {
        if section_found {
            // Insert right after the section header so the entry lives
            // inside the section even when the file has later sections.
            let pos = out
                .iter()
                .position(|l| l.trim() == "[Default Applications]")
                .map(|i| i + 1)
                .unwrap_or(out.len());
            out.insert(pos, line);
        } else {
            if !out.is_empty() && !out.last().map(|l| l.is_empty()).unwrap_or(false) {
                out.push(String::new());
            }
            out.push("[Default Applications]".to_string());
            out.push(line);
        }
    }
    let mut joined = out.join("\n");
    joined.push('\n');
    joined
}

/// XDG base directory: `$XDG_DATA_HOME` / `$XDG_CONFIG_HOME` when set and
/// absolute, else `$HOME/.local/share` / `$HOME/.config` per the
/// basedir spec. `HOME` unset is an error — there is nowhere to write.
#[cfg(target_os = "linux")]
fn xdg_home(env_var: &str, default_suffix: &str) -> io::Result<std::path::PathBuf> {
    xdg_home_from(
        std::env::var_os(env_var).as_deref(),
        std::env::var_os("HOME").as_deref(),
        default_suffix,
    )
}

/// Pure core of [`xdg_home`]. An empty or RELATIVE `HOME` counts as
/// unset: joining the suffix onto `""` or `home/u` yields a relative
/// path, so registration used to write `.local/share/...` +
/// `.config/mimeapps.list` under whatever cwd the app was launched
/// from instead of the user's real XDG dirs.
#[cfg(target_os = "linux")]
fn xdg_home_from(
    xdg: Option<&std::ffi::OsStr>,
    home: Option<&std::ffi::OsStr>,
    default_suffix: &str,
) -> io::Result<std::path::PathBuf> {
    if let Some(v) = xdg {
        let p = std::path::PathBuf::from(v);
        if p.is_absolute() {
            return Ok(p);
        }
    }
    let home = home
        .filter(|h| !h.is_empty() && Path::new(h).is_absolute())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "HOME is not set to an absolute path; cannot locate XDG dirs",
            )
        })?;
    Ok(std::path::PathBuf::from(home).join(default_suffix))
}

/// Atomic replace, skipped when the file already holds exactly
/// these bytes. Registration runs on every launch: rewriting
/// identical files churned inode/mtime (waking every watcher and
/// sync tool on the shared `mimeapps.list`) and, worse, FAILED on
/// a read-only-but-already-correct file — an association that was
/// working logged an error on every start. A same-size regular
/// file is read back for the comparison; anything else (missing,
/// different size, non-regular, unreadable) falls through to the
/// atomic write, which reports the real error.
///
/// The comparison must not trust the path check: the file can be
/// swapped between it and the read (a sync tool or cleanup
/// racing startup), and a plain `fs::read` then blocking-opens a
/// swapped-in FIFO — parking registration before the first
/// window until a writer appears — or streams a swapped-in
/// device / grown file into memory without bound. So the open
/// itself is non-blocking, the OPENED fd is judged regular and
/// exactly the expected size before any byte is read, and the
/// read is bounded to one byte past the expected length (the
/// extra byte is what catches growth after the fd check). A
/// symlink to a regular file still qualifies, as before; a
/// non-regular replacement falls through to the atomic writer,
/// which refuses it exactly as it refuses one that was already
/// there. (`write_if_changed` is Linux-only, so there is no
/// non-unix variant to keep in step; the flag value is declared
/// directly, as elsewhere in this crate, which has no libc
/// dependency.)
#[cfg(target_os = "linux")]
fn write_if_changed(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_if_changed_with(path, bytes, &mut || {})
}

/// [`write_if_changed`] with a seam invoked between the
/// same-size regular-file check and the comparison open, so
/// tests can swap the file at exactly that point.
#[cfg(target_os = "linux")]
fn write_if_changed_with(
    path: &Path,
    bytes: &[u8],
    before_compare_read: &mut dyn FnMut(),
) -> io::Result<()> {
    use std::io::Read as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    // Linux `O_NONBLOCK`: generic value, with the mips and
    // sparc exceptions (same table libc uses).
    #[cfg(any(target_arch = "mips", target_arch = "mips64"))]
    const O_NONBLOCK: i32 = 0o200;
    #[cfg(any(target_arch = "sparc", target_arch = "sparc64"))]
    const O_NONBLOCK: i32 = 0x4000;
    #[cfg(not(any(
        target_arch = "mips",
        target_arch = "mips64",
        target_arch = "sparc",
        target_arch = "sparc64"
    )))]
    const O_NONBLOCK: i32 = 0o4000;
    if let Ok(md) = std::fs::metadata(path) {
        if md.is_file() && md.len() == bytes.len() as u64 {
            before_compare_read();
            let opened = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(O_NONBLOCK)
                .open(path);
            if let Ok(file) = opened {
                let judged = file
                    .metadata()
                    .is_ok_and(|md| md.is_file() && md.len() == bytes.len() as u64);
                if judged {
                    let mut existing = Vec::new();
                    let bound = (bytes.len() as u64).saturating_add(1);
                    if file.take(bound).read_to_end(&mut existing).is_ok() && existing == bytes {
                        return Ok(());
                    }
                }
            }
        }
    }
    openrecorder_engine::write_file_atomic(path, bytes)
}

/// Read `mimeapps.list` for merging: a missing file is an empty
/// body, every other failure is an error — merging from empty and
/// replacing the shared file would wipe every other app's
/// defaults.
#[cfg(target_os = "linux")]
fn read_mimeapps(path: &Path) -> io::Result<String> {
    match openrecorder_engine::read_store_text(path) {
        Ok(text) => Ok(text),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e),
    }
}

/// How long registration waits for another of this app's
/// processes to finish its `mimeapps.list` commit before
/// proceeding without the lock (see [`acquire_mimeapps_lock`]).
/// The commit itself is a re-read, a merge and one atomic
/// replace, so a healthy holder releases in well under this;
/// the bound only caps the startup delay when a holder is
/// stopped or wedged on a hung filesystem.
#[cfg(target_os = "linux")]
const MIMEAPPS_LOCK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Advisory lock serialising this app's own `mimeapps.list`
/// read-modify-write, held for the commit in
/// [`write_mimeapps_merged`]. The lock is an exclusive `flock`
/// on the directory containing the file, not on the file or a
/// sibling lockfile: the atomic replace swaps the file's inode
/// on every commit (a flock on the old inode excludes nobody
/// who opens the new one), a lockfile would sit in the user's
/// config directory forever for sync tools and dotfiles repos
/// to trip over, and the directory is already there, keeps its
/// inode across commits, and can be flocked through a read-only
/// fd when the directory or the file itself is read-only. A
/// symlinked config directory still contends correctly (the
/// flock is on the resolved directory inode). Closing the fd
/// releases the lock, so a crash mid-commit cannot leave a
/// stale lock behind.
///
/// Only this app's processes take the lock — desktop settings
/// tools, GIO and sync clients do not, so their edits are still
/// guarded only by the re-read check in the commit loop, and
/// the re-read-to-rename gap remains open to them. What the
/// lock closes is the same gap between two of this app's own
/// processes (recorder and launcher registering at once), where
/// the later rename could otherwise land a merge computed from
/// a snapshot taken before the earlier commit.
///
/// Never fails: if the lock cannot be taken — parent missing
/// or not a directory, a filesystem without `flock`, or the
/// holder outlasting `timeout` — registration proceeds
/// unlocked at the pre-lock race exposure rather than not
/// registering at all. The wait is bounded polling, so a
/// wedged holder delays startup by at most `timeout`.
#[cfg(target_os = "linux")]
fn acquire_mimeapps_lock(path: &Path, timeout: std::time::Duration) -> Option<std::fs::File> {
    use std::os::unix::fs::MetadataExt;
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let deadline = std::time::Instant::now() + timeout;
    // Bounded retries for the directory being replaced under
    // us (below); contention waits on the deadline instead.
    for _ in 0..4 {
        let dir = crate::open_directory_without_blocking(parent).ok()?;
        if !dir.metadata().ok()?.is_dir() {
            return None;
        }
        loop {
            match dir.try_lock() {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) => {
                    if std::time::Instant::now() >= deadline {
                        return None;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(std::fs::TryLockError::Error(_)) => return None,
            }
        }
        // The flock must sit on the directory `parent` still
        // names: if it was unlinked and recreated between open
        // and flock (config cleaner, sync tool), this lock is
        // on an orphaned inode the next process will not
        // contend on. Drop it and retry on the current one.
        let current = std::fs::metadata(parent).ok()?;
        let locked = dir.metadata().ok()?;
        if locked.dev() == current.dev() && locked.ino() == current.ino() {
            return Some(dir);
        }
    }
    None
}

/// Merge our default into `mimeapps.list` without clobbering a
/// concurrent edit. The file is shared (every app's defaults, plus
/// settings tools and sync clients writing it at any time), and
/// registration reads it before writing the mime package / icon /
/// desktop entry, so merging that early snapshot at the end used
/// to silently drop whatever another process had written in
/// between. The commit therefore runs under the advisory lock
/// in [`acquire_mimeapps_lock`], which serialises this app's
/// own processes, and re-reads immediately before committing:
/// if the content changed since the snapshot the merge is based
/// on, re-merge from the fresh content and check again, a
/// bounded number of times. A file that keeps changing under us
/// is left exactly as its last writer wrote it and reported as
/// an error (the caller logs it; the next launch retries)
/// rather than overwritten from a stale snapshot. Writers that
/// do not take the lock (desktop/GIO/sync) can still land an
/// edit in the re-read-to-rename gap; the re-read check only
/// narrows that window for them. Unchanged content still goes
/// through [`write_if_changed`], so an already-correct file
/// keeps its inode/mtime and a read-only-but-correct file still
/// succeeds.
#[cfg(target_os = "linux")]
fn write_mimeapps_merged(path: &Path, existing: String) -> io::Result<()> {
    write_mimeapps_merged_with(path, existing, &mut || {})
}

/// [`write_mimeapps_merged`] with a seam invoked between computing
/// each merged body and the re-read that guards its commit, so
/// tests can land a concurrent edit at exactly that point.
#[cfg(target_os = "linux")]
fn write_mimeapps_merged_with(
    path: &Path,
    existing: String,
    before_commit: &mut dyn FnMut(),
) -> io::Result<()> {
    write_mimeapps_merged_with_timeout(path, existing, before_commit, MIMEAPPS_LOCK_TIMEOUT)
}

/// [`write_mimeapps_merged_with`] with an explicit lock wait, so
/// tests can exercise the timeout fallback without waiting out
/// the production bound.
#[cfg(target_os = "linux")]
fn write_mimeapps_merged_with_timeout(
    path: &Path,
    mut existing: String,
    before_commit: &mut dyn FnMut(),
    lock_timeout: std::time::Duration,
) -> io::Result<()> {
    // Held until the commit (or the give-up error) returns;
    // `None` is the unlocked fallback, not a failure. Nothing
    // under the lock registers again or spawns a helper, so
    // there is no nesting to deadlock.
    let _lock = acquire_mimeapps_lock(path, lock_timeout);
    for _ in 0..4 {
        let merged = merge_mimeapps(&existing);
        before_commit();
        let fresh = read_mimeapps(path)?;
        if fresh != existing {
            existing = fresh;
            continue;
        }
        return write_if_changed(path, merged.as_bytes());
    }
    Err(io::Error::new(
        io::ErrorKind::WouldBlock,
        "mimeapps.list kept changing during registration; not overwriting it",
    ))
}

/// Linux registration with explicit base dirs (the testable core;
/// [`register_mcr_association`] resolves the real XDG dirs).
/// Writes, creating parent dirs as needed:
/// - `<data_home>/mime/packages/open-macro-recorder.xml`
/// - `<data_home>/icons/hicolor/256x256/apps/open-macro-recorder.png`
///   (the embedded app icon; best-effort — a failed icon write omits
///   the `Icon` key instead of failing the whole association)
/// - `<data_home>/applications/OpenMacroRecorder.desktop`
///   (merged over any existing entry, so user customisation
///   such as `NoDisplay`, a custom name/icon or desktop
///   actions survives re-registering on every launch; see
///   [`desktop_entry_text_merged`])
/// - `<config_home>/mimeapps.list` (merged, other entries preserved)
///
/// Then runs `update-mime-database` / `update-desktop-database`
/// best-effort — a missing helper (or a failing one) is ignored, the
/// files themselves are the registration; desktop environments pick
/// them up on next login at the latest.
#[cfg(target_os = "linux")]
pub fn register_linux_association(
    exe: &Path,
    data_home: &Path,
    config_home: &Path,
) -> io::Result<()> {
    // Persisted paths must be absolute: a relative `Exec` resolves
    // against the file manager's cwd on double-click, a relative
    // `Icon` is looked up in the icon theme, and relative base dirs
    // would write the registration under the launch cwd. Resolve
    // them against THIS cwd now, while it is still the caller's.
    let exe = &absolutize_nonempty(exe)?;
    let data_home = &absolutize_nonempty(data_home)?;
    let config_home = &absolutize_nonempty(config_home)?;
    // The desktop entry is UTF-8, so a non-UTF-8 exe path cannot be
    // represented in `Exec`. Fail before writing anything (the
    // caller logs it) instead of registering a lossy U+FFFD path
    // that silently launches nothing on double-click.
    if exe.to_str().is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "executable path is not valid UTF-8: {}",
                crate::bounded_path_line(exe)
            ),
        ));
    }
    // Read the shared mimeapps.list BEFORE writing anything: a read
    // failure other than "not there yet" (permissions, I/O error)
    // must abort registration, not merge from an empty string and
    // atomically replace the file — that wiped every other app's
    // default associations.
    let mimeapps = config_home.join("mimeapps.list");
    let existing = read_mimeapps(&mimeapps)?;

    let mime_dir = data_home.join("mime").join("packages");
    crate::config_dir::ensure_shared_dir(&mime_dir)?;
    // Atomic replaces (like mimeapps.list below): a torn package or
    // desktop entry breaks the association until the next register.
    write_if_changed(
        &mime_dir.join(MCR_MIME_PACKAGE_FILE),
        mime_package_text().as_bytes(),
    )?;

    let icon_path = data_home.join(MCR_ICON_REL_PATH);
    let icon_installed = icon_path
        .parent()
        .map(crate::config_dir::ensure_shared_dir)
        .transpose()
        .and_then(|_| write_if_changed(&icon_path, EMBEDDED_APP_ICON_PNG))
        .is_ok();
    // A non-UTF-8 data home makes the installed icon's absolute
    // path unwritable in the UTF-8 entry; reference it by themed
    // name instead of silently dropping `Icon=` to a generic
    // icon. The name resolves through the same hicolor layout
    // the file was just installed into.
    let icon = if !icon_installed {
        None
    } else if icon_path.to_str().is_some() {
        Some(icon_path.as_path())
    } else {
        Some(Path::new(MCR_ICON_NAME))
    };

    let apps_dir = data_home.join("applications");
    crate::config_dir::ensure_shared_dir(&apps_dir)?;
    // `exe` was checked UTF-8 above, before anything was written.
    // Merge over the existing entry instead of replacing it
    // wholesale: registration runs on every launch, and the
    // entry is the file menu editors customise in place.
    let desktop_path = apps_dir.join(MCR_DESKTOP_FILE);
    // An existing entry that cannot be preserved through the
    // merge — unreadable, oversize, or readable but over a
    // preservation cap — is left exactly as found and
    // reported at the end, instead of being silently
    // replaced with the canonical entry; the rest of the
    // registration below does not depend on merging it and
    // still lands.
    let mut desktop_error = None;
    match read_existing_desktop_entry(&desktop_path) {
        Ok(existing_desktop) => {
            match desktop_entry_text_merged(exe, icon, existing_desktop.as_deref()) {
                Ok(entry) => {
                    let entry = entry.ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "executable path is not valid UTF-8",
                        )
                    })?;
                    write_if_changed(&desktop_path, entry.as_bytes())?;
                }
                Err(e) => {
                    desktop_error = Some(io::Error::new(
                        e.kind(),
                        format!("{}: {e}", crate::bounded_path_line(&desktop_path)),
                    ));
                }
            }
        }
        Err(e) => desktop_error = Some(e),
    }

    if let Some(parent) = mimeapps.parent() {
        crate::config_dir::ensure_shared_dir(parent)?;
    }
    // mimeapps.list is a SHARED user file (every app's defaults) —
    // merge against a fresh re-read so a concurrent edit made
    // while the files above were written is preserved, and commit
    // by atomic replace so a crash mid-write can't truncate it.
    write_mimeapps_merged(&mimeapps, existing)?;

    refresh_linux_mime_database(&data_home.join("mime"));
    refresh_linux_desktop_database(&apps_dir);
    match desktop_error {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// How long registration waits for one database-refresh helper.
/// The refresh is best-effort cache maintenance over a per-user
/// directory and normally finishes in milliseconds; the bound only
/// caps the startup delay when a helper wedges (a hung filesystem
/// under the data home, a wrapper script on `PATH` that never
/// exits), which previously blocked the first window forever.
#[cfg(target_os = "linux")]
const DATABASE_REFRESH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Best-effort: `update-mime-database <mime_dir>`; missing binary or
/// non-zero exit is ignored (the package file is already in place).
#[cfg(target_os = "linux")]
fn refresh_linux_mime_database(mime_dir: &Path) {
    refresh_database_with_timeout("update-mime-database", mime_dir, DATABASE_REFRESH_TIMEOUT);
}

/// Best-effort: `update-desktop-database <apps_dir>`; missing binary or
/// non-zero exit is ignored.
#[cfg(target_os = "linux")]
fn refresh_linux_desktop_database(apps_dir: &Path) {
    refresh_database_with_timeout(
        "update-desktop-database",
        apps_dir,
        DATABASE_REFRESH_TIMEOUT,
    );
}

/// Run one database-refresh helper, ignoring every outcome exactly
/// as the previous `.status()` calls did, but with the wait bounded:
/// registration runs synchronously before the first window, so a
/// helper that never exits must not hang startup. Stdin is null —
/// neither helper reads it, and an inherited stdin only let a
/// wrapper steal terminal input or block reading it. Past
/// `timeout` the child is killed and reaped with a bounded grace
/// (a plain `wait()` after the kill would re-open the hang for a
/// child stuck uninterruptible); giving up leaves at most a zombie
/// once it does die, and the refresh simply retries next launch.
#[cfg(any(target_os = "linux", all(test, unix)))]
fn refresh_database_with_timeout(program: &str, dir: &Path, timeout: std::time::Duration) {
    let Ok(mut child) = std::process::Command::new(program)
        .arg(dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    else {
        return;
    };
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return,
            Ok(None) if std::time::Instant::now() >= deadline => break,
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(10)),
        }
    }
    let _ = child.kill();
    let reap_deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return,
            Ok(None) if std::time::Instant::now() >= reap_deadline => return,
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(10)),
        }
    }
}

#[cfg(target_os = "linux")]
fn register_impl(exe: &Path) -> io::Result<()> {
    let data_home = xdg_home("XDG_DATA_HOME", ".local/share")?;
    let config_home = xdg_home("XDG_CONFIG_HOME", ".config")?;
    register_linux_association(exe, &data_home, &config_home)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_values_quote_exe_path() {
        let exe = Path::new("C:\\Program Files\\OpenRecorder\\openrecorder.exe");
        // Both values quote the exe path so a space-containing install
        // folder survives Explorer's command-line parsing; this
        // launch-time write overwrites the installer's quoted values.
        assert_eq!(
            icon_value(exe),
            "\"C:\\Program Files\\OpenRecorder\\openrecorder.exe\",0"
        );
        assert_eq!(
            open_command_value(exe),
            "\"C:\\Program Files\\OpenRecorder\\openrecorder.exe\" \"%1\""
        );
    }

    /// `std::env::current_exe()` on Windows can return a verbatim `\\?\`
    /// path; `Assembly.GetExecutingAssembly().Location` never does, so
    /// this implementation strips the prefix before writing registry values
    /// (internal notes AC17). A verbatim UNC path `\\?\UNC\server\share`
    /// must become the canonical `\\server\share`, not `UNC\server\share`
    /// (a relative-looking path Explorer cannot open) — running the exe
    /// from a network share with a long path produces exactly that form.
    #[test]
    fn registry_values_strip_verbatim_prefix() {
        let exe = Path::new("\\\\?\\C:\\Program Files\\OpenRecorder\\openrecorder.exe");
        assert_eq!(
            icon_value(exe),
            "\"C:\\Program Files\\OpenRecorder\\openrecorder.exe\",0"
        );
        assert_eq!(
            open_command_value(exe),
            "\"C:\\Program Files\\OpenRecorder\\openrecorder.exe\" \"%1\""
        );
        let unc = Path::new("\\\\?\\UNC\\server\\share\\OpenRecorder\\openrecorder.exe");
        assert_eq!(
            icon_value(unc),
            "\"\\\\server\\share\\OpenRecorder\\openrecorder.exe\",0"
        );
        assert_eq!(
            open_command_value(unc),
            "\"\\\\server\\share\\OpenRecorder\\openrecorder.exe\" \"%1\""
        );
        // A path that merely CONTAINS `\\?\` is not stripped — only the
        // leading prefix is.
        let exe2 = Path::new("C:\\dir\\\\?\\file.exe");
        assert_eq!(icon_value(exe2), "\"C:\\dir\\\\?\\file.exe\",0");
    }

    /// Registry strings are UTF-16 and can carry the exact exe
    /// path even when it is not valid UTF-8 (an install folder
    /// with unpaired surrogates on Windows). The values must
    /// preserve those units instead of lossy-mangling them to
    /// U+FFFD, which registered a dead command while reporting
    /// success. Exercised with non-UTF-8 bytes on Unix; the
    /// Windows wide-unit path shares the same construction.
    #[cfg(unix)]
    #[test]
    fn registry_values_preserve_non_utf8_exe_path() {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        let exe = Path::new(std::ffi::OsStr::from_bytes(
            b"C:\\bad-\xff\\openrecorder.exe",
        ));
        assert_eq!(
            icon_value(exe),
            OsString::from_vec(b"\"C:\\bad-\xff\\openrecorder.exe\",0".to_vec())
        );
        assert_eq!(
            open_command_value(exe),
            OsString::from_vec(b"\"C:\\bad-\xff\\openrecorder.exe\" \"%1\"".to_vec())
        );
        // Verbatim-prefix stripping must not mangle the remainder.
        let verbatim = Path::new(std::ffi::OsStr::from_bytes(
            b"\\\\?\\UNC\\server\\bad-\xff\\openrecorder.exe",
        ));
        assert_eq!(
            open_command_value(verbatim),
            OsString::from_vec(b"\"\\\\server\\bad-\xff\\openrecorder.exe\" \"%1\"".to_vec())
        );
    }

    /// Same guarantee on Windows at the wide-unit level: an
    /// unpaired surrogate in the install folder survives into
    /// both registry values (and past verbatim stripping).
    #[cfg(windows)]
    #[test]
    fn registry_values_preserve_unpaired_surrogate_exe_path() {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        let exe_wide: Vec<u16> = "C:\\bad-"
            .encode_utf16()
            .chain([0xD800])
            .chain("\\openrecorder.exe".encode_utf16())
            .collect();
        let exe = std::path::PathBuf::from(OsString::from_wide(&exe_wide));
        let icon: Vec<u16> = icon_value(&exe).encode_wide().collect();
        assert!(icon.contains(&0xD800), "surrogate mangled: {icon:?}");
        assert!(!icon.contains(&0xFFFD), "lossy replacement: {icon:?}");
        let verbatim_wide: Vec<u16> = "\\\\?\\UNC\\server\\bad-"
            .encode_utf16()
            .chain([0xD800])
            .chain("\\openrecorder.exe".encode_utf16())
            .collect();
        let verbatim = std::path::PathBuf::from(OsString::from_wide(&verbatim_wide));
        let command: Vec<u16> = open_command_value(&verbatim).encode_wide().collect();
        let expected: Vec<u16> = "\"\\\\server\\bad-"
            .encode_utf16()
            .chain([0xD800])
            .chain("\\openrecorder.exe\" \"%1\"".encode_utf16())
            .collect();
        assert_eq!(command, expected);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn non_windows_registration_is_noop() {
        assert!(register_mcr_association(Path::new("/usr/bin/openrecorder")).is_ok());
    }

    // --- Linux (APP-1) -----------------------------------------------------

    #[cfg(target_os = "linux")]
    mod linux_tests {
        use super::*;

        fn tmp_dir(tag: &str) -> (std::path::PathBuf, TempDirGuard) {
            let dir = std::env::temp_dir().join(format!(
                "openrecorder-file-assoc-{tag}-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let guard = TempDirGuard(dir.clone());
            (dir, guard)
        }

        struct TempDirGuard(std::path::PathBuf);
        impl Drop for TempDirGuard {
            fn drop(&mut self) {
                std::fs::remove_dir_all(&self.0).ok();
            }
        }

        /// Child half of
        /// [`linux_registration_survives_extreme_umask`]: runs
        /// only when the parent test re-execs this binary with
        /// the root directory and umask in the environment
        /// (umask is process-wide, so setting it in-process
        /// would race the parallel tests).
        #[test]
        fn extreme_umask_registration_child() {
            let (Ok(root), Ok(mask)) = (
                std::env::var("OMR_ASSOC_UMASK_CHILD_DIR"),
                std::env::var("OMR_ASSOC_UMASK_CHILD_MASK"),
            ) else {
                return;
            };
            extern "C" {
                fn umask(mask: u32) -> u32;
            }
            let mask = u32::from_str_radix(&mask, 8).unwrap();
            // SAFETY: umask has no preconditions; this process
            // runs only this test (the parent passes `--exact`).
            unsafe { umask(mask) };
            let root = Path::new(&root);
            register_linux_association(
                Path::new("/usr/bin/openrecorder"),
                &root.join("data"),
                &root.join("config"),
            )
            .unwrap();
        }

        /// The shared XDG dirs registration creates
        /// (`mime/packages`, `applications`, the icon theme
        /// chain, the config home) used plain `create_dir_all`:
        /// under an extreme umask (`0777`, or `0277` stripping
        /// owner write) they were minted `0000`/`0500`, the
        /// writes inside failed, and every later launch kept
        /// failing the same way — `create_dir_all` no-ops on
        /// the existing unwritable dirs even once the umask is
        /// sane again, so the association stayed broken until
        /// the user chmod-ed by hand. A directory registration
        /// creates must land with owner `rwx` restored, its
        /// group/other bits exactly as the umask left them
        /// (mask `0200` keeps `0777`).
        #[test]
        fn linux_registration_survives_extreme_umask() {
            use std::os::unix::fs::PermissionsExt as _;
            let (root, _guard) = tmp_dir("extreme-umask");
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            for mask in [0o777u32, 0o277, 0o200] {
                let case = root.join(format!("mask-{mask:o}"));
                std::fs::create_dir_all(&case).unwrap();
                let output = std::process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "file_assoc::tests::linux_tests::extreme_umask_registration_child",
                        "--nocapture",
                    ])
                    .env("OMR_ASSOC_UMASK_CHILD_DIR", &case)
                    .env("OMR_ASSOC_UMASK_CHILD_MASK", format!("{mask:o}"))
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "registration under umask {mask:o} failed: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
                let data = case.join("data");
                let created = [
                    data.clone(),
                    data.join("mime"),
                    data.join("mime/packages"),
                    data.join("applications"),
                    data.join("icons"),
                    data.join("icons/hicolor"),
                    data.join("icons/hicolor/256x256"),
                    data.join("icons/hicolor/256x256/apps"),
                    case.join("config"),
                ];
                for dir in &created {
                    assert_eq!(
                        mode(dir),
                        (0o777 & !mask) | 0o700,
                        "created dir {} under umask {mask:o}",
                        dir.display()
                    );
                }
                assert!(data
                    .join("mime/packages")
                    .join(MCR_MIME_PACKAGE_FILE)
                    .exists());
                assert!(data.join("applications").join(MCR_DESKTOP_FILE).exists());
                assert!(data.join(MCR_ICON_REL_PATH).exists(), "icon under {mask:o}");
                assert!(case.join("config/mimeapps.list").exists());
            }
        }

        #[test]
        fn database_refresh_helper_wait_is_bounded() {
            // Registration runs before the first window and refreshes
            // both databases synchronously: a helper that never exits
            // (wedged filesystem, wrapper script on PATH) used to hang
            // startup forever via an unbounded `.status()` wait. The
            // refresh must give up at the bound, kill the helper, and
            // still ignore the outcome.
            use std::os::unix::fs::PermissionsExt as _;
            let (dir, _guard) = tmp_dir("refresh-timeout");
            let helper = dir.join("wedged-helper");
            std::fs::write(
                &helper,
                "#!/bin/sh\nprintf '%s' \"$$\" > \"$1/helper.pid\"\nexec sleep 30\n",
            )
            .unwrap();
            std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();
            let started = std::time::Instant::now();
            refresh_database_with_timeout(
                helper.to_str().unwrap(),
                &dir,
                std::time::Duration::from_millis(100),
            );
            let elapsed = started.elapsed();
            assert!(
                elapsed < std::time::Duration::from_secs(5),
                "wedged helper blocked refresh for {elapsed:?}"
            );
            // The helper was killed and reaped, not left running:
            // its pid no longer exists (a zombie would still show).
            let pid = std::fs::read_to_string(dir.join("helper.pid")).unwrap();
            assert!(
                !Path::new(&format!("/proc/{}", pid.trim())).exists(),
                "helper pid {pid} still present after bounded refresh"
            );
            // A missing helper stays a silent no-op, as before.
            refresh_database_with_timeout(
                "openrecorder-no-such-helper",
                &dir,
                std::time::Duration::from_millis(100),
            );
        }

        #[test]
        fn desktop_exec_quotes_paths_with_spaces() {
            let exe = Path::new("/opt/My Apps/openrecorder");
            assert_eq!(
                desktop_exec_value(exe).unwrap(),
                "\"/opt/My Apps/openrecorder\" %f"
            );
            assert_eq!(
                desktop_exec_value(Path::new("/usr/bin/openrecorder")).unwrap(),
                "/usr/bin/openrecorder %f"
            );
            // `%` is a field code in Exec — a literal percent doubles.
            assert_eq!(
                desktop_exec_value(Path::new("/opt/100%/openrecorder")).unwrap(),
                "/opt/100%%/openrecorder %f"
            );
            // Reserved chars force quoting; `"`/`$`/backtick take the
            // double-escape GLib's two layers expect (a bare `\"` in
            // the file is an invalid keyfile escape), and a literal
            // backslash needs FOUR backslashes in the file (spec:
            // the string escape rule applies before the Exec quoting
            // rule). Two used to collapse `\\` in a directory name to
            // `\` and made `\"` unparseable by GLib.
            assert_eq!(
                desktop_exec_value(Path::new("/opt/a\"b$c`d\\e f/openrecorder")).unwrap(),
                "\"/opt/a\\\\\"b\\\\$c\\\\`d\\\\\\\\e f/openrecorder\" %f"
            );
            assert_eq!(
                desktop_exec_value(Path::new("/opt/a\\\\b f/openrecorder")).unwrap(),
                format!("\"/opt/a{}b f/openrecorder\" %f", "\\".repeat(8))
            );
            assert_eq!(
                desktop_exec_value(Path::new("/opt/a\\\"b f/openrecorder")).unwrap(),
                format!("\"/opt/a{}\"b f/openrecorder\" %f", "\\".repeat(6))
            );
            assert_eq!(
                desktop_exec_value(Path::new("/opt/a;b&c/openrecorder")).unwrap(),
                "\"/opt/a;b&c/openrecorder\" %f"
            );
            // `=` and brackets/braces are not in the spec's
            // reserved list, but an unquoted `=` in the program
            // path is prohibited there (assignment-style parsers
            // misread it) and unquoted `[`/`]`/`{`/`}` undergo
            // shell pathname/brace expansion in launchers that
            // present the line to a shell: `/opt/app[1]/…`
            // expanded to a sibling `/opt/app1/…` and launched
            // the wrong program. All of them force quoting.
            assert_eq!(
                desktop_exec_value(Path::new("/opt/app=v2/openrecorder")).unwrap(),
                "\"/opt/app=v2/openrecorder\" %f"
            );
            assert_eq!(
                desktop_exec_value(Path::new("/opt/app[1]/openrecorder")).unwrap(),
                "\"/opt/app[1]/openrecorder\" %f"
            );
            assert_eq!(
                desktop_exec_value(Path::new("/opt/app{old,new}/openrecorder")).unwrap(),
                "\"/opt/app{old,new}/openrecorder\" %f"
            );
            // Newline/tab take the keyfile escapes; other control
            // characters force quoting (some Exec parsers split
            // arguments on vertical tab / form feed) and stay
            // literal inside the quotes.
            assert_eq!(
                desktop_exec_value(Path::new("/opt/a\nb\tc/openrecorder")).unwrap(),
                "\"/opt/a\\nb\\tc/openrecorder\" %f"
            );
            assert_eq!(
                desktop_exec_value(Path::new("/opt/a\u{b}b\u{1b}c/openrecorder")).unwrap(),
                "\"/opt/a\u{b}b\u{1b}c/openrecorder\" %f"
            );
        }

        #[test]
        fn desktop_entry_has_mime_and_exec() {
            let text = desktop_entry_text(Path::new("/usr/bin/openrecorder"), None).unwrap();
            assert!(text.contains("Type=Application\n"));
            assert!(text.contains("Name=OpenMacroRecorder\n"));
            assert!(text.contains("Exec=/usr/bin/openrecorder %f\n"));
            assert!(text.contains(&format!("MimeType={MCR_MIME_TYPE};\n")));
            // No installed icon passed, so no Icon key (generic
            // icon) rather than a dangling path.
            assert!(!text.contains("Icon="));
        }

        #[test]
        fn desktop_entry_uses_installed_icon_path() {
            let icon = Path::new(
                "/home/u/.local/share/icons/hicolor/256x256/apps/open-macro-recorder.png",
            );
            let text = desktop_entry_text(Path::new("/usr/bin/openrecorder"), Some(icon)).unwrap();
            assert!(text.contains(&format!("Icon={}\n", icon.display())));
        }

        #[test]
        fn desktop_entry_escapes_icon_path() {
            // `Icon` is a plain keyfile string: a raw backslash is an
            // invalid escape (GLib rejects the value) and a raw
            // newline would split the entry and inject extra keys.
            // A home/data dir containing either must still register.
            let icon = Path::new("/home/a\\b\nc/icon.png");
            let text = desktop_entry_text(Path::new("/usr/bin/openrecorder"), Some(icon)).unwrap();
            assert!(text.contains("Icon=/home/a\\\\b\\nc/icon.png\n"), "{text}");
            // A non-UTF-8 icon path cannot be represented in the
            // UTF-8 entry; omit the key (generic icon) instead of
            // writing a lossy path that points nowhere.
            use std::os::unix::ffi::OsStrExt;
            let icon = Path::new(std::ffi::OsStr::from_bytes(b"/home/\xff/icon.png"));
            let text = desktop_entry_text(Path::new("/usr/bin/openrecorder"), Some(icon)).unwrap();
            assert!(!text.contains("Icon="), "{text}");
        }

        #[test]
        fn linux_register_rejects_non_utf8_exe() {
            // The desktop entry is UTF-8: a non-UTF-8 exe path used
            // to be written lossy (U+FFFD), silently registering an
            // association that launches a nonexistent program.
            // Registration must fail before writing anything so the
            // caller can log it.
            use std::os::unix::ffi::OsStrExt;
            let (dir, _guard) = tmp_dir("register-nonutf8-exe");
            let data_home = dir.join("data");
            let config_home = dir.join("config");
            let exe = dir.join(std::ffi::OsStr::from_bytes(b"openrecorder-\xff"));
            assert!(register_linux_association(&exe, &data_home, &config_home).is_err());
            assert!(!data_home
                .join("applications")
                .join(MCR_DESKTOP_FILE)
                .exists());
            assert!(!config_home.join("mimeapps.list").exists());
        }

        #[test]
        fn desktop_entry_never_lossy_mangles_non_utf8_exe() {
            // The entry builders are public: rendering a non-UTF-8
            // exe must not silently produce a U+FFFD `Exec` line
            // for a program that does not exist.
            use std::os::unix::ffi::OsStrExt;
            let exe = Path::new(std::ffi::OsStr::from_bytes(b"/opt/\xff/openrecorder"));
            assert_eq!(desktop_entry_text(exe, None), None);
            assert_eq!(desktop_exec_value(exe), None);
        }

        #[test]
        fn linux_register_non_utf8_data_home_still_references_icon() {
            // A non-UTF-8 XDG data home (legal on Linux) cannot be
            // written as an absolute `Icon=` path in the UTF-8
            // entry, but the icon is installed under the hicolor
            // theme there, so the themed name resolves to it
            // exactly. Omitting `Icon=` silently degraded every
            // such registration to a generic icon.
            use std::os::unix::ffi::OsStrExt;
            let (dir, _guard) = tmp_dir("register-nonutf8-data");
            let data_home = dir.join(std::ffi::OsStr::from_bytes(b"data-\xff"));
            let config_home = dir.join("config");
            let exe = dir.join("openrecorder");
            std::fs::write(&exe, b"fake exe").unwrap();
            register_linux_association(&exe, &data_home, &config_home).unwrap();
            assert!(data_home.join(MCR_ICON_REL_PATH).is_file());
            let desktop =
                std::fs::read_to_string(data_home.join("applications").join(MCR_DESKTOP_FILE))
                    .unwrap();
            assert!(desktop.contains("Icon=open-macro-recorder\n"), "{desktop}");
            assert!(!desktop.contains('\u{fffd}'), "{desktop}");
        }

        #[test]
        fn linux_register_installs_embedded_icon() {
            // The shipped binary must not depend on a sibling
            // `app_icon.png` nobody installs: registration writes the
            // embedded icon under the data home and points `Icon=` at
            // that real file.
            let (dir, _guard) = tmp_dir("register-icon");
            let data_home = dir.join("data");
            let config_home = dir.join("config");
            let exe = dir.join("openrecorder");
            std::fs::write(&exe, b"fake exe").unwrap();
            register_linux_association(&exe, &data_home, &config_home).unwrap();
            let desktop =
                std::fs::read_to_string(data_home.join("applications").join(MCR_DESKTOP_FILE))
                    .unwrap();
            let icon_line = desktop
                .lines()
                .find(|l| l.starts_with("Icon="))
                .expect("desktop entry must carry an Icon");
            let icon_path = std::path::Path::new(&icon_line["Icon=".len()..]);
            assert!(icon_path.is_file(), "Icon target missing: {icon_path:?}");
            assert!(
                icon_path.starts_with(&data_home),
                "icon must live under the data home: {icon_path:?}"
            );
            let bytes = std::fs::read(icon_path).unwrap();
            assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n", "installed icon is a PNG");
        }

        #[test]
        fn mime_package_declares_mcr_glob() {
            let text = mime_package_text();
            assert!(text.contains(&format!("type=\"{MCR_MIME_TYPE}\"")));
            assert!(text.contains("<glob pattern=\"*.mcr\"/>"));
        }

        #[test]
        fn mimeapps_merge_appends_section_when_missing() {
            let merged = merge_mimeapps("[Added Associations]\ntext/plain=gedit.desktop\n");
            assert!(merged.contains("[Default Applications]\n"));
            assert!(merged.contains(&format!("{MCR_MIME_TYPE}={MCR_DESKTOP_FILE}\n")));
            // Other sections untouched.
            assert!(merged.contains("text/plain=gedit.desktop\n"));
        }

        #[test]
        fn mimeapps_merge_inserts_into_existing_section() {
            let merged = merge_mimeapps(
                "[Default Applications]\ntext/plain=gedit.desktop\n\n[Added Associations]\n",
            );
            assert!(merged.contains(&format!(
                "[Default Applications]\n{MCR_MIME_TYPE}={MCR_DESKTOP_FILE}\ntext/plain=gedit.desktop\n"
            )));
        }

        #[test]
        fn mimeapps_merge_replaces_stale_value_and_preserves_rest() {
            let existing = format!(
                "[Default Applications]\n{MCR_MIME_TYPE}=OldApp.desktop\ntext/plain=gedit.desktop\n"
            );
            let merged = merge_mimeapps(&existing);
            assert_eq!(merged.matches(MCR_MIME_TYPE).count(), 1);
            assert!(merged.contains(&format!("{MCR_MIME_TYPE}={MCR_DESKTOP_FILE}\n")));
            assert!(merged.contains("text/plain=gedit.desktop\n"));
            assert!(!merged.contains("OldApp.desktop"));
            // Idempotent: merging again changes nothing.
            assert_eq!(merge_mimeapps(&merged), merged);
        }

        #[test]
        fn mimeapps_merge_replaces_every_duplicate_occurrence() {
            // GKeyFile merges duplicate groups/keys last-wins, so a
            // stale entry after the first one used to override the
            // registration silently on every launch.
            let existing = format!(
                "[Default Applications]\n{MCR_MIME_TYPE}=OldApp.desktop\n\
                 [Added Associations]\ntext/plain=gedit.desktop\n\
                 [Default Applications]\n{MCR_MIME_TYPE}=OtherApp.desktop\n{MCR_MIME_TYPE}=ThirdApp.desktop\n"
            );
            let merged = merge_mimeapps(&existing);
            assert!(!merged.contains("OldApp.desktop"), "{merged}");
            assert!(!merged.contains("OtherApp.desktop"), "{merged}");
            assert!(!merged.contains("ThirdApp.desktop"), "{merged}");
            assert_eq!(
                merged
                    .matches(&format!("{MCR_MIME_TYPE}={MCR_DESKTOP_FILE}"))
                    .count(),
                1
            );
            assert!(merged.contains("text/plain=gedit.desktop\n"));
            assert_eq!(merge_mimeapps(&merged), merged);
        }

        #[test]
        fn mimeapps_merge_clears_our_removed_association() {
            // An explicit-removal entry vetoes the default written by
            // registration; only our id is dropped, other removals and
            // unrelated lines stay byte-for-byte.
            let existing = format!(
                "[Removed Associations]\n{MCR_MIME_TYPE}=KeepApp.desktop;{MCR_DESKTOP_FILE};\n\
                 text/plain=gedit.desktop\n"
            );
            let merged = merge_mimeapps(&existing);
            assert!(
                merged.contains(&format!("{MCR_MIME_TYPE}=KeepApp.desktop;\n")),
                "{merged}"
            );
            assert!(merged.contains("text/plain=gedit.desktop\n"));
            assert!(merged.contains(&format!(
                "[Default Applications]\n{MCR_MIME_TYPE}={MCR_DESKTOP_FILE}\n"
            )));
            assert_eq!(merge_mimeapps(&merged), merged);

            // Sole removal entry: the whole line goes.
            let existing = format!("[Removed Associations]\n{MCR_MIME_TYPE}={MCR_DESKTOP_FILE};\n");
            let merged = merge_mimeapps(&existing);
            assert_eq!(
                merged.matches(MCR_MIME_TYPE).count(),
                1,
                "only the default line remains: {merged}"
            );
        }

        #[test]
        fn xdg_home_empty_home_is_unset_not_relative() {
            use std::ffi::OsStr;
            // Empty HOME used to join into a relative `.local/share`
            // under the launch cwd.
            assert!(xdg_home_from(None, Some(OsStr::new("")), ".local/share").is_err());
            // A relative HOME is the same cwd-relative trap.
            assert!(xdg_home_from(None, Some(OsStr::new("home/u")), ".local/share").is_err());
            assert!(xdg_home_from(None, Some(OsStr::new(".")), ".local/share").is_err());
            assert!(xdg_home_from(None, None, ".local/share").is_err());
            // Relative XDG override is ignored per the basedir spec;
            // absolute wins; HOME fallback joins the suffix.
            assert_eq!(
                xdg_home_from(
                    Some(OsStr::new("relative")),
                    Some(OsStr::new("/home/u")),
                    ".local/share"
                )
                .unwrap(),
                std::path::PathBuf::from("/home/u/.local/share")
            );
            assert_eq!(
                xdg_home_from(
                    Some(OsStr::new("/xdg/data")),
                    Some(OsStr::new("")),
                    ".local/share"
                )
                .unwrap(),
                std::path::PathBuf::from("/xdg/data")
            );
        }

        #[test]
        fn linux_register_aborts_on_unreadable_mimeapps() {
            // mimeapps.list exists but cannot be read (here: it is a
            // directory): registration must fail instead of merging
            // from empty and replacing the shared file, wiping every
            // other app's defaults.
            let (dir, _guard) = tmp_dir("register-unreadable");
            let data_home = dir.join("data");
            let config_home = dir.join("config");
            std::fs::create_dir_all(config_home.join("mimeapps.list")).unwrap();
            let exe = dir.join("openrecorder");
            std::fs::write(&exe, b"fake exe").unwrap();
            assert!(register_linux_association(&exe, &data_home, &config_home).is_err());
            // Nothing was written before the abort.
            assert!(!data_home
                .join("applications")
                .join(MCR_DESKTOP_FILE)
                .exists());
        }

        #[test]
        fn linux_register_preserves_non_utf8_mimeapps_entries() {
            // mimeapps.list is a SHARED user file. One non-UTF-8 byte
            // anywhere in it (e.g. a latin1 comment from another tool)
            // made `read_to_string` fail, the merge started from an
            // empty string, and registering wiped every other app's
            // default associations.
            let (dir, _guard) = tmp_dir("register-latin1");
            let data_home = dir.join("data");
            let config_home = dir.join("config");
            std::fs::create_dir_all(&config_home).unwrap();
            std::fs::write(
                config_home.join("mimeapps.list"),
                b"# caf\xe9 defaults\n[Default Applications]\ntext/plain=gedit.desktop\n",
            )
            .unwrap();
            let exe = dir.join("openrecorder");
            std::fs::write(&exe, b"fake exe").unwrap();
            register_linux_association(&exe, &data_home, &config_home).unwrap();
            let mimeapps = std::fs::read_to_string(config_home.join("mimeapps.list")).unwrap();
            assert!(
                mimeapps.contains("text/plain=gedit.desktop\n"),
                "{mimeapps}"
            );
            assert!(mimeapps.contains(&format!("{MCR_MIME_TYPE}={MCR_DESKTOP_FILE}\n")));
        }

        #[test]
        fn mimeapps_merge_heals_lines_gkeyfile_rejects_wholesale() {
            // One garbage line / key-before-group / malformed group /
            // BOM / CR-only endings make GKeyFile refuse the WHOLE
            // file, so GIO ignored every default in it — including
            // the line registration just wrote, while reporting
            // success. Valid lines (other apps' defaults, comments,
            // unknown sections) must survive; only the lines that
            // poison the file, and keys under a malformed group
            // (unknown section), are dropped.
            let existing = "\u{feff}text/plain=before-group.desktop\n\
                            garbage line here\n\
                            # a comment\n\
                            [Default Applications]\n\
                            text/plain=gedit.desktop\n\
                            =empty-key.desktop\n\
                            [foo]=invalid-key.desktop\n\
                            foo]=invalid-key2.desktop\n\
                            [Added Associations]\n\
                            image/png=eog.desktop;\n\
                            [Broken Group\n\
                            application/pdf=evince.desktop\n\
                            [Default Applications]\n";
            let merged = merge_mimeapps(existing);
            assert!(merged.contains("# a comment\n"), "{merged}");
            assert!(merged.contains("text/plain=gedit.desktop\n"), "{merged}");
            assert!(
                merged.contains("[Added Associations]\nimage/png=eog.desktop;\n"),
                "{merged}"
            );
            assert!(
                merged.contains(&format!("{MCR_MIME_TYPE}={MCR_DESKTOP_FILE}\n")),
                "{merged}"
            );
            for dropped in [
                "before-group",
                "garbage",
                "empty-key",
                "invalid-key",
                "Broken Group",
                "evince",
                "\u{feff}",
            ] {
                assert!(!merged.contains(dropped), "{dropped} survived: {merged}");
            }
            assert_eq!(merge_mimeapps(&merged), merged);

            // CR-only and CRLF endings normalise instead of leaving
            // a first line GKeyFile cannot parse.
            let merged = merge_mimeapps("[Default Applications]\rtext/plain=gedit.desktop\r");
            assert!(merged.contains("text/plain=gedit.desktop\n"), "{merged}");
            assert!(!merged.contains('\r'), "{merged}");
            assert_eq!(merge_mimeapps(&merged), merged);
            let merged = merge_mimeapps("[Default Applications]\r\ntext/plain=gedit.desktop\r\n");
            assert!(merged.contains("text/plain=gedit.desktop\n"), "{merged}");
            assert!(!merged.contains('\r'), "{merged}");
        }

        #[test]
        fn mimeapps_merge_heals_whitespace_gkeyfile_rejects() {
            // GKeyFile only skips space/tab/form-feed before a
            // blank, comment or group line (and only space/tab
            // after a group header). Rust's Unicode `trim` also
            // strips NBSP, em-space, U+2028 and vertical tab, so
            // lines padded with those classified as blank /
            // comment / group here and were preserved verbatim —
            // and GKeyFile then refused the WHOLE file over them,
            // silently ignoring the default just written, on
            // every launch. Same for a group name containing an
            // ASCII control (tab included) and a localised key
            // whose locale contains characters outside
            // `[A-Za-z0-9_@.-]`: preserved here, invalid there.
            let existing = "[Default Applications]\n\
                            \u{a0}\n\
                            \u{a0}# a comment\n\
                            \u{b}\n\
                            \u{2028}\n\
                            text/plain=gedit.desktop\n\
                            foo[en US]=invalid-locale.desktop\n\
                            foo[en_US]=valid-locale.desktop\n";
            let merged = merge_mimeapps(existing);
            assert!(merged.contains("text/plain=gedit.desktop\n"), "{merged}");
            assert!(
                merged.contains("foo[en_US]=valid-locale.desktop\n"),
                "{merged}"
            );
            assert!(
                merged.contains(&format!("{MCR_MIME_TYPE}={MCR_DESKTOP_FILE}\n")),
                "{merged}"
            );
            for dropped in ["\u{a0}", "\u{b}", "\u{2028}", "invalid-locale"] {
                assert!(!merged.contains(dropped), "{dropped:?} survived: {merged}");
            }
            assert_eq!(merge_mimeapps(&merged), merged);

            // A group header padded with whitespace GKeyFile does
            // not skip is a malformed header: drop it and the keys
            // under it (their section is unknowable), like other
            // malformed headers. Sections before it survive.
            let existing = "[Added Associations]\n\
                            image/png=eog.desktop;\n\
                            \u{a0}[Default Applications]\u{a0}\n\
                            text/plain=gedit.desktop\n";
            let merged = merge_mimeapps(existing);
            assert!(merged.contains("image/png=eog.desktop;\n"), "{merged}");
            assert!(!merged.contains("gedit"), "{merged}");
            assert!(
                merged.contains(&format!(
                    "[Default Applications]\n{MCR_MIME_TYPE}={MCR_DESKTOP_FILE}\n"
                )),
                "{merged}"
            );
            assert_eq!(merge_mimeapps(&merged), merged);

            // Form-feed before a group/comment/blank line is
            // whitespace GKeyFile does skip, and the group is
            // recognised: those lines and their defaults stay.
            // A form-feed AFTER the group header is rejected.
            let existing = "\u{c}[Default Applications]\n\
                            \u{c}# a comment\n\
                            \u{c}\n\
                            text/plain=gedit.desktop\n";
            let merged = merge_mimeapps(existing);
            assert!(merged.contains("text/plain=gedit.desktop\n"), "{merged}");
            assert!(
                merged.contains(&format!("{MCR_MIME_TYPE}={MCR_DESKTOP_FILE}\n")),
                "{merged}"
            );
            assert_eq!(merge_mimeapps(&merged), merged);
            let merged = merge_mimeapps("[Default Applications]\u{c}\ntext/plain=gedit.desktop\n");
            assert!(!merged.contains("gedit"), "{merged}");
            assert!(
                merged.contains(&format!("{MCR_MIME_TYPE}={MCR_DESKTOP_FILE}\n")),
                "{merged}"
            );

            // An ASCII control inside a group name (tab here)
            // invalidates the header the same way.
            let existing = "[Foo\tBar]\n\
                            text/plain=gedit.desktop\n\
                            [Default Applications]\n\
                            image/png=eog.desktop\n";
            let merged = merge_mimeapps(existing);
            assert!(!merged.contains("gedit"), "{merged}");
            assert!(merged.contains("image/png=eog.desktop\n"), "{merged}");
            assert_eq!(merge_mimeapps(&merged), merged);
        }

        #[test]
        fn linux_register_absolutizes_relative_exe_and_rejects_empty() {
            // A relative Exec resolves against the file manager's
            // cwd on double-click, not the registration cwd.
            let (dir, _guard) = tmp_dir("register-relative");
            let data_home = dir.join("data");
            let config_home = dir.join("config");
            register_linux_association(
                Path::new("openrecorder-relative"),
                &data_home,
                &config_home,
            )
            .unwrap();
            let desktop =
                std::fs::read_to_string(data_home.join("applications").join(MCR_DESKTOP_FILE))
                    .unwrap();
            let expected = std::path::absolute("openrecorder-relative").unwrap();
            assert!(
                desktop.contains(&format!("Exec={} %f\n", expected.display())),
                "{desktop}"
            );
            // Empty paths must not absolutise to the cwd directory.
            assert!(register_linux_association(Path::new(""), &data_home, &config_home).is_err());
            assert!(register_linux_association(
                Path::new("/usr/bin/openrecorder"),
                Path::new(""),
                &config_home
            )
            .is_err());
            assert!(register_linux_association(
                Path::new("/usr/bin/openrecorder"),
                &data_home,
                Path::new("")
            )
            .is_err());
        }

        #[test]
        fn linux_register_unchanged_files_are_not_rewritten() {
            // Registration runs every launch. Rewriting identical
            // files churned inode/mtime on the shared mimeapps.list
            // and failed outright when a correct file was read-only.
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let (dir, _guard) = tmp_dir("register-unchanged");
            let data_home = dir.join("data");
            let config_home = dir.join("config");
            let exe = dir.join("openrecorder");
            std::fs::write(&exe, b"fake exe").unwrap();
            register_linux_association(&exe, &data_home, &config_home).unwrap();
            let watched = [
                config_home.join("mimeapps.list"),
                data_home.join("applications").join(MCR_DESKTOP_FILE),
                data_home.join("mime/packages").join(MCR_MIME_PACKAGE_FILE),
                data_home.join(MCR_ICON_REL_PATH),
            ];
            let before: Vec<(u64, std::time::SystemTime)> = watched
                .iter()
                .map(|f| {
                    let md = std::fs::metadata(f).unwrap();
                    (md.ino(), md.modified().unwrap())
                })
                .collect();
            // Correct but read-only: re-registering must succeed
            // without touching the files.
            for f in &watched {
                std::fs::set_permissions(f, std::fs::Permissions::from_mode(0o444)).unwrap();
            }
            register_linux_association(&exe, &data_home, &config_home).unwrap();
            for (f, (ino, mtime)) in watched.iter().zip(&before) {
                let md = std::fs::metadata(f).unwrap();
                assert_eq!(md.ino(), *ino, "inode changed for {f:?}");
                assert_eq!(md.modified().unwrap(), *mtime, "mtime changed for {f:?}");
                std::fs::set_permissions(f, std::fs::Permissions::from_mode(0o644)).unwrap();
            }
        }

        #[test]
        fn mimeapps_write_preserves_concurrent_edit() {
            // Another process rewrites the shared file between our
            // snapshot and our commit (here: at the seam right
            // before the guarding re-read). Merging the stale
            // snapshot used to silently drop their new default;
            // the write must re-merge from the fresh content.
            let (dir, _guard) = tmp_dir("mimeapps-concurrent");
            let mimeapps = dir.join("mimeapps.list");
            std::fs::write(
                &mimeapps,
                "[Default Applications]\ntext/plain=gedit.desktop\n",
            )
            .unwrap();
            let existing = read_mimeapps(&mimeapps).unwrap();
            let mut edited = false;
            write_mimeapps_merged_with(&mimeapps, existing, &mut || {
                if !edited {
                    edited = true;
                    std::fs::write(
                        &mimeapps,
                        "[Default Applications]\ntext/plain=gedit.desktop\n\
                         image/png=eog.desktop\n",
                    )
                    .unwrap();
                }
            })
            .unwrap();
            let text = std::fs::read_to_string(&mimeapps).unwrap();
            assert!(text.contains("image/png=eog.desktop\n"), "{text}");
            assert!(text.contains("text/plain=gedit.desktop\n"), "{text}");
            assert!(
                text.contains(&format!("{MCR_MIME_TYPE}={MCR_DESKTOP_FILE}\n")),
                "{text}"
            );

            // Same race from "file did not exist yet": a file
            // created concurrently must be merged into, not
            // replaced by a merge from empty.
            let mimeapps = dir.join("mimeapps-created.list");
            let mut edited = false;
            write_mimeapps_merged_with(&mimeapps, String::new(), &mut || {
                if !edited {
                    edited = true;
                    std::fs::write(
                        &mimeapps,
                        "[Default Applications]\ntext/plain=gedit.desktop\n",
                    )
                    .unwrap();
                }
            })
            .unwrap();
            let text = std::fs::read_to_string(&mimeapps).unwrap();
            assert!(text.contains("text/plain=gedit.desktop\n"), "{text}");
            assert!(
                text.contains(&format!("{MCR_MIME_TYPE}={MCR_DESKTOP_FILE}\n")),
                "{text}"
            );
        }

        #[test]
        fn mimeapps_write_gives_up_instead_of_clobbering_changing_file() {
            // A file that changes on every attempt is left exactly
            // as its last writer wrote it, with an error for the
            // caller to log — never overwritten from a stale merge.
            let (dir, _guard) = tmp_dir("mimeapps-changing");
            let mimeapps = dir.join("mimeapps.list");
            std::fs::write(&mimeapps, "[Default Applications]\n").unwrap();
            let existing = read_mimeapps(&mimeapps).unwrap();
            let mut edits = 0;
            let result = write_mimeapps_merged_with(&mimeapps, existing, &mut || {
                edits += 1;
                std::fs::write(
                    &mimeapps,
                    format!("[Default Applications]\n# concurrent {edits}\n"),
                )
                .unwrap();
            });
            assert!(result.is_err(), "changing file must not be clobbered");
            assert_eq!(
                std::fs::read_to_string(&mimeapps).unwrap(),
                format!("[Default Applications]\n# concurrent {edits}\n")
            );
        }

        #[test]
        fn mimeapps_lock_excludes_second_writer_and_times_out_to_fallback() {
            // The advisory lock is what serialises two of this
            // app's processes committing mimeapps.list at once.
            // A second acquirer must wait, then fall back to
            // unlocked (registration proceeds at the pre-lock
            // race exposure) instead of blocking startup
            // forever behind a wedged holder.
            let (dir, _guard) = tmp_dir("mimeapps-lock");
            let mimeapps = dir.join("mimeapps.list");
            let short = std::time::Duration::from_millis(150);
            let held = acquire_mimeapps_lock(&mimeapps, short).expect("first lock");
            let started = std::time::Instant::now();
            assert!(
                acquire_mimeapps_lock(&mimeapps, short).is_none(),
                "second acquirer must not share the lock"
            );
            assert!(
                started.elapsed() >= short,
                "second acquirer gave up before its timeout"
            );
            // A symlinked spelling of the same config directory
            // contends on the same lock, not a parallel one.
            let link = dir.join("config-link");
            std::os::unix::fs::symlink(&dir, &link).unwrap();
            assert!(
                acquire_mimeapps_lock(&link.join("mimeapps.list"), short).is_none(),
                "symlinked config dir must contend on the same lock"
            );
            // While the lock is held past its wait, a commit
            // still lands unlocked rather than failing.
            std::fs::write(&mimeapps, "[Default Applications]\n").unwrap();
            let existing = read_mimeapps(&mimeapps).unwrap();
            write_mimeapps_merged_with_timeout(&mimeapps, existing, &mut || {}, short).unwrap();
            assert!(std::fs::read_to_string(&mimeapps)
                .unwrap()
                .contains(&format!("{MCR_MIME_TYPE}={MCR_DESKTOP_FILE}\n")));
            // Releasing (closing the fd) frees the lock; no
            // lockfile is left in the config directory.
            drop(held);
            assert!(acquire_mimeapps_lock(&mimeapps, short).is_some());
            let mut names: Vec<_> = std::fs::read_dir(&dir)
                .unwrap()
                .filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            assert_eq!(names, ["config-link", "mimeapps.list"], "{names:?}");
        }

        #[test]
        fn mimeapps_concurrent_writers_serialise_their_commits() {
            // Two writers committing at once (recorder +
            // launcher): the second must not enter its commit
            // until the first has finished, and must then
            // re-merge from the first's result instead of
            // renaming over it from its stale snapshot.
            use std::sync::mpsc;
            let (dir, _guard) = tmp_dir("mimeapps-serialise");
            let mimeapps = dir.join("mimeapps.list");
            std::fs::write(
                &mimeapps,
                "[Default Applications]\ntext/plain=gedit.desktop\n",
            )
            .unwrap();
            let stale = read_mimeapps(&mimeapps).unwrap();
            let (entered_tx, entered_rx) = mpsc::channel::<&'static str>();
            let (release_tx, release_rx) = mpsc::channel::<()>();
            std::thread::scope(|scope| {
                let first_path = mimeapps.clone();
                let first_entered = entered_tx.clone();
                let first = scope.spawn(move || {
                    let existing = read_mimeapps(&first_path).unwrap();
                    let mut seam = move || {
                        first_entered.send("first").unwrap();
                        // Hold the commit (and the lock) open
                        // until the test releases it; later
                        // attempts pass straight through.
                        let _ = release_rx.recv_timeout(std::time::Duration::from_secs(10));
                    };
                    write_mimeapps_merged_with(&first_path, existing, &mut seam)
                });
                assert_eq!(
                    entered_rx.recv_timeout(std::time::Duration::from_secs(10)),
                    Ok("first")
                );
                let second_path = mimeapps.clone();
                let second = scope.spawn(move || {
                    let mut seam = move || {
                        entered_tx.send("second").unwrap();
                    };
                    write_mimeapps_merged_with(&second_path, stale, &mut seam)
                });
                // The second writer is queued on the lock: its
                // commit seam must not run while the first
                // commit is still open.
                assert_eq!(
                    entered_rx.recv_timeout(std::time::Duration::from_millis(300)),
                    Err(mpsc::RecvTimeoutError::Timeout),
                    "second writer entered its commit concurrently"
                );
                release_tx.send(()).unwrap();
                first.join().unwrap().unwrap();
                second.join().unwrap().unwrap();
                assert_eq!(
                    entered_rx.recv_timeout(std::time::Duration::from_secs(10)),
                    Ok("second")
                );
            });
            let text = std::fs::read_to_string(&mimeapps).unwrap();
            assert!(text.contains("text/plain=gedit.desktop\n"), "{text}");
            assert_eq!(
                text.matches(&format!("{MCR_MIME_TYPE}={MCR_DESKTOP_FILE}"))
                    .count(),
                1,
                "{text}"
            );
        }

        #[test]
        fn linux_register_writes_all_three_files() {
            let (dir, _guard) = tmp_dir("register");
            let data_home = dir.join("data");
            let config_home = dir.join("config");
            let exe = dir.join("openrecorder");
            std::fs::write(&exe, b"fake exe").unwrap();
            register_linux_association(&exe, &data_home, &config_home).unwrap();

            let mime_pkg = std::fs::read_to_string(
                data_home.join("mime/packages").join(MCR_MIME_PACKAGE_FILE),
            )
            .unwrap();
            assert!(mime_pkg.contains("<glob pattern=\"*.mcr\"/>"));

            let desktop =
                std::fs::read_to_string(data_home.join("applications").join(MCR_DESKTOP_FILE))
                    .unwrap();
            assert!(desktop.contains(&format!("Exec={} %f\n", exe.display())));

            let mimeapps = std::fs::read_to_string(config_home.join("mimeapps.list")).unwrap();
            assert!(mimeapps.contains(&format!("{MCR_MIME_TYPE}={MCR_DESKTOP_FILE}\n")));

            // Second run: no duplicates, files stable.
            register_linux_association(&exe, &data_home, &config_home).unwrap();
            let mimeapps2 = std::fs::read_to_string(config_home.join("mimeapps.list")).unwrap();
            assert_eq!(mimeapps, mimeapps2);

            // Atomic writes leave no tmp litter in any target dir.
            for sub in ["mime/packages", "applications"] {
                let litter: Vec<_> = std::fs::read_dir(data_home.join(sub))
                    .unwrap()
                    .filter_map(|e| e.ok())
                    .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
                    .collect();
                assert!(litter.is_empty(), "tmp litter in {sub}: {litter:?}");
            }
        }

        #[test]
        fn linux_reregister_from_moved_binary_heals_stale_exec() {
            // No unregister API exists (see module docs): the heal
            // path for a moved/reinstalled binary is the next
            // launch re-registering. Pin that the desktop entry
            // then points at the NEW exe (not the deleted old one),
            // while other apps' defaults and comments in the
            // shared mimeapps.list survive both registrations.
            let (dir, _guard) = tmp_dir("register-moved");
            let data_home = dir.join("data");
            let config_home = dir.join("config");
            std::fs::create_dir_all(&config_home).unwrap();
            std::fs::write(
                config_home.join("mimeapps.list"),
                "# keep me\n[Default Applications]\ntext/plain=Editor.desktop\n",
            )
            .unwrap();
            let old_exe = dir.join("old").join("openrecorder");
            std::fs::create_dir_all(old_exe.parent().unwrap()).unwrap();
            std::fs::write(&old_exe, b"fake exe").unwrap();
            register_linux_association(&old_exe, &data_home, &config_home).unwrap();

            // Binary moved: old path deleted, launched from new one.
            std::fs::remove_file(&old_exe).unwrap();
            let new_exe = dir.join("new home").join("openrecorder");
            std::fs::create_dir_all(new_exe.parent().unwrap()).unwrap();
            std::fs::write(&new_exe, b"fake exe").unwrap();
            register_linux_association(&new_exe, &data_home, &config_home).unwrap();

            let desktop =
                std::fs::read_to_string(data_home.join("applications").join(MCR_DESKTOP_FILE))
                    .unwrap();
            assert!(
                desktop.contains(&format!("Exec={}\n", desktop_exec_value(&new_exe).unwrap())),
                "Exec must point at the new exe: {desktop}"
            );
            assert!(
                !desktop.contains(&old_exe.display().to_string()),
                "stale Exec survived re-register: {desktop}"
            );
            let mimeapps = std::fs::read_to_string(config_home.join("mimeapps.list")).unwrap();
            assert_eq!(
                mimeapps
                    .matches(&format!("{MCR_MIME_TYPE}={MCR_DESKTOP_FILE}"))
                    .count(),
                1,
                "exactly one default entry: {mimeapps}"
            );
            assert!(mimeapps.contains("# keep me\n"), "comment lost: {mimeapps}");
            assert!(
                mimeapps.contains("text/plain=Editor.desktop\n"),
                "other app's default lost: {mimeapps}"
            );
        }

        #[test]
        fn linux_reregister_preserves_user_desktop_entry_edits() {
            // Registration runs on every launch, and the desktop
            // entry is exactly the file Linux menu editors
            // (MenuLibre, Alacarte, ...) customise in place:
            // hiding it from menus (`NoDisplay`), renaming it, a
            // custom icon/categories, desktop actions, notes.
            // Rewriting the canonical entry wholesale wiped all
            // of that on the next launch — the same loss the
            // mimeapps merge, the crontab block filter and the
            // launchd plist rewrite already avoid for their
            // shared files. Re-registering (including from a
            // moved binary, where `Exec` must heal) must keep
            // the user's keys/groups/comments, keep extra MIME
            // types they associated, and still drop keys that
            // would disable the entry or bypass the healed
            // `Exec` (`Hidden`, `DBusActivatable`, a stale
            // `TryExec` guard).
            let (dir, _guard) = tmp_dir("register-preserve-desktop");
            let data_home = dir.join("data");
            let config_home = dir.join("config");
            let exe = dir.join("openrecorder");
            std::fs::write(&exe, b"fake exe").unwrap();
            register_linux_association(&exe, &data_home, &config_home).unwrap();

            let desktop_path = data_home.join("applications").join(MCR_DESKTOP_FILE);
            let edited = format!(
                "# my launcher notes\n\
                 [Desktop Entry]\n\
                 Type=Application\n\
                 Name=My Macros\n\
                 Name[de]=Meine Makros\n\
                 Comment=Play OpenMacroRecorder macros (.mcr)\n\
                 Exec={} %f\n\
                 Icon=my-custom-icon\n\
                 MimeType={MCR_MIME_TYPE};text/plain;\n\
                 Categories=Office;Utility;\n\
                 Terminal=true\n\
                 StartupNotify=true\n\
                 NoDisplay=true\n\
                 OnlyShowIn=GNOME;\n\
                 Actions=NewMacro;\n\
                 X-Custom=keep-me\n\
                 Hidden=true\n\
                 DBusActivatable=true\n\
                 TryExec=/nonexistent/old-openrecorder\n\
                 \n\
                 [Desktop Action NewMacro]\n\
                 Name=New Macro\n\
                 Exec={} --new\n",
                exe.display(),
                exe.display()
            );
            std::fs::write(&desktop_path, &edited).unwrap();

            // Same binary: nothing functional changed, so the
            // user's entry must survive byte-for-byte in
            // substance (no canonical rewrite).
            register_linux_association(&exe, &data_home, &config_home).unwrap();
            let desktop = std::fs::read_to_string(&desktop_path).unwrap();
            for kept in [
                "# my launcher notes\n",
                "Name=My Macros\n",
                "Name[de]=Meine Makros\n",
                "Icon=my-custom-icon\n",
                "Categories=Office;Utility;\n",
                "Terminal=true\n",
                "StartupNotify=true\n",
                "NoDisplay=true\n",
                "OnlyShowIn=GNOME;\n",
                "Actions=NewMacro;\n",
                "X-Custom=keep-me\n",
                "[Desktop Action NewMacro]\n",
                "Name=New Macro\n",
            ] {
                assert!(desktop.contains(kept), "user edit {kept:?} lost: {desktop}");
            }
            assert!(
                desktop.contains(&format!("MimeType={MCR_MIME_TYPE};text/plain;\n")),
                "extra MIME type lost: {desktop}"
            );
            for dropped in ["Hidden=", "DBusActivatable=", "TryExec="] {
                assert!(
                    !desktop.contains(dropped),
                    "{dropped} must not survive re-register: {desktop}"
                );
            }
            // Exactly one of each owned/presentation key: the
            // preserved user value wins, no canonical duplicate.
            for key in ["Name=", "Icon=", "Categories=", "Terminal=", "Exec="] {
                assert_eq!(
                    desktop.lines().filter(|l| l.starts_with(key)).count(),
                    // Name/Exec also appear in the action group.
                    if key == "Exec=" || key == "Name=" { 2 } else { 1 },
                    "duplicate {key} in: {desktop}"
                );
            }

            // Moved binary: Exec heals to the new path and the
            // user configuration still survives; a further
            // re-register is byte-stable (no rewrite churn).
            let new_exe = dir.join("moved").join("openrecorder");
            std::fs::create_dir_all(new_exe.parent().unwrap()).unwrap();
            std::fs::write(&new_exe, b"fake exe").unwrap();
            register_linux_association(&new_exe, &data_home, &config_home).unwrap();
            let healed = std::fs::read_to_string(&desktop_path).unwrap();
            assert!(
                healed.contains(&format!("Exec={}\n", desktop_exec_value(&new_exe).unwrap())),
                "Exec must heal to the moved binary: {healed}"
            );
            assert!(healed.contains("NoDisplay=true\n"), "{healed}");
            assert!(healed.contains("Name=My Macros\n"), "{healed}");
            assert!(healed.contains("[Desktop Action NewMacro]\n"), "{healed}");
            register_linux_association(&new_exe, &data_home, &config_home).unwrap();
            assert_eq!(std::fs::read_to_string(&desktop_path).unwrap(), healed);
        }

        #[test]
        fn linux_register_never_wipes_unreadable_or_oversize_desktop_entry() {
            // The desktop entry is the file menu editors customise
            // in place, and registration runs on every launch. An
            // existing entry this build cannot read back for the
            // preservation merge — oversize, or unreadable — used
            // to fall back to the canonical text and silently wipe
            // every customisation in it, the same loss the
            // unreadable-`mimeapps.list` guard above refuses for
            // the shared defaults file. Registration must instead
            // leave the entry byte-for-byte as found and report
            // the failure, while still completing the rest of the
            // registration (mime package, `mimeapps.list` default)
            // that does not depend on reading it.
            let (dir, _guard) = tmp_dir("register-oversize-desktop");
            let data_home = dir.join("data");
            let config_home = dir.join("config");
            let exe = dir.join("openrecorder");
            std::fs::write(&exe, b"fake exe").unwrap();
            let desktop_path = data_home.join("applications").join(MCR_DESKTOP_FILE);
            std::fs::create_dir_all(desktop_path.parent().unwrap()).unwrap();
            // A customised entry padded past the preservation
            // read cap with comment lines.
            let mut oversize =
                String::from("[Desktop Entry]\nType=Application\nName=My Macros\nNoDisplay=true\n");
            while oversize.len() <= 256 * 1024 {
                oversize.push_str("# menu-editor notes padding the entry past the cap\n");
            }
            std::fs::write(&desktop_path, &oversize).unwrap();

            let result = register_linux_association(&exe, &data_home, &config_home);
            assert!(
                result.is_err(),
                "oversize entry must be reported, not wiped"
            );
            assert_eq!(
                std::fs::read_to_string(&desktop_path).unwrap(),
                oversize,
                "oversize entry must survive registration byte-for-byte"
            );
            // The rest of the registration still landed.
            let mimeapps = std::fs::read_to_string(config_home.join("mimeapps.list")).unwrap();
            assert!(
                mimeapps.contains(&format!("{MCR_MIME_TYPE}={MCR_DESKTOP_FILE}\n")),
                "{mimeapps}"
            );
            assert!(data_home
                .join("mime")
                .join("packages")
                .join(MCR_MIME_PACKAGE_FILE)
                .exists());

            // Same for an entry that exists but cannot be read at
            // all (permission-denied here; skipped where the test
            // process can read regardless, e.g. as root).
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let customised =
                    "[Desktop Entry]\nType=Application\nName=My Macros\nNoDisplay=true\n";
                std::fs::write(&desktop_path, customised).unwrap();
                std::fs::set_permissions(&desktop_path, std::fs::Permissions::from_mode(0o000))
                    .unwrap();
                if std::fs::read(&desktop_path).is_err() {
                    let result = register_linux_association(&exe, &data_home, &config_home);
                    // Restore readability before asserting so the
                    // temp-dir cleanup and the read-back work.
                    std::fs::set_permissions(&desktop_path, std::fs::Permissions::from_mode(0o644))
                        .unwrap();
                    assert!(
                        result.is_err(),
                        "unreadable entry must be reported, not wiped"
                    );
                    assert_eq!(
                        std::fs::read_to_string(&desktop_path).unwrap(),
                        customised,
                        "unreadable entry must survive registration byte-for-byte"
                    );
                } else {
                    std::fs::set_permissions(&desktop_path, std::fs::Permissions::from_mode(0o644))
                        .unwrap();
                }
            }
        }

        #[test]
        fn linux_register_never_wipes_over_cap_desktop_entry() {
            // A readable entry under the 256 KiB read cap can
            // still exceed a preservation-merge cap (comment
            // count, key count, group count, value length,
            // carried bytes). That used to fall back to the
            // canonical text and silently wipe every
            // customisation in it — the same loss the
            // oversize/unreadable guard above refuses. Like
            // that case, registration must leave the entry
            // byte-for-byte as found and report the failure,
            // while still completing the rest of the
            // registration that does not depend on merging it.
            let header = "[Desktop Entry]\nType=Application\nName=My Macros\nNoDisplay=true\n";
            let mut many_comments = String::from(header);
            for i in 0..300 {
                many_comments.push_str(&format!("# menu-editor note {i}\n"));
            }
            let mut many_keys = String::from(header);
            for i in 0..300 {
                many_keys.push_str(&format!("X-Custom-{i}=value{i}\n"));
            }
            let mut many_groups = String::from(header);
            for i in 0..70 {
                many_groups.push_str(&format!("[Desktop Action Action{i}]\nName=Action {i}\n"));
            }
            let long_value = format!("{header}X-Custom={}\n", "v".repeat(5000));
            let mut carried_bytes = String::from(header);
            for i in 0..20 {
                carried_bytes.push_str(&format!("X-Custom-{i}={}\n", "v".repeat(4000)));
            }
            for (tag, customised) in [
                ("register-over-cap-comments", many_comments),
                ("register-over-cap-keys", many_keys),
                ("register-over-cap-groups", many_groups),
                ("register-over-cap-value", long_value),
                ("register-over-cap-carried", carried_bytes),
            ] {
                assert!(
                    customised.len() < 256 * 1024,
                    "{tag}: fixture must stay under the read cap"
                );
                let (dir, _guard) = tmp_dir(tag);
                let data_home = dir.join("data");
                let config_home = dir.join("config");
                let exe = dir.join("openrecorder");
                std::fs::write(&exe, b"fake exe").unwrap();
                let desktop_path = data_home.join("applications").join(MCR_DESKTOP_FILE);
                std::fs::create_dir_all(desktop_path.parent().unwrap()).unwrap();
                std::fs::write(&desktop_path, &customised).unwrap();

                let result = register_linux_association(&exe, &data_home, &config_home);
                assert!(
                    result.is_err(),
                    "{tag}: over-cap entry must be reported, not wiped"
                );
                assert_eq!(
                    std::fs::read_to_string(&desktop_path).unwrap(),
                    customised,
                    "{tag}: over-cap entry must survive registration byte-for-byte"
                );
                // The rest of the registration still landed.
                let mimeapps = std::fs::read_to_string(config_home.join("mimeapps.list")).unwrap();
                assert!(
                    mimeapps.contains(&format!("{MCR_MIME_TYPE}={MCR_DESKTOP_FILE}\n")),
                    "{tag}: {mimeapps}"
                );
                assert!(data_home
                    .join("mime")
                    .join("packages")
                    .join(MCR_MIME_PACKAGE_FILE)
                    .exists());
            }
        }

        #[test]
        fn write_if_changed_fifo_swapped_in_after_check_does_not_hang() {
            // Registration runs before the first window. The
            // comparison used to stat the path, see a same-size
            // regular file, then blocking-open it by name: a
            // file swapped for a FIFO between the check and the
            // read (sync tool, cleanup racing startup) parked
            // that open until a writer appeared — startup hung
            // before any window. The swapped-in FIFO must fail
            // fast through the atomic writer's non-regular
            // refusal, exactly as a FIFO already there does,
            // and the node must survive.
            use std::os::unix::fs::FileTypeExt as _;
            let (dir, _guard) = tmp_dir("write-if-changed-fifo-swap");
            let path = dir.join("mimeapps.list");
            std::fs::write(&path, b"same-size!").unwrap();
            let (tx, rx) = std::sync::mpsc::channel();
            let writer_path = path.clone();
            std::thread::spawn(move || {
                let swap_path = writer_path.clone();
                let result = write_if_changed_with(&writer_path, b"same-size?", &mut || {
                    std::fs::remove_file(&swap_path).unwrap();
                    let status = std::process::Command::new("mkfifo")
                        .arg(&swap_path)
                        .status()
                        .unwrap();
                    assert!(status.success(), "mkfifo failed: {status}");
                });
                let _ = tx.send(result);
            });
            let result = match rx.recv_timeout(std::time::Duration::from_secs(5)) {
                Ok(result) => result,
                Err(_) => {
                    // Unblock a reader parked in the FIFO open
                    // (the pre-fix hang) so this test fails in
                    // bounded time instead of wedging the suite:
                    // pair a writer with it, then close for EOF.
                    use std::os::unix::fs::OpenOptionsExt as _;
                    for _ in 0..50 {
                        match std::fs::OpenOptions::new()
                            .write(true)
                            .custom_flags(0o4000) // O_NONBLOCK
                            .open(&path)
                        {
                            Ok(writer) => {
                                drop(writer);
                                break;
                            }
                            Err(_) => std::thread::sleep(std::time::Duration::from_millis(100)),
                        }
                    }
                    let _ = rx.recv_timeout(std::time::Duration::from_secs(5));
                    panic!("write_if_changed hung on a FIFO swapped in after the check");
                }
            };
            let err = result.expect_err("a FIFO destination must be refused, not written");
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");
            assert!(
                std::fs::metadata(&path).unwrap().file_type().is_fifo(),
                "the FIFO node must survive the refused write"
            );
        }

        #[test]
        fn write_if_changed_device_and_grown_swaps_are_bounded() {
            // Same swap window, other replacements: a symlink
            // to an endless device must not stream into memory,
            // and a regular file grown far past the expected
            // size must not be read whole just to discover the
            // mismatch — the changed content is then written
            // exactly, as for any changed file.
            let (dir, _guard) = tmp_dir("write-if-changed-swaps");
            let device = dir.join("desktop-entry");
            std::fs::write(&device, b"same-size!").unwrap();
            let swap = device.clone();
            let err = write_if_changed_with(&device, b"same-size?", &mut || {
                std::fs::remove_file(&swap).unwrap();
                std::os::unix::fs::symlink("/dev/zero", &swap).unwrap();
            })
            .expect_err("a device destination must be refused, not read");
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");

            let grown = dir.join("mime-package.xml");
            std::fs::write(&grown, b"same-size!").unwrap();
            let swap = grown.clone();
            write_if_changed_with(&grown, b"same-size?", &mut || {
                std::fs::write(&swap, vec![b'x'; 1024 * 1024]).unwrap();
            })
            .unwrap();
            assert_eq!(std::fs::read(&grown).unwrap(), b"same-size?");
        }

        #[test]
        fn write_if_changed_unchanged_readonly_and_changed_same_size() {
            // The comparison's contract, unchanged by the swap
            // guard: identical content is not rewritten (inode
            // and mtime kept, read-only still succeeds), and
            // same-size different content is replaced exactly.
            use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
            let (dir, _guard) = tmp_dir("write-if-changed-contract");
            let path = dir.join("mimeapps.list");
            std::fs::write(&path, b"already-correct").unwrap();
            let before = std::fs::metadata(&path).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
            write_if_changed(&path, b"already-correct").unwrap();
            let after = std::fs::metadata(&path).unwrap();
            assert_eq!(after.ino(), before.ino(), "unchanged file was rewritten");
            assert_eq!(
                after.modified().unwrap(),
                before.modified().unwrap(),
                "unchanged file's mtime moved"
            );
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            write_if_changed(&path, b"changed-content").unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), b"changed-content");
        }
    }
}
