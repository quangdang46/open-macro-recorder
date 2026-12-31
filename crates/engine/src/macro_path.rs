//! Path spelling resolution for file paths stored inside a macro
//! (`OPEN FILE`, `COPY FILE`, `DELETE FILE`, `IF FILE EXISTS`,
//! `PLAY MACRO`).
//!
//! Macros are authored on Windows, where `\` is the natural separator
//! in a hand-typed relative path (`data\file.txt`), and the `.mcr`
//! file is then shared with the Linux/macOS builds. On Unix that
//! spelling is a single literal file name containing backslashes, so
//! every file command silently no-opped (or took the ELSE branch)
//! even when the intended file sat right there. `IF FILE EXISTS`
//! wildcards already split on both separators "so Windows-style
//! paths behave like the specified on any host OS"; this module
//! extends the same intent to the other file commands.
//!
//! The translation is deliberately conservative for reads: the
//! literal spelling wins whenever it exists (a Unix file really
//! named `a\b.txt` keeps working), the `\` -> `/` spelling is used
//! only when it actually exists, and a path that exists in neither
//! spelling is returned verbatim, so missing-file behaviour is
//! unchanged. A write target (COPY FILE destination) is the one
//! exception: verbatim there does not error, it silently creates a
//! literal `gone\dst.txt` file in the parent directory when the
//! intended folder does not exist, where the specified `File.Copy`
//! throws DirectoryNotFound. So a write target is translated
//! whenever the literal file does not exist — unless its literal
//! parent directory really is a directory whose name contains a
//! backslash (`a\b\new.txt` with a literal `a\b` folder), which
//! keeps the literal spelling. On Windows both separators are
//! native and every path is returned verbatim.
//!
//! Relative paths resolve against the process working directory on
//! every surface (UI, `--play`, scheduler, launcher, compiled
//! runner), exactly like the specified `File.Exists` /
//! `Process.Start` — with one exception: a relative `PLAY MACRO`
//! path anchors to the containing macro's folder first when a file
//! exists there (see `collection::resolve_play_macro_path`), because
//! a child macro kept beside its parent must not silently vanish —
//! or be shadowed by a same-named CWD file — when the app is
//! launched from elsewhere. The CWD spelling remains the fallback,
//! and the plain file commands keep CWD-only resolution.
//!
//! A path pasted in the quoted "copy as path" spelling
//! (`"C:\\dir\\file.txt"`, quotes included) or with stray
//! leading/trailing spaces is likewise normalised here (and by the
//! edit dialogs before storing): only a quote pair wrapping the
//! whole path, with no quote inside, strips, and the literal
//! spelling still wins whenever it names a real entry, so a Unix
//! file really named with surrounding quotes/spaces keeps working.
//! On Windows a quote can never be part of a file name, so the
//! quoted spelling could only ever miss there.
//!
//! A trailing separator on a read-side path (`file.txt/`,
//! `file.txt/.`, `sub\file.txt\`) likewise heals to the entry it
//! names when that entry exists (see [`resolve_existing`]): the
//! spelled form stat's as ENOTDIR for a non-directory and folded
//! into "missing" in every caller. A write target never heals —
//! a trailing separator there may mean a directory.
//!
//! Environment-variable spellings in `OPEN FILE` / `OPEN WEBSITE`
//! targets and `OPEN FILE` arguments are the one exception, handled
//! by [`expand_open_file_path`] and friends below: the specified
//! hands those strings to Windows `ShellExecuteW`, which expands
//! `%VAR%` itself, but the Unix launchers (`exec`, `xdg-open`,
//! `/usr/bin/open`) expand nothing — a macro opening
//! `%USERPROFILE%\notes.txt`, `~/tool.sh` or `$HOME/tool.sh` (the
//! last two also being how a Unix user hand-types the path) failed
//! silently in playback, which swallows launch errors. The plain
//! file commands (`COPY`/`DELETE`/`IF FILE EXISTS`) keep the
//! verbatim spelling: `File.Exists` and friends never expanded
//! anything on Windows either.

use std::borrow::Cow;
use std::path::Path;

/// Strip the paste artefacts around a hand-typed/pasted path:
/// stray leading/trailing whitespace and one pair of double quotes
/// wrapping the whole path (the "copy as path" spelling), when the
/// quoted text contains no further quote. A quote inside the name
/// is data and stays. This is the pure spelling rule; callers that
/// can check the filesystem keep a literal spelling that names a
/// real entry (see [`resolve_existing`]).
pub fn unquote_pasted_path(path: &str) -> Cow<'_, str> {
    let trimmed = path.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        let inner = &trimmed[1..trimmed.len() - 1];
        if !inner.contains('"') {
            return Cow::Owned(inner.trim().to_string());
        }
    }
    if trimmed == path {
        Cow::Borrowed(path)
    } else {
        Cow::Owned(trimmed.to_string())
    }
}

/// True when `path` names a real filesystem entry, including a
/// dangling symlink (which `Path::exists` reports as missing): the
/// literal spelling of such an entry must win over any spelling
/// translation below.
pub(crate) fn literal_entry_exists(path: &str) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// Heal a trailing-separator spelling (`file.txt/`, `file.txt/.`,
/// `file.txt//`) to the entry it names, like the recent-files
/// list's spelling heal. Roots keep their separator (`/`, `//`,
/// `C:\`): there it is the path. Off Windows only `/` heals — a
/// trailing `\` is a literal file-name character there, and the
/// Windows-authored spelling is healed after separator
/// translation instead (see [`resolve`]), so a literal
/// backslash-named file keeps winning. Purely lexical, probes
/// nothing; callers decide whether the healed spelling may
/// replace the spelled one.
pub(crate) fn heal_trailing_separator(path: &str) -> &str {
    fn is_separator(c: char) -> bool {
        c == '/' || (cfg!(windows) && c == '\\')
    }
    let mut healed = path;
    loop {
        if healed.len() > 1 && healed.ends_with(is_separator) {
            let trimmed = &healed[..healed.len() - 1];
            // Keep a root's separator: all-separator (`//`), or a
            // drive root (`C:` left behind by `C:\`).
            if trimmed.chars().all(is_separator)
                || (trimmed.len() == 2 && trimmed.as_bytes()[1] == b':')
            {
                break;
            }
            healed = trimmed;
            continue;
        }
        if healed.len() > 2
            && healed.ends_with('.')
            && healed[..healed.len() - 1].ends_with(is_separator)
        {
            let trimmed = &healed[..healed.len() - 2];
            // `C:\.` is the drive root, not `C:` (that drive's
            // working directory); both are directories and stay
            // no-ops, but keep the spelled root intact.
            if trimmed.len() == 2 && trimmed.as_bytes()[1] == b':' {
                break;
            }
            healed = trimmed;
            continue;
        }
        break;
    }
    healed
}

/// Resolve a path that is about to be read / opened / tested for
/// existence. A trailing-separator spelling (`file.txt/`,
/// `file.txt/.`, the Windows-authored `sub\file.txt\`) heals to
/// the entry it names when that entry exists: stat'ing the
/// spelled form fails with ENOTDIR, which every read-side caller
/// folded into "missing" — IF FILE EXISTS took the ELSE branch
/// and COPY FILE silently copied nothing for a file that was
/// right there. The spelled form still wins whenever it names a
/// real entry (a directory's `dir/`, a directory symlink's
/// `link/`, a literal backslash-named file), so healing never
/// turns a directory spelling into a file spelling, and a
/// missing path stays verbatim. A write target
/// ([`resolve_for_write`]) never heals: a trailing separator
/// there may mean a directory, and healing it would silently
/// create the stripped file instead of erroring.
pub(crate) fn resolve_existing(path: &str) -> Cow<'_, str> {
    resolve(path, false)
}

/// Resolve a path that is about to be written (COPY FILE target),
/// where the file itself usually does not exist yet: the translated
/// spelling is used so the copy lands in `sub\` instead of creating
/// a literal `sub\dst.txt` file in the working directory — and when
/// `sub\` does not exist either, the copy errors like the specified
/// `File.Copy` instead of silently creating that literal file.
pub(crate) fn resolve_for_write(path: &str) -> Cow<'_, str> {
    resolve(path, true)
}

/// Why a write/delete target path would not survive the Windows
/// file namespace verbatim, or `None` when it would. A reserved
/// device stem (`CON`, `PRN`, `AUX`, `NUL`, `CONIN$`, `CONOUT$`,
/// `COM1`–`COM9`, `LPT1`–`LPT9`, including the superscript-digit
/// spellings `COM¹`–`COM³` / `LPT¹`–`LPT³`; the stem is taken
/// before the first dot, trailing spaces stripped, so an extension
/// does not rescue it) names a device in every directory: writing
/// there discards the bytes (`NUL`), shows them on the console
/// (`CON`) or sends them to a port, and reports success for a file
/// that was never created. A `:` in a component addresses an
/// alternate data stream, so the write lands in an invisible
/// stream of the host file (and a delete removes only the stream)
/// while the named file is untouched. A trailing space or dot is
/// stripped, silently writing/deleting the stripped name instead
/// of the spelled one. Every component is checked, so a reserved
/// or mangled directory component is flagged too; the drive prefix
/// (`C:`), the UNC server/share components and the device /
/// extended-length namespace prefixes (`\\.\`, `\\?\`, including
/// their `UNC\server\share` and drive forms) are not file names
/// and never trip the check, and `.` / `..` stay navigation.
///
/// Pure spelling logic, compiled everywhere so it is unit-testable
/// off Windows; callers apply it only on Windows, where these
/// spellings are mangled — on Linux/macOS they are ordinary file
/// names and must stay legal. Read targets are deliberately not
/// checked: reading a device or a stream can be exactly what a
/// macro means, and a missing one errors from the OS on its own.
pub fn windows_mangled_write_path(path: &str) -> Option<&'static str> {
    let rest = windows_file_name_components(path.as_bytes());
    for component in rest.split(|b| matches!(b, b'\\' | b'/')) {
        if component.is_empty() || component == b"." || component == b".." {
            continue;
        }
        if component.contains(&b':') {
            return Some("contains ':' (an alternate-data-stream separator on Windows)");
        }
        if windows_reserved_device_component(component) {
            return Some("uses a reserved Windows device name (such as CON, NUL or COM1)");
        }
        if matches!(component.last(), Some(b' ') | Some(b'.')) {
            return Some("ends with a space or dot (stripped by Windows)");
        }
    }
    None
}

/// The part of a Windows path spelling that holds file-name
/// components, with any drive / UNC / namespace prefix removed
/// (see [`windows_mangled_write_path`]). Both separators count
/// everywhere, including a mixed `\/` UNC prefix, as they do in
/// Win32 path normalisation. In the `\\.\` device and `\\?\`
/// extended-length namespaces the remainder is itself a drive
/// spelling (`\\.\C:\...`, whose colon is not a stream
/// separator), a UNC spelling (`\\?\UNC\server\share\...`,
/// whose server/share are not file names), or a device/volume
/// name (`\\.\NUL`, `\\.\Volume{...}\...`), which stays a
/// checked component so an explicit device target still flags —
/// along with every component after it.
///
/// The `GLOBALROOT` spelling of the NT object root is parsed the
/// same way, so its file spellings are not refused for their
/// prefix parts: `GLOBALROOT\Device\Mup\server\share\...`
/// (likewise the `LanmanRedirector` / `WebDavRedirector` devices,
/// with an optional `;provider` / `;session` component) skips
/// the server/share like a UNC path, and the DosDevices aliases
/// (`GLOBALROOT\??\...`, `GLOBALROOT\DosDevices\...`,
/// `GLOBALROOT\Global??\...`, a per-session
/// `GLOBALROOT\Sessions\0\DosDevices\<logon>\...`, and the
/// bare `Global\...` alias) hand their remainder back to the
/// drive/UNC/device rules above. Every other `GLOBALROOT\...`
/// remainder — a volume device (`Device\HarddiskVolume1\...`),
/// `SystemRoot\...`, an unknown root object — stays checked
/// whole, so a reserved, stream or trailing-dot/space component
/// under it still flags. Only the exact prefix spellings (case
/// aside) are skipped: `GLOBALROOT.`, `Device.` or `Mup.` stays
/// a checked component and flags for its trailing dot instead
/// of opening the server/share skip.
///
/// Byte-wise and host-independent (the prefix spellings are
/// ASCII, distinct in UTF-8 and in the WTF-8 encoding `OsStr`
/// uses on Windows), so the store writers' `&Path` guard in
/// `settings_store` shares this parse instead of a host `Path`
/// component walk — which treats `\` as an ordinary character
/// off Windows and leaves namespace prefix parts (`GLOBALROOT`,
/// a redirector server/share, a DosDevices drive) as ordinary
/// components on Windows.
pub(crate) fn windows_file_name_components(path: &[u8]) -> &[u8] {
    fn split_first(s: &[u8]) -> (&[u8], &[u8]) {
        match s.iter().position(|b| matches!(b, b'\\' | b'/')) {
            Some(at) => (&s[..at], &s[at + 1..]),
            None => (s, b""),
        }
    }
    fn drive_prefix(s: &[u8]) -> bool {
        s.len() >= 2 && s[0].is_ascii_alphabetic() && s[1] == b':'
    }
    fn skip_server_share(s: &[u8]) -> &[u8] {
        split_first(split_first(s).1).1
    }
    fn is_dos_devices_alias(head: &[u8]) -> bool {
        head == b"??"
            || head.eq_ignore_ascii_case(b"DosDevices")
            || head.eq_ignore_ascii_case(b"Global??")
            || head.eq_ignore_ascii_case(b"Global")
    }
    /// Remainder inside a namespace prefix: the DosDevices
    /// directory (the `\\.\` / `\\?\` namespace itself, or a
    /// `GLOBALROOT` alias of it), where a drive or UNC spelling
    /// sheds its prefix, an alias component (`??`, `DosDevices`,
    /// `Global??`, `Global`, `GLOBALROOT`) is followed, and
    /// anything else is a device/volume name that stays checked;
    /// or under `GLOBALROOT\` (the NT object root), where only
    /// the redirector devices and the DosDevices aliases shed a
    /// prefix and everything else stays checked whole.
    ///
    /// Iterative, not recursive: a hand-edited macro target can
    /// repeat an alias component (`??\`, `GLOBALROOT\??\`,
    /// ...) arbitrarily many times, and recursing per component
    /// overflowed the playback thread's stack and aborted the
    /// whole process instead of returning a verdict.
    fn namespace_components(mut s: &[u8]) -> &[u8] {
        #[derive(Clone, Copy, PartialEq)]
        enum Namespace {
            DosDevices,
            GlobalRoot,
        }
        let mut namespace = Namespace::DosDevices;
        loop {
            match namespace {
                Namespace::DosDevices => {
                    if drive_prefix(s) {
                        return &s[2..];
                    }
                    let (head, after_head) = split_first(s);
                    if head.eq_ignore_ascii_case(b"UNC") {
                        return skip_server_share(after_head);
                    } else if head.eq_ignore_ascii_case(b"GLOBALROOT") {
                        s = after_head;
                        namespace = Namespace::GlobalRoot;
                    } else if is_dos_devices_alias(head) {
                        s = after_head;
                    } else {
                        return s;
                    }
                }
                Namespace::GlobalRoot => {
                    let (head, after_head) = split_first(s);
                    if head.eq_ignore_ascii_case(b"Device") {
                        let (device, after_device) = split_first(after_head);
                        if device.eq_ignore_ascii_case(b"Mup")
                            || device.eq_ignore_ascii_case(b"LanmanRedirector")
                            || device.eq_ignore_ascii_case(b"WebDavRedirector")
                        {
                            // An optional `;provider` / `;session`
                            // selector sits between the redirector
                            // and the server/share it then names.
                            let (selector, after_selector) = split_first(after_device);
                            let server_share = if selector.starts_with(b";") {
                                after_selector
                            } else {
                                after_device
                            };
                            return skip_server_share(server_share);
                        }
                        return s;
                    }
                    if head.eq_ignore_ascii_case(b"Sessions") {
                        // `Sessions\<session>\DosDevices\<logon>\...`
                        // is that logon session's DosDevices
                        // directory.
                        let (_session, after_session) = split_first(after_head);
                        let (dos_devices, after_dos_devices) = split_first(after_session);
                        if dos_devices.eq_ignore_ascii_case(b"DosDevices") {
                            let (_logon, after_logon) = split_first(after_dos_devices);
                            s = after_logon;
                            namespace = Namespace::DosDevices;
                            continue;
                        }
                        return s;
                    }
                    if is_dos_devices_alias(head) {
                        s = after_head;
                        namespace = Namespace::DosDevices;
                    } else {
                        return s;
                    }
                }
            }
        }
    }
    if path.len() >= 2 && matches!(path[0], b'\\' | b'/') && matches!(path[1], b'\\' | b'/') {
        let (first, remainder) = split_first(&path[2..]);
        if first == b"." || first == b"?" {
            namespace_components(remainder)
        } else {
            // UNC: skip the share; `first` was the server.
            split_first(remainder).1
        }
    } else if drive_prefix(path) {
        // Drive prefix, absolute (`C:\...`) or drive-relative
        // (`C:...`): its colon is not a stream separator.
        &path[2..]
    } else {
        path
    }
}

/// Whether one path component is a reserved Windows device name
/// (see [`windows_mangled_write_path`]). Byte-wise is exact: the
/// stems are ASCII apart from the superscript digits, whose UTF-8
/// encoding (`C2 B9`/`B2`/`B3`) is also their WTF-8 encoding in a
/// Windows `OsStr`. `COM0`/`LPT0` and two-digit ports (`COM10`)
/// are not reserved and pass, as do longer stems (`CONSOLE`).
fn windows_reserved_device_component(component: &[u8]) -> bool {
    let bytes = component;
    let stem_end = bytes.iter().position(|&b| b == b'.').unwrap_or(bytes.len());
    let mut stem = &bytes[..stem_end];
    while matches!(stem.last(), Some(b' ')) {
        stem = &stem[..stem.len() - 1];
    }
    if [&b"CON"[..], b"PRN", b"AUX", b"NUL", b"CONIN$", b"CONOUT$"]
        .iter()
        .any(|reserved| stem.eq_ignore_ascii_case(reserved))
    {
        return true;
    }
    let port_prefix = stem.len() >= 3
        && (stem[..3].eq_ignore_ascii_case(b"COM") || stem[..3].eq_ignore_ascii_case(b"LPT"));
    port_prefix
        && ((stem.len() == 4 && matches!(stem[3], b'1'..=b'9'))
            || (stem.len() == 5 && stem[3] == 0xC2 && matches!(stem[4], 0xB9 | 0xB2 | 0xB3)))
}

/// Whether some separator-terminated prefix of a write target is
/// an existing directory whose final `/`-component contains a
/// backslash — the literal backslash-named parent folder that
/// keeps the spelled form (see the `for_write` arm of
/// [`resolve`]).
///
/// One pass, tracking only whether the current component has
/// seen a backslash: the scan this replaces re-derived the final
/// component with `rsplit('/')` and stat'ed the prefix at every
/// separator, so a destination carrying many backslashes (one
/// macro line can be megabytes) cost quadratic rescanning plus a
/// stat copying an ever-longer prefix per separator — a 64 KiB
/// destination already took ~0.3 s and a 1 MiB one over a
/// minute, all inside COPY FILE after its entry stop check, so
/// the stop hotkey appeared dead. Prefixes only grow along the
/// scan, and a prefix longer than any Unix `PATH_MAX` (4096 on
/// Linux, less on macOS) can never stat as a directory — the
/// syscall itself refuses it with ENAMETOOLONG — so the scan
/// stops there instead of stat'ing prefixes that could only
/// fail. That bounds both the pass and the number of stats
/// regardless of the destination's length, with the same
/// verdict the unbounded scan reached.
#[cfg_attr(windows, allow(dead_code))]
fn literal_backslash_parent_dir(base: &str, is_dir: &dyn Fn(&str) -> bool) -> bool {
    const MAX_STATABLE_PREFIX: usize = 4096;
    // Byte-wise is exact: both separators are ASCII and never
    // occur inside a multi-byte UTF-8 sequence.
    let mut component_has_backslash = false;
    for (at, &byte) in base.as_bytes().iter().enumerate() {
        if at > MAX_STATABLE_PREFIX {
            break;
        }
        match byte {
            b'\\' => {
                // The prefix excludes this separator, so only a
                // backslash earlier in the component counts.
                if component_has_backslash && is_dir(&base[..at]) {
                    return true;
                }
                component_has_backslash = true;
            }
            b'/' => {
                if component_has_backslash && is_dir(&base[..at]) {
                    return true;
                }
                component_has_backslash = false;
            }
            _ => {}
        }
    }
    false
}

fn resolve(path: &str, for_write: bool) -> Cow<'_, str> {
    if literal_entry_exists(path) {
        return Cow::Borrowed(path);
    }
    // Quoted/padded paste spelling: the intended path is the
    // unquoted one (the literal spelling named nothing above).
    let candidate = unquote_pasted_path(path);
    // The unquoted literal spelling still wins over the `\` -> `/`
    // translation below when it names a real entry: a quoted
    // `"sub\file.txt"` naming a literal backslash-named file must
    // not read (or, for a write target, overwrite) `sub/file.txt`.
    if literal_entry_exists(&candidate) {
        return candidate;
    }
    // Trailing-separator spelling of an existing entry
    // (`file.txt/`, `file.txt/.`): the spelled form named
    // nothing above (ENOTDIR for a non-directory), so the healed
    // form is the named entry — including a dangling symlink or
    // a socket/FIFO, which `symlink_metadata` still sees. Only
    // when the healed entry exists: a missing path stays
    // verbatim, and a directory spelling never reaches here
    // (it named a real entry above). Read-side only; a write
    // target keeps its spelling (see `resolve_existing`).
    // Before the `\` -> `/` translation, so a literal
    // backslash-named file spelled with a trailing `/`
    // (`sub\file.txt/`) still wins over its translated sibling.
    if !for_write {
        let healed = heal_trailing_separator(&candidate);
        if healed.len() != candidate.len() && literal_entry_exists(healed) {
            return Cow::Owned(healed.to_string());
        }
    }
    #[cfg(windows)]
    {
        let _ = for_write;
        candidate
    }
    #[cfg(not(windows))]
    {
        let base: &str = &candidate;
        if !base.contains('\\') {
            return candidate;
        }
        let translated = base.replace('\\', "/");
        if for_write {
            // A literal parent directory whose own name contains a
            // backslash (`a\b\new.txt` under a real `a\b` folder) is
            // a genuine Unix spelling; keep it. Any other write target
            // translates even when the translated parent is missing, so
            // the copy fails with DirectoryNotFound like the specified
            // `File.Copy` instead of creating a literal backslash file.
            // `Path::parent` cannot find that folder: on Unix the whole
            // `lit\dir\new.txt` tail is one component, so the parent is
            // the fixture directory. Scan every prefix ending at a
            // separator instead — a prefix that really is a directory
            // and whose final `/`-component contains a backslash is
            // the literal folder (`lit\dir`, `a\b\c`, `/x/lit\dir`).
            // Bounded single pass: see `literal_backslash_parent_dir`.
            let literal_parent_is_backslash_dir =
                literal_backslash_parent_dir(base, &|prefix| Path::new(prefix).is_dir());
            return if literal_parent_is_backslash_dir {
                candidate
            } else {
                Cow::Owned(translated)
            };
        }
        // `symlink_metadata`, not `exists`: a dangling symlink in
        // the translated spelling is still the named entry, like
        // the literal spelling above.
        if literal_entry_exists(&translated) {
            return Cow::Owned(translated);
        }
        // Windows-authored trailing backslash (`sub\file.txt\`):
        // it translates to `sub/file.txt/`, which stat's as
        // ENOTDIR and named no entry above; heal the translated
        // form the same way as the spelled form.
        let healed = heal_trailing_separator(&translated);
        if healed.len() != translated.len() && literal_entry_exists(healed) {
            Cow::Owned(healed.to_string())
        } else {
            candidate
        }
    }
}

/// Expand the environment spellings in an `OPEN FILE` target for a
/// Unix launcher: a leading `~/` (or a bare `~`), `$VAR` / `${VAR}`
/// and the Windows `%VAR%` form `ShellExecuteW` would have expanded.
/// Only variables that are actually defined expand — an undefined
/// `%NOPE%` / `$NOPE` stays literal, exactly as
/// `ExpandEnvironmentStrings` leaves it — and a literal path that
/// already exists wins untouched, like the `\` translation above (a
/// real directory named `$HOME` keeps working). The Windows
/// spellings `%USERPROFILE%` and `%TEMP%`/`%TMP%`, which have no
/// same-named Unix variable, map to `$HOME` and `$TMPDIR` (or
/// `/tmp`) when the variable itself is undefined, so a shared macro
/// opening a document under the profile or temp folder still lands
/// somewhere sensible. Compiled everywhere so it is unit-testable
/// off Unix; only the Linux/macOS backends call it (on Windows the
/// shell expands `%VAR%` and `$VAR`/`~` are literal there).
#[cfg_attr(windows, allow(dead_code))]
pub(crate) fn expand_open_file_path(path: &str) -> Cow<'_, str> {
    if literal_entry_exists(path) {
        return Cow::Borrowed(path);
    }
    // A quoted/padded target (`"%USERPROFILE%\notes.txt"`,
    // `"https://…"`, `"notepad"`) unwraps before the scheme check
    // and expansion below; the literal spelling named nothing.
    let candidate = unquote_pasted_path(path);
    // The unquoted literal spelling still wins over expansion when
    // it names a real entry (a quoted `"$HOME"` file), like the
    // raw spelling above.
    if literal_entry_exists(&candidate) {
        return candidate;
    }
    let path: &str = &candidate;
    // A URL target (`https://…?a=$HOME`, `mailto:…?subject=%HOME%`)
    // is data for the scheme handler, not a path spelling: the
    // `$`/`%` in its query must not expand, exactly as
    // `expand_open_url` already guarded the `://` form for
    // `OPEN WEBSITE`. `OPEN FILE` reaches the same launchers with
    // the same targets, so it needs the same guard.
    if url_scheme(path).is_some() {
        return candidate;
    }
    match expand_spellings(path, Tilde::LeadingOnly, &env_expansion_lookup()) {
        Cow::Borrowed(_) => candidate,
        Cow::Owned(expanded) => Cow::Owned(expanded),
    }
}

/// The scheme of a URL-shaped launch target, or `None` for a path.
/// Two shapes count: hierarchical (`https://…`, `file:///…`) and
/// opaque (`mailto:…`, `tel:…`, `data:text/plain,…`,
/// `custom:open/item` — a valid scheme of at least two characters
/// with the colon before any path separator, slashes after it
/// included, with or without a query/fragment). A Windows drive
/// spelling `C:\tools\app.exe`, a drive-relative `C:notes.txt`
/// (a one-letter "scheme" is a drive) and a relative path with a
/// colon in a later component (`docs/a:b`, `docs/a:b/c`) stay
/// paths: their colon is not scheme-shaped. A colon cannot appear
/// in a Windows file name at all, so `ab:cd/ef.txt` handed to the
/// shell is protocol dispatch, not a file; on Unix a literal entry
/// of that spelling still wins in the callers (the expansion and
/// launch-plan literal checks run first), so a real colon-named
/// file keeps opening. Without the slash forms the query's or
/// fragment's `$VAR`/`%VAR%` expanded and the target absolutised
/// against the cwd instead of reaching the scheme handler.
/// Compiled everywhere so it is unit-testable off Unix; the
/// Linux/macOS launchers use it to hand the target to the scheme
/// handler verbatim instead of absolutising it against the cwd.
#[cfg_attr(windows, allow(dead_code))]
pub(crate) fn url_scheme(target: &str) -> Option<&str> {
    let (scheme, rest) = target.split_once(':')?;
    let valid_scheme = scheme.len() >= 2
        && scheme
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic())
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
    let url_shaped = match rest.strip_prefix("//") {
        Some(after) => !after.is_empty(),
        None => {
            // Opaque form: slashes in the pre-query/fragment head
            // are URL structure (`custom:open/item`,
            // `data:text/plain,…`), but the head must still look
            // like one — a backslash in it, or whitespace alongside
            // a slash, is ordinary in a hand-typed path and never
            // in a URL, so that spelling stays a path. The guards
            // scope to the head: a backslash or space inside the
            // query/fragment (`?subject=a\b $HOME`) is handler
            // data and must not demote the target to a path whose
            // `$VAR`/`%VAR%` then expands.
            let head = rest.split(['?', '#']).next().unwrap_or(rest);
            !rest.is_empty()
                && !head.contains('\\')
                && (!head.contains('/') || !head.chars().any(char::is_whitespace))
        }
    };
    (valid_scheme && url_shaped).then_some(scheme)
}

/// Expand the environment spellings in an `OPEN FILE` arguments
/// string, before the quote-aware split: `ShellExecuteW` expands
/// `%VAR%` in the parameters too, and a Unix user typing
/// `$HOME/file.txt` or a word-leading `~/file.txt` means the
/// expanded path, not a literal `$`/`~` argument. Expansion runs
/// before splitting, so a value containing spaces splits unless the
/// macro quoted it (`"%USERPROFILE%\a b.txt"`), matching the
/// Windows command-line parsing; a quoted `~/…` does not expand
/// (shell rule), while quoted `$VAR`/`%VAR%` do (Windows rule).
/// Undefined variables stay literal, so an argument that merely
/// contains a price or a regex (`$5`, `100%`) is untouched.
#[cfg_attr(windows, allow(dead_code))]
pub(crate) fn expand_open_file_arguments(arguments: &str) -> Cow<'_, str> {
    expand_spellings(arguments, Tilde::WordLeading, &env_expansion_lookup())
}

/// Expand the environment spellings in an `OPEN WEBSITE` target
/// that is really a local path (`~/page.html`,
/// `%USERPROFILE%\page.html` — `ShellExecuteW` expands and opens
/// the file). A target with a scheme (`https://…?a=$HOME`) is
/// returned verbatim: `$`/`%` in a URL query are data, not
/// spellings to expand. A local target also gets the `\` -> `/`
/// separator resolution `OPEN FILE` applies after expansion:
/// without it the expanded `%USERPROFILE%\page.html` reached the
/// Unix launcher as a literal backslash-named file and missed,
/// even though the intended file existed.
#[cfg_attr(windows, allow(dead_code))]
pub(crate) fn expand_open_url(url: &str) -> Cow<'_, str> {
    // A quoted URL (`"https://…"`) unwraps like a quoted path;
    // a literal entry of that spelling still wins inside
    // `expand_open_file_path`.
    let candidate = if literal_entry_exists(url) {
        Cow::Borrowed(url)
    } else {
        unquote_pasted_path(url)
    };
    // Same scheme test as `OPEN FILE`: a local path merely
    // containing `://` in a later component (`/srv/a://b/$HOME`)
    // is still a local path whose spellings expand.
    if url_scheme(&candidate).is_some() {
        return candidate;
    }
    let expanded = match expand_open_file_path(&candidate) {
        Cow::Borrowed(_) => candidate,
        Cow::Owned(expanded) => Cow::Owned(expanded),
    };
    // Same separator resolution as the `OPEN FILE` callers apply
    // after expansion (see the doc above): the literal spelling
    // still wins when it names a real entry, and a target missing
    // in both spellings stays verbatim.
    let resolved = resolve_existing(&expanded);
    if matches!(resolved, Cow::Owned(_)) {
        Cow::Owned(resolved.into_owned())
    } else {
        expanded
    }
}

/// Why an `OPEN WEBSITE` target must not reach the launcher, if it
/// carries control characters. A NUL truncates the target at the
/// Windows shell boundary (the wide string is read up to the NUL),
/// so the shell would open a different target than the macro
/// shows, and no path or URL can contain one. Other control
/// characters in a URL-shaped target are likewise unsafe to hand
/// on verbatim: browsers strip tab/newline while parsing, so
/// `https://good.example<TAB>@evil.example` navigates to the evil
/// host while the command list shows the good one. A schemeless
/// local path keeps its other control characters — a tab is a
/// legal Unix file-name character and the launcher receives it as
/// one argument. The message never echoes the target: it can be
/// arbitrarily long and the controls are invisible anyway.
pub fn open_url_control_char_error(url: &str) -> Option<&'static str> {
    if url.contains('\0') {
        return Some("the address contains a NUL character");
    }
    // Judge the spelling the launcher will actually receive:
    // playback unwraps a quoted/padded paste spelling before
    // launching, so `"https://good.example<TAB>@evil.example"`
    // must not slip past as a schemeless local path.
    let candidate = unquote_pasted_path(url);
    if url_scheme(&candidate).is_some() && candidate.chars().any(char::is_control) {
        return Some("the address contains control characters");
    }
    None
}

/// Why an `OPEN WEBSITE` target must not reach the launcher: the
/// control characters of [`open_url_control_char_error`], or an
/// empty target. An empty middle field from a hand-edited macro
/// (or a whitespace/quoted-empty paste spelling, which unwraps to
/// nothing) can only fail at the launcher, where it surfaced as a
/// generic launcher exit indistinguishable from a missing
/// handler; refusing it up front names the actual problem, like
/// the `OPEN FILE` guard below. A literal entry of the spelled
/// form still wins — a Unix file really named with spaces or
/// quotes keeps opening, as everywhere else here.
pub(crate) fn open_url_launch_error(url: &str) -> Option<&'static str> {
    open_url_launch_error_with(url, &literal_entry_exists)
}

fn open_url_launch_error_with(
    url: &str,
    literal_exists: &dyn Fn(&str) -> bool,
) -> Option<&'static str> {
    if unquote_pasted_path(url).is_empty() && !literal_exists(url) {
        return Some("the address is empty");
    }
    open_url_control_char_error(url)
}

/// Whether an `OPEN FILE` / `OPEN WEBSITE` target that has
/// already been through environment expansion names nothing: a
/// spelling like `$EMPTY` / `%EMPTY%` (a defined-but-empty
/// variable) expands to `""`, and one expanding to whitespace
/// only is the same unlaunchable target the pre-expansion guards
/// refuse — except that the elevated Linux arm spawned `pkexec`
/// for it and reported a successful checked launch. A literal
/// entry of the expanded spelling (a file really named with
/// spaces) still wins. Only the Linux/macOS backends expand
/// spellings, so only they call it (on Windows the shell expands
/// `%VAR%` itself and fails an empty target synchronously).
#[cfg_attr(windows, allow(dead_code))]
pub(crate) fn expanded_launch_target_is_empty(target: &str) -> bool {
    target.trim().is_empty() && !literal_entry_exists(target)
}

/// Why an `OPEN FILE` launch must not reach the platform launcher,
/// if the path is empty, the path or the arguments carry a NUL, or
/// the path is a URL-shaped target carrying other control
/// characters. An empty path (a hand-edited macro's empty middle
/// field, or a whitespace/quoted-empty paste spelling) can only
/// fail at spawn — and on the elevated Linux arm it did not even
/// do that synchronously: `pkexec` spawned and the checked launch
/// reported success for a target that cannot exist, so Test
/// launch showed success and playback queued no warning. A
/// literal entry of the spelled form (a file really named with
/// spaces or quotes) still wins. Both fields
/// are middle fields in the macro file, so an interior NUL from a
/// hand-edited file (or a paste into the edit dialog) round-trips
/// into playback. No path or argument can contain one: the Unix
/// spawn APIs reject it, and the Windows shell reads its wide
/// strings only up to the NUL, so it would launch the truncated
/// prefix — a different program, or the right program with
/// truncated parameters — than the macro shows, elevated when the
/// command asks for that. A scheme target dispatches to its handler
/// exactly as `OPEN WEBSITE` does, so it needs that command's
/// control-character guard too: browsers strip a tab while parsing,
/// turning `https://good.example<TAB>@evil.example` into a visit to
/// the evil host with the good one as userinfo, while the command
/// list shows the good one. Other control characters in a local
/// path stay allowed: a tab is a legal Unix file-name character and
/// reaches the launcher as one argument, and a literal entry of the
/// URL-shaped spelling still wins over scheme dispatch (see
/// [`expand_open_file_path`]), so it is not refused either. The
/// message never echoes the value: it can be arbitrarily long and
/// the controls are invisible anyway.
pub fn open_file_launch_error(path: &str, arguments: &str) -> Option<&'static str> {
    open_file_launch_error_with(path, arguments, &literal_entry_exists)
}

fn open_file_launch_error_with(
    path: &str,
    arguments: &str,
    literal_exists: &dyn Fn(&str) -> bool,
) -> Option<&'static str> {
    if path.contains('\0') {
        return Some("the path contains a NUL character");
    }
    // Judge the spelling the launcher will actually receive:
    // playback unwraps a quoted/padded paste spelling before
    // launching, so `"https://good.example<TAB>@evil.example"`
    // must not slip past as a schemeless local path, and a
    // whitespace/quoted-empty spelling is the empty target.
    let candidate = unquote_pasted_path(path);
    if candidate.is_empty() && !literal_exists(path) {
        return Some("the path is empty");
    }
    if arguments.contains('\0') {
        return Some("the arguments contain a NUL character");
    }
    if url_scheme(&candidate).is_some()
        && candidate.chars().any(char::is_control)
        && !literal_exists(path)
        && !literal_exists(&candidate)
    {
        return Some("the path contains control characters");
    }
    None
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tilde {
    /// Only at the very start of the string (a path target).
    LeadingOnly,
    /// At the start of any unquoted word (an arguments string).
    WordLeading,
}

/// Look up `name` for expansion. `percent` marks the `%VAR%`
/// spelling: Windows variable names are case-insensitive, so
/// `%home%` finds `HOME` and `%mixedcase%` finds a variable actually
/// defined as `MixedCase`, and the profile/temp aliases apply only
/// when no same-named (in any case) variable is defined. `$VAR` is
/// the Unix spelling and stays case-sensitive, like the shell. A
/// defined-but-empty variable expands to nothing — except the
/// base-directory spellings (`HOME`/`TMPDIR` in either form — any
/// case in the `%VAR%` form, exact case only in the `$VAR` form,
/// where `$home` is a distinct ordinary Unix variable — and
/// the Windows `%USERPROFILE%`/`%TEMP%`/`%TMP%`), whose value is
/// only usable as an absolute directory: an empty value turned
/// `~/x`'s cousins `$HOME/x`, `%USERPROFILE%\x` and `%TMP%\x`
/// into `/x`, a root-relative path naming a different file, and a
/// relative value (`HOME=relative/path`, `TMPDIR=tmp`) made the
/// expansion resolve against whatever working directory the
/// surface that launched the macro happened to have, silently
/// naming a different file per surface. Those spellings stay
/// literal instead (the temp alias falls back to `/tmp`, exactly
/// as when `TMPDIR` is unset), so the caller reports the missing
/// literal target rather than opening the wrong file. An ordinary
/// variable keeps the shell's verbatim expansion, relative value
/// included. A non-UTF-8 value does not expand (the literal
/// spelling is kept rather than lossy-mangled, and no alias is
/// substituted for it).
#[cfg_attr(not(test), allow(dead_code))]
fn env_lookup(name: &str, percent: bool) -> Option<String> {
    lookup_in_snapshot(name, percent, &|key| std::env::var(key), &|| {
        std::rc::Rc::new(env_snapshot())
    })
}

/// The defined environment as `(case-folded name, name, value)`
/// triples, folded once when the snapshot is taken. A `%VAR%`
/// lookup that misses the exact name matches case-insensitively
/// against these; collecting and folding the whole environment
/// per lookup made an arguments/path string carrying many
/// distinct undefined spellings stall playback inside the
/// expansion (past the stop checks) — measured ~12 µs per
/// spelling against a 57-variable environment, so a megabyte of
/// `%name%` text cost seconds and a larger one minutes.
struct EnvSnapshot {
    entries: Vec<(String, String, Option<String>)>,
    /// Folded name -> indices into `entries`, each group sorted
    /// by the defined name, so a case-insensitive lookup is a
    /// hash probe instead of a scan of every defined name:
    /// distinct undefined spellings are not bounded by the
    /// environment, and scanning it per distinct spelling made
    /// a hand-edited line carrying many of them stall playback
    /// inside the expansion, past the stop checks.
    by_folded: std::collections::HashMap<String, Vec<usize>>,
}

impl EnvSnapshot {
    fn new(entries: Vec<(String, String, Option<String>)>) -> Self {
        let mut by_folded: std::collections::HashMap<String, Vec<usize>> =
            std::collections::HashMap::new();
        for (index, (folded, _, _)) in entries.iter().enumerate() {
            by_folded.entry(folded.clone()).or_default().push(index);
        }
        for group in by_folded.values_mut() {
            group.sort_by(|a, b| entries[*a].1.cmp(&entries[*b].1));
        }
        Self { entries, by_folded }
    }
}

fn env_snapshot() -> EnvSnapshot {
    EnvSnapshot::new(
        std::env::vars_os()
            .filter_map(|(key, value)| {
                let key = key.into_string().ok()?;
                Some((key.to_lowercase(), key, value.into_string().ok()))
            })
            .collect(),
    )
}

/// The lookup one spelling expansion resolves through: the
/// environment snapshot is taken lazily on the first `%VAR%`
/// exact-name miss and reused for every later spelling in the
/// same expansion, instead of re-collecting it per spelling.
/// Exact `$VAR`/`%VAR%` hits never take the snapshot.
fn env_expansion_lookup() -> impl Fn(&str, bool) -> Option<String> {
    let snapshot: std::cell::OnceCell<std::rc::Rc<EnvSnapshot>> = std::cell::OnceCell::new();
    move |name, percent| {
        lookup_in_snapshot(name, percent, &|key| std::env::var(key), &|| {
            std::rc::Rc::clone(snapshot.get_or_init(|| std::rc::Rc::new(env_snapshot())))
        })
    }
}

/// [`env_lookup`] against an injected environment, so the
/// unusable-`HOME`/`TMPDIR` rules are testable without mutating the
/// process environment (which parallel tests read, `TMPDIR`
/// included via `temp_dir`).
#[cfg_attr(not(test), allow(dead_code))]
fn lookup_in(
    name: &str,
    percent: bool,
    get: &dyn Fn(&str) -> Result<String, std::env::VarError>,
    vars: &dyn Fn() -> Vec<(String, Option<String>)>,
) -> Option<String> {
    lookup_in_snapshot(name, percent, get, &|| {
        std::rc::Rc::new(EnvSnapshot::new(
            vars()
                .into_iter()
                .map(|(key, value)| (key.to_lowercase(), key, value))
                .collect(),
        ))
    })
}

/// [`lookup_in`] against a snapshot provider, invoked only when a
/// `%VAR%` spelling misses its exact name and needs the
/// case-insensitive scan (see [`EnvSnapshot`]).
fn lookup_in_snapshot(
    name: &str,
    percent: bool,
    get: &dyn Fn(&str) -> Result<String, std::env::VarError>,
    snapshot: &dyn Fn() -> std::rc::Rc<EnvSnapshot>,
) -> Option<String> {
    // A base-directory spelling declines unless its value is an
    // absolute directory (see `env_lookup`); every other variable
    // expands verbatim, empty and relative values included. The
    // Windows profile/temp names are base directories only in the
    // `%VAR%` spelling: `$TEMP` is an ordinary Unix variable. The
    // same case rule applies to `HOME`/`TMPDIR`: `%home%` is the
    // Windows spelling of the base directory, but `$home` names a
    // distinct, case-sensitive Unix variable and expands verbatim
    // like any other ordinary variable.
    // Absolute means a leading `/`: only the Linux/macOS backends
    // call this, and a Windows drive spelling names nothing there.
    let usable = |name: &str, value: String| {
        let base_directory = if percent {
            ["HOME", "TMPDIR", "USERPROFILE", "TEMP", "TMP"]
                .iter()
                .any(|base| name.eq_ignore_ascii_case(base))
        } else {
            matches!(name, "HOME" | "TMPDIR")
        };
        (!base_directory || value.starts_with('/')).then_some(value)
    };
    match get(name) {
        Ok(value) => return usable(name, value),
        Err(std::env::VarError::NotUnicode(_)) => return None,
        Err(std::env::VarError::NotPresent) => {}
    }
    if !percent {
        return None;
    }
    // Case-insensitive match against the names actually defined:
    // checking only the upper-case form missed a variable defined
    // in mixed case (`MixedCase` referenced as `%MIXEDCASE%`), which
    // the shell would have found. A Unix environment can hold
    // several names that differ only in case (impossible on
    // Windows); prefer the upper-case form, then the first in
    // sorted order, so the choice is deterministic.
    // An already-lowercase ASCII name folds to itself; borrowing
    // it keeps the common undefined-spelling probe
    // allocation-free.
    let folded: Cow<'_, str> = if name.is_ascii() && !name.bytes().any(|b| b.is_ascii_uppercase()) {
        Cow::Borrowed(name)
    } else {
        Cow::Owned(name.to_lowercase())
    };
    let snapshot = snapshot();
    if let Some(group) = snapshot.by_folded.get(folded.as_ref()) {
        // Groups are pre-sorted by defined name (see
        // `EnvSnapshot::new`), so the first entry is the sorted
        // fallback and only the upper-case preference remains.
        let upper = name.to_uppercase();
        let chosen = group
            .iter()
            .map(|index| &snapshot.entries[*index])
            .find(|(_, key, _)| *key == upper)
            .unwrap_or(&snapshot.entries[group[0]]);
        return chosen.2.clone().and_then(|value| usable(name, value));
    }
    if name.eq_ignore_ascii_case("USERPROFILE") {
        get("HOME").ok().and_then(|home| usable("HOME", home))
    } else if name.eq_ignore_ascii_case("TEMP") || name.eq_ignore_ascii_case("TMP") {
        match get("TMPDIR") {
            Ok(value) if value.starts_with('/') => Some(value),
            // Empty or relative is as unusable as unset: the same
            // `/tmp` fallback, never the root-relative `\x` or a
            // working-directory-relative temp folder.
            Ok(_) | Err(std::env::VarError::NotPresent) => Some("/tmp".to_string()),
            Err(std::env::VarError::NotUnicode(_)) => None,
        }
    } else {
        None
    }
}

fn expand_spellings<'a>(
    input: &'a str,
    tilde: Tilde,
    lookup: &dyn Fn(&str, bool) -> Option<String>,
) -> Cow<'a, str> {
    let bytes = input.as_bytes();
    let mut out: Option<String> = None;
    let mut copied = 0usize;
    let mut in_quotes = false;
    let mut i = 0usize;
    // Each distinct (name, spelling form) resolves once per
    // expansion and repeats reuse the answer: the environment
    // cannot change mid-expansion, and re-resolving every
    // occurrence made a string repeating spellings (megabytes of
    // them in a hand-edited macro) stall playback inside the
    // expansion, past the stop checks. One map per spelling
    // form, probed by borrowed name, with the answer shared
    // behind an `Rc`: a repeat occurrence allocates neither a
    // probe key nor a value clone, so allocation tracks the
    // distinct spellings, not the occurrences.
    let mut resolved_percent: std::collections::HashMap<String, Option<std::rc::Rc<String>>> =
        std::collections::HashMap::new();
    let mut resolved_dollar: std::collections::HashMap<String, Option<std::rc::Rc<String>>> =
        std::collections::HashMap::new();
    macro_rules! resolve {
        ($name:expr, $percent:expr) => {{
            let name: &str = $name;
            let resolved = if $percent {
                &mut resolved_percent
            } else {
                &mut resolved_dollar
            };
            match resolved.get(name) {
                Some(answer) => answer.clone(),
                None => {
                    let answer = lookup(name, $percent).map(std::rc::Rc::new);
                    resolved.insert(name.to_string(), answer.clone());
                    answer
                }
            }
        }};
    }
    // Append the literal run before `at`, then `replacement`.
    macro_rules! emit {
        ($at:expr, $replacement:expr) => {{
            let buf = out.get_or_insert_with(String::new);
            buf.push_str(&input[copied..$at]);
            buf.push_str($replacement);
        }};
    }
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                // Same backslash rules as the argument split that
                // runs after expansion: a quote preceded by an odd
                // run of backslashes is a literal quote and does
                // not end the quoted span, an even run (`\\"`, the
                // quoted-path-ending-in-a-backslash spelling) does.
                let backslashes = input[..i].bytes().rev().take_while(|b| *b == b'\\').count();
                if backslashes % 2 == 0 {
                    in_quotes = !in_quotes;
                }
                i += 1;
            }
            // Word boundaries are space/tab only, matching the
            // argument split that runs after expansion: a vertical
            // tab or form feed inside an argument does not start a
            // new word there, so a tilde after one is data.
            b'~' if !in_quotes
                && (i == 0
                    || (tilde == Tilde::WordLeading && matches!(bytes[i - 1], b' ' | b'\t')))
                && (i + 1 == bytes.len()
                    || matches!(bytes[i + 1], b'/' | b'\\')
                    || (tilde == Tilde::WordLeading && matches!(bytes[i + 1], b' ' | b'\t'))) =>
            {
                match resolve!("HOME", false) {
                    Some(home) if !home.is_empty() => {
                        emit!(i, &home);
                        i += 1;
                        copied = i;
                    }
                    _ => i += 1,
                }
            }
            b'$' => {
                let (name, end) = if bytes.get(i + 1) == Some(&b'{') {
                    let start = i + 2;
                    let mut j = start;
                    while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_')
                    {
                        j += 1;
                    }
                    if j > start
                        && (bytes[start].is_ascii_alphabetic() || bytes[start] == b'_')
                        && bytes.get(j) == Some(&b'}')
                    {
                        (Some(&input[start..j]), j + 1)
                    } else {
                        (None, i + 1)
                    }
                } else {
                    let start = i + 1;
                    let mut j = start;
                    while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_')
                    {
                        j += 1;
                    }
                    if j > start && (bytes[start].is_ascii_alphabetic() || bytes[start] == b'_') {
                        (Some(&input[start..j]), j)
                    } else {
                        (None, i + 1)
                    }
                };
                match name.and_then(|name| resolve!(name, false).map(|value| (value, end))) {
                    Some((value, end)) => {
                        emit!(i, &value);
                        i = end;
                        copied = i;
                    }
                    None => i += 1,
                }
            }
            b'%' => {
                // The candidate name runs to the next `%`: unlike
                // the shell's `$VAR`, a `%VAR%` name is not limited
                // to `[A-Za-z0-9_]` — defined names can contain
                // Unicode, `-`, `.` or spaces (`%ProgramFiles(x86)%`
                // already needed the parentheses), and the shell
                // expands those. A path separator, quote, `=` or
                // control character ends the candidate instead, so
                // two unrelated percents in a path/argument string
                // never pair up; an undefined candidate stays
                // literal and scanning resumes after the first `%`,
                // so `100% sure %HOME%` still expands `HOME`.
                let start = i + 1;
                let mut j = start;
                while j < bytes.len()
                    && bytes[j] != b'%'
                    && !matches!(bytes[j], b'/' | b'\\' | b'"' | b'=')
                    && !bytes[j].is_ascii_control()
                {
                    j += 1;
                }
                let value = if j > start && bytes.get(j) == Some(&b'%') {
                    resolve!(&input[start..j], true)
                } else {
                    None
                };
                match value {
                    Some(value) => {
                        emit!(i, &value);
                        i = j + 1;
                        copied = i;
                    }
                    None => i += 1,
                }
            }
            _ => i += 1,
        }
    }
    match out {
        Some(mut buf) => {
            buf.push_str(&input[copied..]);
            Cow::Owned(buf)
        }
        None => Cow::Borrowed(input),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn fixture(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("or-macro-path-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub").join("file.txt"), b"x").unwrap();
        dir
    }

    #[test]
    fn existing_and_missing_paths_are_verbatim() {
        let dir = fixture("verbatim");
        let plain = dir.join("sub").join("file.txt");
        assert_eq!(
            resolve_existing(plain.to_str().unwrap()),
            plain.to_str().unwrap()
        );
        // Neither spelling exists: verbatim, so the caller's
        // missing-file handling sees the authored string.
        let missing = format!("{}\\sub\\nope.txt", dir.display());
        assert_eq!(resolve_existing(&missing), missing);
        assert_eq!(resolve_existing("relative\\nope.txt"), "relative\\nope.txt");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quoted_and_padded_paths_resolve_to_the_intended_file() {
        // Regression: a path pasted in the "copy as path" spelling
        // (`"C:\\dir\\file.txt"`, quotes included) or with stray
        // leading/trailing spaces was stored verbatim by the edit
        // dialogs and then missed at playback, silently. The
        // unquoted/trimmed spelling is the intended file.
        let dir = fixture("quoted");
        let plain = dir.join("sub").join("file.txt");
        let plain = plain.to_str().unwrap();
        assert_eq!(resolve_existing(&format!("\"{plain}\"")), plain);
        assert_eq!(resolve_existing(&format!("  {plain}  ")), plain);
        assert_eq!(resolve_existing(&format!(" \"{plain}\" ")), plain);
        // Windows-separator spelling inside the quotes still
        // translates on Unix.
        let win = format!("\"{}\\sub\\file.txt\"", dir.display());
        assert_eq!(resolve_existing(&win), plain);
        // A write target strips the same way instead of creating
        // a literal quoted file name.
        let dest = format!("\"{}/sub/new.txt\"", dir.display());
        assert_eq!(
            resolve_for_write(&dest),
            format!("{}/sub/new.txt", dir.display())
        );
        // Only a quote pair wrapping the whole path strips: a
        // quote inside the name is data and stays.
        let inner = format!("\"{plain}\"x\"");
        assert_eq!(resolve_existing(&inner), inner);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn literal_quoted_or_padded_file_wins_over_stripping() {
        // A Unix file really named with surrounding quotes/spaces
        // keeps working: the literal spelling wins when it exists.
        let dir = fixture("quoted-literal");
        let quoted = dir.join("\"file.txt\"");
        std::fs::write(&quoted, b"x").unwrap();
        let quoted = quoted.to_str().unwrap();
        assert_eq!(resolve_existing(quoted), quoted);
        let padded = dir.join(" file.txt ");
        std::fs::write(&padded, b"x").unwrap();
        let padded = padded.to_str().unwrap();
        assert_eq!(resolve_existing(padded), padded);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quoted_literal_backslash_file_wins_over_translation() {
        // Regression: the literal-wins check ran only on the raw
        // spelling, so a quoted/padded path whose unquoted literal
        // spelling names a real backslash-named file was translated
        // to the `/` spelling anyway — reading (or, for a COPY FILE
        // destination, overwriting) a different file than the one
        // named.
        let dir = fixture("quoted-literal-backslash");
        let literal = dir.join("sub\\file.txt");
        std::fs::write(&literal, b"literal").unwrap();
        let literal = literal.to_str().unwrap();
        assert_eq!(resolve_existing(&format!("\"{literal}\"")), literal);
        assert_eq!(resolve_existing(&format!("  {literal}  ")), literal);
        assert_eq!(resolve_for_write(&format!("\"{literal}\"")), literal);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn translated_dangling_symlink_is_the_named_entry() {
        // A dangling symlink is a real entry (see
        // `literal_entry_exists`): the translated spelling naming
        // one must win over the verbatim spelling naming nothing,
        // like the literal spelling does.
        let dir = fixture("translated-dangling");
        std::os::unix::fs::symlink(dir.join("gone.txt"), dir.join("sub").join("dangling")).unwrap();
        let authored = format!("{}\\sub\\dangling", dir.display());
        assert_eq!(
            resolve_existing(&authored),
            format!("{}/sub/dangling", dir.display())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn trailing_separator_spellings_resolve_to_the_named_entry() {
        // Regression: DELETE FILE healed a trailing separator
        // (`file.txt/`, `file.txt/.`, the Windows-authored
        // `sub\file.txt\`), but the other read-side commands still
        // stat'ed the spelled path, got ENOTDIR, and folded it
        // into "missing" — IF FILE EXISTS took the ELSE branch
        // and COPY FILE silently copied nothing for a file that
        // was right there. The heal belongs in the shared
        // read-side resolution; a write target keeps its spelling
        // (a trailing separator there may mean a directory, and
        // healing it would silently create the stripped file).
        let dir = fixture("trailsep");
        let plain = dir.join("sub").join("file.txt");
        let plain = plain.to_str().unwrap();
        assert_eq!(resolve_existing(&format!("{plain}/")), plain);
        assert_eq!(resolve_existing(&format!("{plain}/.")), plain);
        assert_eq!(resolve_existing(&format!("{plain}//")), plain);
        assert_eq!(resolve_existing(&format!("\"{plain}/\"")), plain);
        // Windows-separator spelling, trailing backslash included.
        let win = format!("{}\\sub\\file.txt\\", dir.display());
        assert_eq!(resolve_existing(&win), plain);
        // A dangling symlink named with a trailing separator is
        // still the named entry, like the plain spelling.
        std::os::unix::fs::symlink(dir.join("gone.txt"), dir.join("sub").join("dangling")).unwrap();
        assert_eq!(
            resolve_existing(&format!("{}/sub/dangling/", dir.display())),
            format!("{}/sub/dangling", dir.display())
        );
        // A real directory keeps its spelled form: healing must
        // not turn a directory spelling into a file spelling for
        // the callers that judge directories (IF FILE EXISTS
        // stays false, COPY/DELETE stay no-ops).
        let sub = format!("{}/sub", dir.display());
        assert_eq!(resolve_existing(&format!("{sub}/")), format!("{sub}/"));
        assert_eq!(resolve_existing(&format!("{sub}/.")), format!("{sub}/."));
        // Roots keep their separator, and a missing path stays
        // verbatim so the caller's missing-file handling sees the
        // authored string.
        assert_eq!(resolve_existing("/"), "/");
        assert_eq!(resolve_existing("//"), "//");
        let missing = format!("{}/sub/nope.txt/", dir.display());
        assert_eq!(resolve_existing(&missing), missing);
        // A literal backslash-named file still wins: spelled
        // exactly, and spelled with a trailing `/` (which heals
        // to the literal name, not to the translated sibling).
        let literal = dir.join("sub\\file.txt");
        std::fs::write(&literal, b"literal").unwrap();
        let literal = literal.to_str().unwrap();
        assert_eq!(resolve_existing(literal), literal);
        assert_eq!(resolve_existing(&format!("{literal}/")), literal);
        let trailing_backslash = dir.join("lit\\");
        std::fs::write(&trailing_backslash, b"literal").unwrap();
        let trailing_backslash = trailing_backslash.to_str().unwrap();
        assert_eq!(resolve_existing(trailing_backslash), trailing_backslash);
        // The write side never heals: neither an existing file's
        // trailing-separator spelling nor a fresh target's.
        assert_eq!(resolve_for_write(&format!("{plain}/")), format!("{plain}/"));
        let fresh = format!("{}/sub/new.txt/", dir.display());
        assert_eq!(resolve_for_write(&fresh), fresh);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_target_uses_translated_parent() {
        let dir = fixture("write");
        let target = format!("{}\\sub\\new.txt", dir.display());
        assert_eq!(
            resolve_for_write(&target),
            format!("{}/sub/new.txt", dir.display())
        );
        // Parent missing in both spellings: still translated, so
        // the copy errors (DirectoryNotFound, like the specified
        // `File.Copy`) instead of silently creating a literal
        // `gone\\new.txt` file in the parent directory.
        let orphan = format!("{}\\gone\\new.txt", dir.display());
        assert_eq!(
            resolve_for_write(&orphan),
            format!("{}/gone/new.txt", dir.display())
        );
        // A literal parent directory whose name contains a
        // backslash is a genuine Unix spelling and wins.
        std::fs::create_dir_all(dir.join("lit\\dir")).unwrap();
        let literal = format!("{}/lit\\dir\\new.txt", dir.display());
        assert_eq!(resolve_for_write(&literal), literal);
        // A deeper literal folder name (`a\b\c`) wins the same way,
        // and so does a literal ancestor above the final segment.
        std::fs::create_dir_all(dir.join("a\\b\\c")).unwrap();
        let deep = format!("{}/a\\b\\c\\new.txt", dir.display());
        assert_eq!(resolve_for_write(&deep), deep);
        let under_literal = format!("{}/lit\\dir\\sub\\new.txt", dir.display());
        assert_eq!(resolve_for_write(&under_literal), under_literal);
        // A backslash prefix that is a plain file, not a directory,
        // does not trigger the guard: the target still translates.
        std::fs::write(dir.join("plain\\file"), b"x").unwrap();
        let not_dir = format!("{}/plain\\file\\new.txt", dir.display());
        assert_eq!(
            resolve_for_write(&not_dir),
            format!("{}/plain/file/new.txt", dir.display())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn literal_backslash_parent_scan_is_bounded() {
        // A COPY FILE destination is one macro line and can carry
        // a huge run of backslashes. The prefix scan used to
        // re-derive the final component and stat an ever-longer
        // prefix at every separator — quadratic work inside the
        // command, after its entry stop check, so the stop
        // hotkey appeared dead (64 KiB destination ~0.3 s, 1 MiB
        // over a minute). The bounded pass must never stat a
        // prefix longer than a stat-able path, however long the
        // destination runs, and must still find a literal
        // backslash parent near the front.
        let huge = format!("{}dst.txt", "a\\".repeat(500_000));
        let calls = std::cell::Cell::new(0usize);
        let longest = std::cell::Cell::new(0usize);
        let found = literal_backslash_parent_dir(&huge, &|prefix| {
            calls.set(calls.get() + 1);
            longest.set(longest.get().max(prefix.len()));
            false
        });
        assert!(!found);
        assert!(
            longest.get() <= 4096,
            "stat'ed a {}-byte prefix",
            longest.get()
        );
        assert!(
            calls.get() <= 4096,
            "stat'ed {} prefixes for one destination",
            calls.get()
        );
        // A literal parent within stat-able range still wins,
        // even with a huge tail after it, and a would-be parent
        // past that range is never consulted (a real stat of it
        // could only fail ENAMETOOLONG).
        let early = format!("lit\\dir\\{}", "a\\".repeat(500_000));
        assert!(literal_backslash_parent_dir(&early, &|prefix| {
            prefix == "lit\\dir"
        }));
        let late = format!("{}lit\\dir\\new.txt", "a\\".repeat(500_000));
        assert!(!literal_backslash_parent_dir(&late, &|prefix| {
            prefix.ends_with("lit\\dir")
        }));
        // End to end: the huge destination still translates
        // (no literal parent), promptly by construction above.
        assert_eq!(resolve_for_write(&huge), huge.replace('\\', "/"));
    }
}

/// Allocation counter for the repeated-spelling regression test:
/// counts allocations on the calling thread only while armed, so
/// parallel tests cannot pollute a measurement. Test-only;
/// production keeps the system allocator untouched.
#[cfg(test)]
mod expand_alloc_count {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;
    use std::sync::atomic::{AtomicBool, Ordering};

    thread_local! {
        static COUNT: Cell<Option<usize>> = const { Cell::new(None) };
    }

    /// Fast path so unarmed allocations (every other test) pay
    /// one relaxed atomic load, not a TLS access.
    static ARMED: AtomicBool = AtomicBool::new(false);

    pub struct CountingAllocator;

    // SAFETY: every operation forwards unchanged to `System`;
    // the only addition is a thread-local counter bump that
    // cannot allocate or panic (`try_with` + `Cell`).
    unsafe impl GlobalAlloc for CountingAllocator {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            if ARMED.load(Ordering::Relaxed) {
                let _ = COUNT.try_with(|c| {
                    if let Some(n) = c.get() {
                        c.set(Some(n + 1));
                    }
                });
            }
            unsafe { System.alloc(layout) }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            unsafe { System.dealloc(ptr, layout) }
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            if ARMED.load(Ordering::Relaxed) {
                let _ = COUNT.try_with(|c| {
                    if let Some(n) = c.get() {
                        c.set(Some(n + 1));
                    }
                });
            }
            unsafe { System.realloc(ptr, layout, new_size) }
        }

        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            if ARMED.load(Ordering::Relaxed) {
                let _ = COUNT.try_with(|c| {
                    if let Some(n) = c.get() {
                        c.set(Some(n + 1));
                    }
                });
            }
            unsafe { System.alloc_zeroed(layout) }
        }
    }

    pub fn start() {
        COUNT.with(|c| c.set(Some(0)));
        ARMED.store(true, Ordering::Relaxed);
    }

    pub fn take() -> usize {
        ARMED.store(false, Ordering::Relaxed);
        COUNT.with(|c| c.take().unwrap_or(0))
    }
}

#[cfg(test)]
#[global_allocator]
static EXPAND_COUNTING_ALLOCATOR: expand_alloc_count::CountingAllocator =
    expand_alloc_count::CountingAllocator;

#[cfg(test)]
mod expand_tests {
    use super::*;

    fn lookup(name: &str, percent: bool) -> Option<String> {
        // Mirror `env_lookup`'s contract with a fixed environment:
        // HOME/EMPTY defined, `%VAR%` case-insensitive with the
        // profile/temp aliases, `$VAR` case-sensitive.
        let exact = match name {
            "HOME" => Some("/home/u"),
            "EMPTY" => Some(""),
            "ProgramFiles(x86)" => Some("/opt/pf86"),
            "MixedCase" => Some("/mixed"),
            "TIẾNG" => Some("/unicode"),
            "MY-VAR.1" => Some("/hyphen"),
            "MY VAR" => Some("/space"),
            "NESTED" => Some("%TEMP% $HOME ~"),
            "QUOTE" => Some("\""),
            _ => None,
        };
        if exact.is_some() || !percent {
            return exact.map(str::to_string);
        }
        // Case-insensitive against the defined names, then aliases.
        let folded = name.to_lowercase();
        for defined in [
            "HOME",
            "EMPTY",
            "ProgramFiles(x86)",
            "MixedCase",
            "TIẾNG",
            "MY-VAR.1",
            "MY VAR",
            "NESTED",
            "QUOTE",
        ] {
            if defined.to_lowercase() == folded {
                return lookup(defined, false);
            }
        }
        match name.to_ascii_uppercase().as_str() {
            "USERPROFILE" => Some("/home/u".to_string()),
            "TEMP" | "TMP" => Some("/tmp".to_string()),
            _ => None,
        }
    }

    fn path(input: &str) -> String {
        expand_spellings(input, Tilde::LeadingOnly, &lookup).into_owned()
    }

    fn args(input: &str) -> String {
        expand_spellings(input, Tilde::WordLeading, &lookup).into_owned()
    }

    #[test]
    fn repeated_spellings_do_not_allocate_per_occurrence() {
        // Regression: resolutions were memoized per expansion,
        // but every occurrence still allocated a fresh
        // `(name, form)` map key to probe the memo and cloned
        // the resolved value string, so a hand-edited OPEN FILE
        // line repeating spellings thousands of times paid two
        // allocations per occurrence inside playback, past the
        // stop checks. A memo hit must allocate nothing: total
        // allocations stay bounded by the distinct spellings
        // plus output-buffer growth, however often they repeat.
        let input = "%HOME% $HOME %NOPE% ".repeat(2_000);
        expand_alloc_count::start();
        let expanded = expand_spellings(&input, Tilde::WordLeading, &lookup);
        let allocations = expand_alloc_count::take();
        assert_eq!(expanded.as_ref(), "/home/u /home/u %NOPE% ".repeat(2_000));
        assert!(
            allocations < 64,
            "repeated spellings allocated {allocations} times for 6000 occurrences"
        );
    }

    #[test]
    fn open_file_path_expands_tilde_dollar_and_percent_spellings() {
        // Regression: the Unix launchers expand nothing, so these
        // targets — all of which work on Windows via ShellExecuteW
        // (`%VAR%`) or in any Unix shell (`~/`, `$HOME/`) — failed
        // silently in playback.
        assert_eq!(path("~/tool.sh"), "/home/u/tool.sh");
        assert_eq!(path("~"), "/home/u");
        assert_eq!(path("$HOME/tool.sh"), "/home/u/tool.sh");
        assert_eq!(path("${HOME}/tool.sh"), "/home/u/tool.sh");
        assert_eq!(path("%HOME%/tool.sh"), "/home/u/tool.sh");
        // Windows-authored spellings: case-insensitive name, the
        // profile/temp aliases, backslash separators kept for
        // `resolve_existing` to translate.
        assert_eq!(path("%home%\\tool.sh"), "/home/u\\tool.sh");
        assert_eq!(path("%USERPROFILE%\\notes.txt"), "/home/u\\notes.txt");
        assert_eq!(path("%TEMP%\\out.txt"), "/tmp\\out.txt");
        assert_eq!(path("%ProgramFiles(x86)%\\app.exe"), "/opt/pf86\\app.exe");
        // Mid-path expansion, like ExpandEnvironmentStrings.
        assert_eq!(path("/srv/$HOME/x"), "/srv//home/u/x");
        // A defined-but-empty variable expands to nothing.
        assert_eq!(path("$EMPTY/x"), "/x");
        assert_eq!(path("%EMPTY%/x"), "/x");
        assert_eq!(args("a%EMPTY%b"), "ab");
    }

    #[test]
    fn undefined_and_literal_spellings_stay_verbatim() {
        assert_eq!(path("$NOPE/x"), "$NOPE/x");
        assert_eq!(path("%NOPE%/x"), "%NOPE%/x");
        assert_eq!(path("${NOPE}/x"), "${NOPE}/x");
        // Not variable spellings at all.
        assert_eq!(path("$5"), "$5");
        assert_eq!(path("$$"), "$$");
        assert_eq!(path("${}/x"), "${}/x");
        assert_eq!(path("${HOME/x"), "${HOME/x");
        assert_eq!(path("100%"), "100%");
        assert_eq!(path("%%"), "%%");
        assert_eq!(path("%1"), "%1");
        // `~user` is not expanded (no passwd lookup), and a tilde
        // that is not leading is data.
        assert_eq!(path("~root/x"), "~root/x");
        assert_eq!(path("/srv/~/x"), "/srv/~/x");
        // `$VAR` stays case-sensitive like the shell.
        assert_eq!(path("$home/x"), "$home/x");
    }

    #[test]
    fn percent_names_are_not_limited_to_shell_characters() {
        // Regression: the `%VAR%` scanner only accepted
        // `[A-Za-z0-9_()]`, so a defined variable whose name
        // contains Unicode, `-`, `.` or a space — all legal in an
        // environment block and expanded by the shell — stayed
        // literal in an `OPEN FILE` target, and a mixed-case
        // definition was missed by an upper/lower-case reference.
        assert_eq!(path("%TIẾNG%/x"), "/unicode/x");
        assert_eq!(path("%tiếng%/x"), "/unicode/x");
        assert_eq!(path("%MY-VAR.1%/x"), "/hyphen/x");
        assert_eq!(path("%MY VAR%/x"), "/space/x");
        assert_eq!(path("%MIXEDCASE%/x"), "/mixed/x");
        assert_eq!(path("%mixedcase%/x"), "/mixed/x");
        // `$VAR` keeps the shell's name charset and case
        // sensitivity, even braced.
        assert_eq!(path("${TIẾNG}/x"), "${TIẾNG}/x");
        assert_eq!(path("$MixedCase/x"), "/mixed/x");
        assert_eq!(path("$mixedcase/x"), "$mixedcase/x");
        // An undefined candidate containing spaces does not swallow
        // a later real spelling, and adjacent spellings both
        // expand.
        assert_eq!(args("100% sure %HOME%"), "100% sure /home/u");
        assert_eq!(path("%HOME%%TEMP%"), "/home/u/tmp");
        // A separator between percents means they are not a pair,
        // while an `=` before the spelling is ordinary argument
        // syntax and the spelling still expands.
        assert_eq!(path("%HOME/x%"), "%HOME/x%");
        assert_eq!(args("--opt=%HOME%"), "--opt=/home/u");
    }

    #[test]
    fn expanded_values_are_not_rescanned() {
        // No recursion: spellings inside a value stay literal, so a
        // self-referential value cannot loop, and a quote inside a
        // value does not toggle the argument quoting state (the
        // word-leading `~` after it still expands).
        assert_eq!(path("%NESTED%/x"), "%TEMP% $HOME ~/x");
        assert_eq!(args("$NESTED ~/x"), "%TEMP% $HOME ~ /home/u/x");
        assert_eq!(args("$QUOTE ~/x"), "\" /home/u/x");
    }

    #[test]
    fn url_targets_are_not_expanded() {
        // Regression: `OPEN WEBSITE` guarded `://` targets, but
        // `OPEN FILE` expanded `$VAR`/`%VAR%` inside a URL query,
        // mangling the address before the scheme handler saw it.
        // Both URL shapes stay verbatim; a drive-letter spelling
        // is a path and still expands.
        for url in [
            "https://example.com/?a=$HOME&b=%HOME%",
            "file:///tmp/$HOME.txt",
            "mailto:someone@example.com?subject=$HOME",
        ] {
            assert_eq!(expand_open_file_path(url), url, "{url}");
            assert_eq!(expand_open_url(url), url, "{url}");
        }
        assert_eq!(url_scheme("https://example.com"), Some("https"));
        assert_eq!(url_scheme("mailto:a@example.com"), Some("mailto"));
        assert_eq!(url_scheme("C:\\tools\\app.exe"), None);
        assert_eq!(url_scheme("C:/tools/app.exe"), None);
        assert_eq!(url_scheme("docs/a:b"), None);
        assert_eq!(url_scheme("/srv/a://b"), None);
        // A drive-relative spelling (`C:notes.txt`) is a path, not
        // a one-letter scheme.
        assert_eq!(url_scheme("C:notes.txt"), None);
        // A slash inside the query/fragment of an opaque URL is
        // data, not a path separator: the target stays verbatim.
        let mailto = "mailto:someone@example.com?subject=a/b $HOME";
        assert_eq!(url_scheme(mailto), Some("mailto"));
        assert_eq!(expand_open_file_path(mailto), mailto);
        assert_eq!(expand_open_url(mailto), mailto);
        // Regression: an opaque URL with a slash before its query
        // (`custom:open/item?id=$HOME`) read as a local path, so
        // the query expanded and the target absolutised against
        // the cwd instead of reaching the scheme handler. A `?`
        // cannot appear in a Windows file name, so the slash
        // before one is URL structure.
        for url in [
            "custom:open/item?id=$HOME&next=%HOME%",
            "data:text/plain,hello?x=$HOME",
            "custom:/open/item?id=$HOME",
        ] {
            assert_eq!(expand_open_file_path(url), url, "{url}");
            assert_eq!(expand_open_url(url), url, "{url}");
        }
        assert_eq!(url_scheme("custom:open/item?id=1"), Some("custom"));
        // Regression: the slash forms without a query — or with
        // only a fragment — still read as local paths, so a
        // deep-link / `data:` target absolutised against the cwd
        // and a fragment's `$VAR` expanded. A backslash inside the
        // query likewise demoted the whole target to a path. All
        // of these are opaque URLs: a valid scheme with the colon
        // before any separator.
        for url in [
            "custom:open/item",
            "custom:open/item#section/$HOME",
            "data:text/plain,hello",
            "custom:open/item?next=a\\b&x=$HOME",
            "mailto:someone@example.com?subject=a\\b $HOME",
        ] {
            assert_eq!(expand_open_file_path(url), url, "{url}");
            assert_eq!(expand_open_url(url), url, "{url}");
        }
        assert_eq!(url_scheme("custom:open/item"), Some("custom"));
        assert_eq!(url_scheme("data:text/plain,hello"), Some("data"));
        // The guards around the opaque form: a drive-relative
        // spelling stays a path even with a query (a one-letter
        // "scheme" is a drive), a colon in a later component is
        // not a scheme, and a space/backslash in the pre-query
        // head is hand-typed path spelling, not URL structure.
        assert_eq!(url_scheme("C:notes/page.txt?x=$HOME"), None);
        assert_eq!(url_scheme("C:notes/page.txt"), None);
        assert_eq!(url_scheme("docs/a:b/c?x=$HOME"), None);
        assert_eq!(url_scheme("docs/a:b/c"), None);
        assert_eq!(url_scheme("custom:my file/item?x=$HOME"), None);
        assert_eq!(url_scheme("custom:my file/item"), None);
        assert_eq!(url_scheme("custom:dir\\item/page?x=$HOME"), None);
        assert_eq!(url_scheme("custom:dir\\item/page"), None);
        // A local path that merely contains `://` in a later
        // component is still a local path for `OPEN WEBSITE`, so
        // its environment spellings expand like `OPEN FILE`'s.
        assert_eq!(
            expand_open_url("/srv/a://b/$HOME"),
            expand_open_file_path("/srv/a://b/$HOME")
        );
    }

    #[test]
    fn open_url_control_characters_are_rejected() {
        // Regression: a target carrying a NUL reached the Windows
        // shell, which reads the wide string only up to the NUL and
        // opens a different target than the macro shows; a tab
        // inside a URL is stripped by browsers, so the `@` after it
        // turns the shown host into userinfo for another host.
        for url in [
            "https://example.com/\0evil",
            "https://good.example\t@evil.example",
            "https://example.com/\u{7f}",
            "mailto:a@example.com\u{1}",
            "page\0.html",
            // Quoted/padded paste spellings unwrap before launch,
            // so they are judged as the URL inside, not as a
            // schemeless local path.
            "\"https://good.example\t@evil.example\"",
            "  https://good.example\t@evil.example  ",
        ] {
            assert!(
                open_url_control_char_error(url).is_some(),
                "{url:?} should reject"
            );
        }
        // Ordinary targets stay unrestricted: web and handler
        // schemes, local paths (a tab is a legal Unix file-name
        // character there), spaces and unicode/IDN in a URL, and
        // the empty target the empty-payload fixture pins.
        for url in [
            "https://example.com/a b?q=üñïçødé",
            "https://münchen.example/",
            "file:///tmp/page.html",
            "custom:open/item",
            "~/my\tpage.html",
            "",
        ] {
            assert_eq!(open_url_control_char_error(url), None, "{url:?}");
        }
    }

    #[test]
    fn open_file_launch_rejects_nul_and_url_control_characters() {
        // Regression: the OPEN FILE path and arguments are middle
        // fields, so an interior NUL round-tripped into playback,
        // where the Windows shell launched the truncated prefix
        // (elevated, when asked) and the Unix spawn APIs rejected
        // the value with a bare OS error. Both fields are refused
        // with a message naming the field; other control
        // characters (a tab in a Unix file name) stay allowed.
        assert_eq!(
            open_file_launch_error("/bin/true\0evil", ""),
            Some("the path contains a NUL character")
        );
        assert_eq!(
            open_file_launch_error("\0", "--flag"),
            Some("the path contains a NUL character")
        );
        assert_eq!(
            open_file_launch_error("/bin/true", "--flag\0evil"),
            Some("the arguments contain a NUL character")
        );
        assert_eq!(open_file_launch_error("/tmp/my\tfile.txt", "--flag"), None);
        // Regression: an empty path (a hand-edited macro's empty
        // middle field, or a whitespace/quoted-empty paste
        // spelling) planned as a direct launch of `""` — a bare
        // spawn error unprivileged, and elevated a spawned
        // `pkexec` with a successful checked launch for a target
        // that cannot exist. Refuse it up front like a NUL; a
        // literal entry of the spelled form (a file really named
        // with spaces or quotes) still wins.
        for path in ["", "   ", "\"\"", " \"  \" "] {
            assert_eq!(
                open_file_launch_error(path, "--flag"),
                Some("the path is empty"),
                "{path:?} should reject"
            );
            assert_eq!(
                open_file_launch_error_with(path, "--flag", &|_| true),
                None,
                "{path:?} naming a literal entry stays openable"
            );
        }
        for url in ["", "   ", "\"\""] {
            assert_eq!(
                open_url_launch_error(url),
                Some("the address is empty"),
                "{url:?} should reject"
            );
            assert_eq!(
                open_url_launch_error_with(url, &|_| true),
                None,
                "{url:?} naming a literal entry stays openable"
            );
        }
        // The control-character guard the dialogs use is unchanged:
        // blank targets are the dialogs' own blank check there.
        assert_eq!(open_url_control_char_error(""), None);
        // Regression: the same target through `OPEN WEBSITE` was
        // refused, but `OPEN FILE` handed a URL-shaped path to the
        // scheme handler unchecked, so the browser stripped the tab
        // and opened the host after the `@` instead of the one the
        // command list shows. Quoted/padded paste spellings unwrap
        // before launch and are judged as the URL inside.
        for path in [
            "https://good.example\t@evil.example",
            "\"https://good.example\t@evil.example\"",
            "  https://good.example\t@evil.example  ",
            "mailto:a@example.com\u{1}",
            "https://example.com/\u{7f}",
        ] {
            assert_eq!(
                open_file_launch_error(path, ""),
                Some("the path contains control characters"),
                "{path:?} should reject"
            );
        }
        // Ordinary scheme targets and local paths stay unrestricted,
        // and a literal entry of the URL-shaped spelling wins over
        // scheme dispatch at playback, so it stays openable.
        for path in [
            "https://example.com/a b?q=üñïçødé",
            "custom:open/item",
            "~/my\tpage.html",
        ] {
            assert_eq!(open_file_launch_error(path, ""), None, "{path:?}");
        }
        assert_eq!(
            open_file_launch_error_with(
                "https://good.example\t@evil.example",
                "",
                &|_| true
            ),
            None
        );
    }

    #[test]
    fn quoted_literal_env_spelling_file_wins_over_expansion() {
        // Regression: the literal-wins check ran only on the raw
        // spelling, so a quoted path naming a real file whose name
        // contains `$HOME` was expanded to a different path.
        // Distinct from the `quoted-literal` fixture tag above:
        // both are keyed only by pid, so sharing the name let the
        // parallel tests delete each other's directory.
        let dir = std::env::temp_dir().join(format!(
            "or-macro-path-quoted-env-literal-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let literal = dir.join("$HOME");
        std::fs::write(&literal, b"x").unwrap();
        let literal = literal.to_str().unwrap();
        assert_eq!(expand_open_file_path(&format!("\"{literal}\"")), literal);
        assert_eq!(expand_open_file_path(&format!("  {literal}  ")), literal);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn env_lookup_percent_is_case_insensitive_against_defined_names() {
        // The real lookup, not the fixture above: a mixed-case
        // definition is found by any-case `%VAR%` reference, while
        // the `$VAR` form stays exact.
        let name = "OpenrecMixedCaseXYZ";
        std::env::set_var(name, "/mixed-real");
        let lower = "openrecmixedcasexyz";
        let upper = "OPENRECMIXEDCASEXYZ";
        assert_eq!(env_lookup(lower, true).as_deref(), Some("/mixed-real"));
        assert_eq!(env_lookup(upper, true).as_deref(), Some("/mixed-real"));
        assert_eq!(env_lookup(lower, false), None);
        std::env::remove_var(name);
        assert_eq!(env_lookup(upper, true), None);
    }

    #[test]
    fn percent_lookup_prefers_upper_case_variant_then_sorted_first() {
        // A Unix environment can hold several names differing
        // only in case: the `%VAR%` scan prefers the upper-case
        // form, then the first in sorted order, deterministically
        // (the snapshot index pre-sorts each folded group).
        let get = |key: &str| match key {
            "MixedCase" => Ok("/mixed".to_string()),
            "MIXEDCASE" => Ok("/upper".to_string()),
            "mixedcase" => Ok("/lower".to_string()),
            "bVar" => Ok("/bvar".to_string()),
            "Bvar" => Ok("/Bvar".to_string()),
            _ => Err(std::env::VarError::NotPresent),
        };
        let vars = || {
            vec![
                ("MixedCase".to_string(), Some("/mixed".to_string())),
                ("MIXEDCASE".to_string(), Some("/upper".to_string())),
                ("mixedcase".to_string(), Some("/lower".to_string())),
                ("bVar".to_string(), Some("/bvar".to_string())),
                ("Bvar".to_string(), Some("/Bvar".to_string())),
            ]
        };
        let lookup = |name: &str, percent: bool| lookup_in(name, percent, &get, &vars);
        assert_eq!(lookup("MiXeDcAsE", true).as_deref(), Some("/upper"));
        // No upper-case form defined: sorted first ("Bvar" < "bVar").
        assert_eq!(lookup("BVAR", true).as_deref(), Some("/Bvar"));
        assert_eq!(lookup("bvar", true).as_deref(), Some("/Bvar"));
    }

    #[test]
    fn empty_home_and_tmpdir_aliases_decline() {
        // Regression: `HOME=""` / `TMPDIR=""` in the environment
        // made the profile/temp aliases expand to nothing, so
        // `%USERPROFILE%\notes.txt` resolved to `\notes.txt`
        // (root-relative, a different file) instead of staying
        // literal like the already-guarded `~/`. The temp alias
        // falls back to `/tmp`, as when `TMPDIR` is unset; the
        // direct `$HOME`/`%TMPDIR%` spellings decline too, while
        // an ordinary defined-but-empty variable still expands
        // to nothing.
        let get = |key: &str| match key {
            "HOME" | "TMPDIR" | "EMPTY" => Ok(String::new()),
            _ => Err(std::env::VarError::NotPresent),
        };
        let vars = || {
            vec![
                ("HOME".to_string(), Some(String::new())),
                ("TMPDIR".to_string(), Some(String::new())),
                ("EMPTY".to_string(), Some(String::new())),
            ]
        };
        let lookup = |name: &str, percent: bool| lookup_in(name, percent, &get, &vars);
        assert_eq!(lookup("USERPROFILE", true), None);
        assert_eq!(lookup("TEMP", true).as_deref(), Some("/tmp"));
        assert_eq!(lookup("TMP", true).as_deref(), Some("/tmp"));
        assert_eq!(lookup("HOME", false), None);
        assert_eq!(lookup("home", true), None);
        assert_eq!(lookup("TMPDIR", false), None);
        assert_eq!(lookup("tmpdir", true), None);
        assert_eq!(lookup("EMPTY", false).as_deref(), Some(""));
        // End to end through the spelling expansion.
        let expand =
            |input: &str| expand_spellings(input, Tilde::LeadingOnly, &lookup).into_owned();
        assert_eq!(
            expand("%USERPROFILE%\\notes.txt"),
            "%USERPROFILE%\\notes.txt"
        );
        assert_eq!(expand("%TMP%\\out.txt"), "/tmp\\out.txt");
        assert_eq!(expand("$HOME/tool.sh"), "$HOME/tool.sh");
        assert_eq!(expand("~/tool.sh"), "~/tool.sh");
        assert_eq!(expand("$EMPTY/x"), "/x");
        // Non-empty sources still alias as before.
        let get = |key: &str| match key {
            "HOME" => Ok("/home/u".to_string()),
            "TMPDIR" => Ok("/var/tmp".to_string()),
            _ => Err(std::env::VarError::NotPresent),
        };
        let vars = || Vec::new();
        assert_eq!(
            lookup_in("USERPROFILE", true, &get, &vars).as_deref(),
            Some("/home/u")
        );
        assert_eq!(
            lookup_in("TEMP", true, &get, &vars).as_deref(),
            Some("/var/tmp")
        );
    }

    #[test]
    fn relative_home_and_tmpdir_aliases_decline() {
        // Regression: a relative `HOME`/`TMPDIR` expanded verbatim,
        // so `~/tool.sh` / `%TMP%\out.txt` resolved against the
        // working directory of whichever surface launched the
        // macro (UI, scheduler, launcher) and silently named a
        // different file on each. Like the empty value above, a
        // relative base directory is unusable: the spelling stays
        // literal (the temp alias falls back to `/tmp`), while an
        // ordinary variable keeps its relative value.
        let get = |key: &str| match key {
            "HOME" => Ok("relative/path".to_string()),
            "TMPDIR" => Ok("tmp".to_string()),
            "MYDIR" => Ok("rel/dir".to_string()),
            _ => Err(std::env::VarError::NotPresent),
        };
        let vars = || {
            vec![
                ("HOME".to_string(), Some("relative/path".to_string())),
                ("TMPDIR".to_string(), Some("tmp".to_string())),
                ("MYDIR".to_string(), Some("rel/dir".to_string())),
            ]
        };
        let lookup = |name: &str, percent: bool| lookup_in(name, percent, &get, &vars);
        assert_eq!(lookup("HOME", false), None);
        assert_eq!(lookup("home", true), None);
        assert_eq!(lookup("USERPROFILE", true), None);
        assert_eq!(lookup("TMPDIR", false), None);
        assert_eq!(lookup("tmpdir", true), None);
        assert_eq!(lookup("TEMP", true).as_deref(), Some("/tmp"));
        assert_eq!(lookup("TMP", true).as_deref(), Some("/tmp"));
        assert_eq!(lookup("MYDIR", false).as_deref(), Some("rel/dir"));
        assert_eq!(lookup("MYDIR", true).as_deref(), Some("rel/dir"));
        // End to end through the spelling expansion.
        let expand =
            |input: &str| expand_spellings(input, Tilde::LeadingOnly, &lookup).into_owned();
        assert_eq!(expand("~/tool.sh"), "~/tool.sh");
        assert_eq!(expand("$HOME/tool.sh"), "$HOME/tool.sh");
        assert_eq!(
            expand("%USERPROFILE%\\notes.txt"),
            "%USERPROFILE%\\notes.txt"
        );
        assert_eq!(expand("$TMPDIR/out.txt"), "$TMPDIR/out.txt");
        assert_eq!(expand("%TMP%\\out.txt"), "/tmp\\out.txt");
        assert_eq!(expand("$MYDIR/tool.sh"), "rel/dir/tool.sh");
        // A directly defined Windows profile/temp name is the same
        // base-directory spelling and declines the same way, empty
        // value included; the `$VAR` form stays an ordinary
        // variable and expands verbatim.
        let get = |key: &str| match key {
            "USERPROFILE" => Ok("profile".to_string()),
            "TEMP" => Ok("tmp".to_string()),
            "TMP" => Ok(String::new()),
            _ => Err(std::env::VarError::NotPresent),
        };
        let vars = || Vec::new();
        assert_eq!(lookup_in("USERPROFILE", true, &get, &vars), None);
        assert_eq!(lookup_in("TEMP", true, &get, &vars), None);
        assert_eq!(lookup_in("TMP", true, &get, &vars), None);
        assert_eq!(
            lookup_in("TEMP", false, &get, &vars).as_deref(),
            Some("tmp")
        );
        // An absolute base directory still expands, root included.
        let get = |key: &str| match key {
            "HOME" => Ok("/".to_string()),
            _ => Err(std::env::VarError::NotPresent),
        };
        assert_eq!(lookup_in("HOME", false, &get, &vars).as_deref(), Some("/"));
    }

    #[test]
    fn dollar_case_variants_of_home_and_tmpdir_are_ordinary_variables() {
        // Regression: the base-directory guard folded case for
        // both spellings, so a defined lowercase `$home` /
        // `$tmpdir` (distinct Unix variables, exactly like the
        // already-ordinary `$TEMP`) silently stayed literal when
        // its value was empty or relative instead of expanding
        // verbatim. The `%VAR%` spelling is case-insensitive, so
        // `%home%` still names the base directory and declines.
        let get = |key: &str| match key {
            "home" => Ok("relative/home".to_string()),
            "tmpdir" => Ok(String::new()),
            "Home" => Ok("relative/Home".to_string()),
            _ => Err(std::env::VarError::NotPresent),
        };
        let vars = || {
            vec![
                ("home".to_string(), Some("relative/home".to_string())),
                ("tmpdir".to_string(), Some(String::new())),
                ("Home".to_string(), Some("relative/Home".to_string())),
            ]
        };
        let lookup = |name: &str, percent: bool| lookup_in(name, percent, &get, &vars);
        assert_eq!(lookup("home", false).as_deref(), Some("relative/home"));
        assert_eq!(lookup("tmpdir", false).as_deref(), Some(""));
        assert_eq!(lookup("Home", false).as_deref(), Some("relative/Home"));
        assert_eq!(lookup("home", true), None);
        assert_eq!(lookup("tmpdir", true), None);
        // End to end through the spelling expansion.
        let expand =
            |input: &str| expand_spellings(input, Tilde::LeadingOnly, &lookup).into_owned();
        assert_eq!(expand("$home/tool.sh"), "relative/home/tool.sh");
        assert_eq!(expand("${tmpdir}/out.txt"), "/out.txt");
        assert_eq!(expand("%home%/tool.sh"), "%home%/tool.sh");
    }

    #[test]
    fn open_file_arguments_expand_word_leading_tilde_and_env() {
        assert_eq!(args("$HOME/a.txt ~/b.txt"), "/home/u/a.txt /home/u/b.txt");
        assert_eq!(args("--out %TEMP%\\o.txt"), "--out /tmp\\o.txt");
        // Quoted env still expands (Windows rule); quoted tilde
        // does not (shell rule).
        assert_eq!(args("\"$HOME/a b.txt\""), "\"/home/u/a b.txt\"");
        assert_eq!(args("\"~/a b.txt\""), "\"~/a b.txt\"");
        // A tilde glued to a word or after `=` is data, as in the
        // shell; prices/regexes are untouched.
        assert_eq!(args("--file=~/a.txt"), "--file=~/a.txt");
        assert_eq!(args("cost $5 100% ~"), "cost $5 100% /home/u");
        assert_eq!(args(""), "");
        assert_eq!(args("--flag \"a b\""), "--flag \"a b\"");
        // Quote tracking follows the same backslash rules as the
        // argument split: `\"` is a literal quote and does not end
        // the quoted span (the tilde after it stays quoted), while
        // `\\"` ends it (the tilde after it expands).
        assert_eq!(args(r#""a\" ~/x""#), r#""a\" ~/x""#);
        assert_eq!(args(r#""a\\" ~/x"#), r#""a\\" /home/u/x"#);
        // Only space/tab start a new word for the split that
        // follows, so a tilde after a vertical tab / form feed /
        // non-breaking space is mid-argument data, not a home
        // spelling; after a tab it still expands.
        assert_eq!(args("a\u{b}~/x"), "a\u{b}~/x");
        assert_eq!(args("a\u{c}~/x"), "a\u{c}~/x");
        assert_eq!(args("a\u{a0}~/x"), "a\u{a0}~/x");
        assert_eq!(args("a\t~/x"), "a\t/home/u/x");
    }

    #[test]
    fn expand_spellings_looks_up_each_name_once() {
        // Regression: every spelling occurrence re-ran the lookup,
        // and a `%VAR%` lookup that misses the exact name collects
        // and case-folds the whole environment. An arguments/path
        // string repeating spellings (a hand-edited macro can carry
        // megabytes of them) therefore stalled playback — inside
        // the expansion, past the stop checks — for seconds to
        // minutes. One expansion must resolve each distinct
        // (name, spelling form) once and reuse the answer.
        let calls = std::cell::Cell::new(0usize);
        let counting = |name: &str, percent: bool| {
            calls.set(calls.get() + 1);
            lookup(name, percent)
        };
        let out = expand_spellings(
            "~/a ~/b $HOME $HOME %HOME% %HOME% %nope% %nope%",
            Tilde::WordLeading,
            &counting,
        )
        .into_owned();
        assert_eq!(
            out,
            "/home/u/a /home/u/b /home/u /home/u /home/u /home/u %nope% %nope%"
        );
        // HOME as $/tilde, HOME as %, nope as %, plus the " "
        // candidate the undefined-`%nope%` rescan forms between
        // its closing `%` and the next spelling: four distinct
        // resolutions for eight occurrences (nine lookups before
        // the cache).
        assert_eq!(calls.get(), 4);
    }

    #[cfg(unix)]
    #[test]
    fn expansion_snapshot_resolves_mixed_case_and_undefined_spellings() {
        // The real per-expansion lookup: distinct undefined
        // `%name%` spellings stay literal and a mixed-case
        // definition still resolves by any-case reference through
        // the shared environment snapshot.
        let name = "OpenrecSnapshotXYZ";
        std::env::set_var(name, "/snapshot-real");
        let out = expand_open_file_arguments(
            "%openrecsnapshotxyz% %nope-one% %nope-two% %OPENRECSNAPSHOTXYZ%",
        )
        .into_owned();
        std::env::remove_var(name);
        assert_eq!(out, "/snapshot-real %nope-one% %nope-two% /snapshot-real");
    }

    #[cfg(unix)]
    #[test]
    fn open_url_local_path_resolves_windows_separator_spelling() {
        // Regression: `OPEN FILE` resolves the `\` -> `/` spelling
        // after expansion, but `OPEN WEBSITE` handed the expanded
        // local target to the launcher verbatim, so a shared macro
        // opening `sub\page.html` (or an expanded
        // `%USERPROFILE%\page.html`) looked up a literal
        // backslash-named file and missed silently.
        let dir =
            std::env::temp_dir().join(format!("or-macro-path-open-url-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub").join("page.html"), b"x").unwrap();
        let authored = format!("{}\\sub\\page.html", dir.display());
        assert_eq!(
            expand_open_url(&authored),
            format!("{}/sub/page.html", dir.display())
        );
        // A literal backslash-named file still wins, and a target
        // missing in both spellings stays verbatim for the
        // launcher's own missing-target handling.
        let literal = dir.join("sub\\literal.html");
        std::fs::write(&literal, b"x").unwrap();
        assert_eq!(
            expand_open_url(literal.to_str().unwrap()),
            literal.to_str().unwrap()
        );
        let missing = format!("{}\\sub\\nope.html", dir.display());
        assert_eq!(expand_open_url(&missing), missing);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quoted_open_targets_unwrap_before_expansion() {
        // Regression: `"%USERPROFILE%\notes.txt"` / `"https://…"`
        // stored verbatim reached the Unix launchers with the
        // quotes still on and missed silently.
        assert_eq!(expand_open_file_path("\"$HOME/tool.sh\""), {
            // HOME may differ in the test environment; compare via
            // the unquoted spelling instead of a fixed value.
            expand_open_file_path("$HOME/tool.sh").into_owned()
        });
        assert_eq!(
            expand_open_url("\"https://example.com/?a=$HOME\""),
            "https://example.com/?a=$HOME"
        );
        assert_eq!(expand_open_file_path(" \"notepad\" "), "notepad");
    }

    #[test]
    fn open_url_expands_only_local_path_targets() {
        // A scheme URL is verbatim even when its query looks like a
        // spelling; a schemeless target is a local path.
        assert_eq!(
            expand_open_url("https://example.com/?a=$HOME&b=%TEMP%"),
            "https://example.com/?a=$HOME&b=%TEMP%"
        );
        // The real-environment forms: `~` expands iff HOME is set,
        // and an existing literal path wins.
        let dir = std::env::temp_dir().join(format!("or-macro-path-expand-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let literal = dir.join("$HOME");
        std::fs::write(&literal, b"x").unwrap();
        assert_eq!(
            expand_open_file_path(literal.to_str().unwrap()),
            literal.to_str().unwrap()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn windows_mangled_write_paths_are_flagged() {
        // Reserved device stems, with or without an extension, in
        // the final or a directory component, either separator.
        for bad in [
            "CON",
            "nul.txt",
            "NUL.tar.gz",
            "dir\\com1\\out.txt",
            "dir/LPT9.txt",
            "CONIN$",
            "conout$.txt",
            "aux .txt",
            "COM\u{00b9}.txt",
            "lpt\u{00b3}",
            "C:\\data\\prn",
            // Alternate data streams.
            "out.txt:hidden",
            "dir:name\\out.txt",
            // Trailing space/dot stripped by the Win32 namespace.
            "out.txt ",
            "out.txt.",
            "dir \\out.txt",
            "dir.\\out.txt",
            "...",
            // Device/extended-namespace spellings of the same
            // targets: the namespace prefix must not hide the
            // components after the drive/UNC/volume part.
            "\\\\.\\C:\\NUL",
            "\\\\.\\UNC\\server\\share\\NUL.txt",
            "\\\\.\\UNC\\server\\share\\dir \\out.txt",
            "\\\\.\\Volume{12345678-1234-1234-1234-123456789abc}\\nul",
            "\\\\?\\UNC\\server\\share\\out.txt:hidden",
            // GLOBALROOT spellings of the same targets: the
            // redirector server/share and the DosDevices drive
            // are prefix, but every file component after them
            // still flags, in either separator/case spelling.
            "\\\\?\\GLOBALROOT\\Device\\Mup\\server\\share\\NUL.txt",
            "\\\\?\\GLOBALROOT\\Device\\Mup\\server\\share\\out.txt:hidden",
            "\\\\?\\GLOBALROOT\\Device\\Mup\\server\\share\\out.txt.",
            "\\\\?\\GLOBALROOT\\Device\\Mup\\server\\share\\dir \\out.txt",
            "\\\\.\\GLOBALROOT\\Device\\LanmanRedirector\\server\\share\\com1",
            "\\\\?\\GLOBALROOT\\??\\NUL",
            "\\\\?\\GLOBALROOT\\DosDevices\\con.txt",
            "\\\\?\\GLOBALROOT\\Global??\\aux",
            "\\\\?\\GLOBALROOT\\??\\C:\\NUL",
            "\\\\?\\GLOBALROOT\\DosDevices\\UNC\\server\\share\\prn.txt",
            "//./globalroot/device/mup/server/share/NuL",
            "\\\\?\\GLOBALROOT\\Device\\HarddiskVolume1\\nul",
            "\\\\?\\GLOBALROOT\\Sessions\\0\\DosDevices\\00000000-1234\\C:\\nul",
            // A trailing dot on a prefix component is not the
            // exact prefix spelling, so it stays checked (and
            // flags) instead of opening the server/share skip.
            "\\\\?\\GLOBALROOT.\\Device\\Mup\\con\\share\\out.txt",
            "\\\\?\\GLOBALROOT\\Device.\\Mup\\con\\share\\out.txt",
            "\\\\?\\GLOBALROOT\\Device\\Mup.\\con\\share\\out.txt",
            "\\\\?\\Global\\NUL",
            "\\\\?\\GLOBALROOT\\Device\\LanmanRedirector\\;Z:0000000000012345\\server\\share\\nul",
        ] {
            assert!(
                windows_mangled_write_path(bad).is_some(),
                "{bad:?} must be flagged"
            );
        }
        // Ordinary names, drive/UNC prefixes, dot components and
        // near-miss stems pass.
        for good in [
            "out.txt",
            "C:\\data\\out.txt",
            "C:out.txt",
            "\\\\server\\share\\out.txt",
            // Device/extended-namespace spellings of ordinary
            // files: the drive colon is not a stream separator,
            // and a UNC server/share named like a device is not
            // a file-name component, in any namespace spelling.
            "\\\\.\\C:\\data\\out.txt",
            "\\\\.\\C:/data/out.txt",
            "//./C:/data/out.txt",
            "\\\\?\\C:\\data\\out.txt",
            "\\\\?\\UNC\\server\\con\\out.txt",
            "\\\\?\\UNC\\con\\share\\out.txt",
            "\\\\.\\UNC\\server\\con\\out.txt",
            "\\/server\\con\\out.txt",
            // GLOBALROOT spellings of ordinary files: a
            // redirector server/share named like a device and
            // a DosDevices drive colon are prefix, not file
            // names, in any case/separator spelling.
            "\\\\?\\GLOBALROOT\\Device\\Mup\\con\\share\\out.txt",
            "\\\\?\\GLOBALROOT\\Device\\Mup\\server\\con\\out.txt",
            "\\\\.\\GLOBALROOT\\Device\\LanmanRedirector\\con\\aux\\out.txt",
            "\\\\?\\GLOBALROOT\\Device\\WebDavRedirector\\con\\share\\out.txt",
            "\\\\?\\GLOBALROOT\\Device\\Mup\\;LanmanRedirector\\con\\share\\out.txt",
            "\\\\?\\GlObAlRoOt\\DeViCe\\MuP\\con\\share\\out.txt",
            "//?/GLOBALROOT/Device/Mup/con/share/out.txt",
            "\\\\?\\GLOBALROOT/Device\\Mup/con\\share/out.txt",
            "\\\\?\\GLOBALROOT\\??\\C:\\data\\out.txt",
            "\\\\?\\GLOBALROOT\\DosDevices\\C:\\data\\out.txt",
            "\\\\.\\GLOBALROOT\\Global??\\C:\\data\\out.txt",
            "\\\\?\\GLOBALROOT\\??\\UNC\\con\\share\\out.txt",
            "\\\\?\\GLOBALROOT\\DosDevices\\UNC\\server\\con\\out.txt",
            "\\\\?\\GLOBALROOT\\Sessions\\0\\DosDevices\\00000000-1234\\C:\\data\\out.txt",
            "\\\\?\\GLOBALROOT\\Device\\HarddiskVolume1\\data\\out.txt",
            "\\\\?\\GLOBALROOT\\??\\Volume{12345678-1234-1234-1234-123456789abc}\\out.txt",
            "\\\\?\\Global\\C:\\data\\out.txt",
            "\\\\?\\GLOBALROOT\\Device\\LanmanRedirector\\;Z:0000000000012345\\con\\share\\out.txt",
            "dir\\sub dir\\my file.txt",
            ".\\out.txt",
            "..\\out.txt",
            "console.txt",
            "com0.txt",
            "com10.txt",
            "lpt0",
            "nul-backup.txt",
            ".hidden",
            "archive.tar.gz",
        ] {
            assert_eq!(windows_mangled_write_path(good), None, "{good:?} must pass");
        }
    }
    #[test]
    fn windows_mangled_write_path_deep_alias_chain_does_not_overflow_stack() {
        // A hand-edited macro can carry a COPY/DELETE FILE target
        // whose device-namespace prefix repeats an alias component
        // (`??\`, `GLOBALROOT\??\`, ...) tens of thousands of
        // times. The prefix parse must walk those components
        // iteratively: recursing per component overflowed the
        // playback thread's stack and aborted the whole process
        // instead of flagging (or passing) the target. Run on a
        // small-stack thread so the depth bound is the algorithm,
        // not the test harness's stack size.
        let handle = std::thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(|| {
                let deep_alias = format!("\\\\.\\{}C:\\nul", "??\\".repeat(50_000));
                assert!(windows_mangled_write_path(&deep_alias).is_some());
                let deep_globalroot = format!("\\\\?\\{}nul", "GLOBALROOT\\??\\".repeat(25_000));
                assert!(windows_mangled_write_path(&deep_globalroot).is_some());
                let deep_ordinary = format!("\\\\.\\{}C:\\data\\out.txt", "??\\".repeat(50_000));
                assert_eq!(windows_mangled_write_path(&deep_ordinary), None);
            })
            .unwrap();
        handle.join().unwrap();
    }
}
