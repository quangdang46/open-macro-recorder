//! `.mcr` file association — implementation of `FileAssociate.CreateAssociation`
//! invoked from `Program.Main` on every
//! first-instance start.
//!
//! C# writes, under `HKCU\Software\Classes`:
//!
//! - `.mcr` default value = `"OpenMacroRecorder"` (prog id)
//! - `OpenMacroRecorder\DefaultIcon` default = `<exe path>,0`
//! - `OpenMacroRecorder\shell\open\command` default = `"<exe path>" "%1"`
//!
//! internal design notes E2: Windows gets the identical HKCU writes (interop with
//! an installed specified is one-way but harmless — last writer wins, same
//! as running the specified behaviour). macOS association is declared
//! by the bundled `.app` instead (`packaging/macos/Info.plist.in`
//! `CFBundleDocumentTypes` + exported UTI, assembled by
//! `scripts/package-macos.sh`; the delivered `kAEOpenDocuments`
//! event is handled in `crates/ui/src/open_documents.rs`), so there
//! is nothing to write at runtime and [`register_mcr_association`]
//! is a documented no-op there — it deliberately does not force
//! itself as the default handler via
//! `LSSetDefaultRoleHandlerForContentType`. Linux writes the
//! freedesktop equivalents instead (APP-1):
//! a shared-mime-info package for `*.mcr`, a `.desktop` entry whose
//! `Exec` opens the file with this exe, and a `mimeapps.list` default
//! handler entry; `update-mime-database` / `update-desktop-database`
//! are run best-effort afterwards (missing helpers are ignored).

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
/// formatted into registry values.
fn registry_exe_path(exe: &Path) -> String {
    let s = exe.display().to_string();
    // Verbatim UNC (`\\?\UNC\server\share\app.exe`) must become the
    // canonical `\\server\share\app.exe`; stripping only `\\?\`
    // would leave a relative-looking `UNC\server\...` that resolves
    // against the shell's cwd and breaks the association.
    if let Some(rest) = s.strip_prefix("\\\\?\\UNC\\") {
        return format!("\\\\{rest}");
    }
    s.strip_prefix("\\\\?\\").map(str::to_string).unwrap_or(s)
}

/// `DefaultIcon` value: `location + ",0"` — the exe path followed by the
/// icon index, verbatim C# (no quoting).
pub fn icon_value(exe: &Path) -> String {
    format!("{},0", registry_exe_path(exe))
}

/// `shell\open\command` value: `"<exe path>" "%1"`. Deliberate
/// divergence from the reference's unquoted `location + " \"%1\""`:
/// the default install dir (`C:\\Program Files\\...`) contains a
/// space, so the unquoted form makes the shell try to run
/// `C:\\Program` and double-clicking a `.mcr` fails outright.
/// Quoting the exe is the standard shell-open form and also keeps a
/// crafted sibling `Program.exe` from being picked up instead.
pub fn open_command_value(exe: &Path) -> String {
    format!("\"{}\" \"%1\"", registry_exe_path(exe))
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

#[cfg(windows)]
fn register_impl(exe: &Path) -> io::Result<()> {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let (classes, _) = hkcu.create_subkey("Software\\Classes")?;
    let (ext, _) = classes.create_subkey(MCR_EXTENSION)?;
    ext.set_value("", &MCR_PROG_ID)?;
    let (prog, _) = classes.create_subkey(MCR_PROG_ID)?;
    let (icon, _) = prog.create_subkey("DefaultIcon")?;
    icon.set_value("", &icon_value(exe))?;
    let (command, _) = prog.create_subkey("shell\\open\\command")?;
    command.set_value("", &open_command_value(exe))?;
    Ok(())
}

/// macOS: association is declared by the `.app` bundle's Info.plist
/// (see module docs) — nothing to write at runtime.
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
/// `"`/`$`/backtick/backslash are written `\\"`/`\\$`/`\\``/`\\` in
/// the file — the keyfile layer unescapes `\\` to `\`, leaving the
/// `\"`-style escape the Exec layer expects. A bare `\"` in the file
/// is an invalid keyfile escape and makes GLib reject the whole
/// entry; newline/tab use the keyfile `\n`/`\t` escapes.
#[cfg(target_os = "linux")]
pub fn desktop_exec_quote(arg: &str) -> String {
    let s = arg.replace('%', "%%");
    const RESERVED: &[char] = &[
        ' ', '\t', '\n', '\r', '"', '\'', '\\', '>', '<', '~', '|', '&', ';', '$', '*', '?', '#',
        '(', ')', '`',
    ];
    if !s.contains(RESERVED) {
        return s;
    }
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\\\""),
            '$' => out.push_str("\\\\$"),
            '`' => out.push_str("\\\\`"),
            '\\' => out.push_str("\\\\"),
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
/// (single file argument, freedesktop spec) — unlike the Windows
/// `open_command_value` quirk, an unquoted Linux `Exec` with spaces
/// would split the path and break the association outright.
#[cfg(target_os = "linux")]
pub fn desktop_exec_value(exe: &Path) -> String {
    format!("{} %f", desktop_exec_quote(&exe.display().to_string()))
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

/// Full text of the `.desktop` entry. `Icon` points at the installed
/// embedded icon when registration wrote one; `None` (the icon write
/// failed) omits the key and the desktop falls back to a generic
/// icon rather than a dangling path.
#[cfg(target_os = "linux")]
pub fn desktop_entry_text(exe: &Path, icon: Option<&Path>) -> String {
    let mut text = String::from(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=OpenMacroRecorder\n\
         Comment=Play OpenMacroRecorder macros (.mcr)\n",
    );
    text.push_str(&format!("Exec={}\n", desktop_exec_value(exe)));
    if let Some(icon) = icon {
        text.push_str(&format!("Icon={}\n", icon.display()));
    }
    text.push_str(&format!("MimeType={MCR_MIME_TYPE};\n"));
    text.push_str("Categories=Utility;\nTerminal=false\nStartupNotify=false\n");
    text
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

/// Merge the default-handler line for our MIME type into a `mimeapps.list`
/// body: replace a stale value for the type, insert it into an existing
/// `[Default Applications]` section, or append a new section. Every other
/// line is preserved byte-for-byte (other apps' defaults are untouched),
/// and running this twice is a no-op.
#[cfg(target_os = "linux")]
pub fn merge_mimeapps(existing: &str) -> String {
    let line = format!("{MCR_MIME_TYPE}={MCR_DESKTOP_FILE}");
    // A hand-edited or sync-spliced mimeapps.list can carry our key
    // more than once (duplicate lines, or duplicate
    // `[Default Applications]` sections). GLib's keyfile parser keeps
    // the LAST value, so replacing only the first occurrence left a
    // stale handler winning. Replace the first, drop the rest.
    let is_our_key = |raw: &str| {
        raw.trim()
            .split_once('=')
            .map(|(key, _)| key.trim() == MCR_MIME_TYPE)
            .unwrap_or(false)
    };
    let mut out: Vec<String> = Vec::new();
    let mut in_default_section = false;
    let mut inserted = false;
    let mut section_found = false;
    for raw in existing.lines() {
        let trimmed = raw.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            in_default_section = trimmed == "[Default Applications]";
            if in_default_section {
                section_found = true;
            }
            out.push(raw.to_string());
            continue;
        }
        if in_default_section && is_our_key(raw) {
            if !inserted {
                out.push(line.clone());
                inserted = true;
            }
            continue;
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
    if let Some(v) = std::env::var_os(env_var) {
        let p = std::path::PathBuf::from(v);
        if p.is_absolute() {
            return Ok(p);
        }
    }
    let home = std::env::var_os("HOME").ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "HOME is not set; cannot locate XDG dirs",
        )
    })?;
    Ok(std::path::PathBuf::from(home).join(default_suffix))
}

/// Linux registration with explicit base dirs (the testable core;
/// [`register_mcr_association`] resolves the real XDG dirs).
/// Writes, creating parent dirs as needed:
/// - `<data_home>/mime/packages/open-macro-recorder.xml`
/// - `<data_home>/icons/hicolor/256x256/apps/open-macro-recorder.png`
///   (the embedded app icon; best-effort — a failed icon write omits
///   the `Icon` key instead of failing the whole association)
/// - `<data_home>/applications/OpenMacroRecorder.desktop`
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
    let mime_dir = data_home.join("mime").join("packages");
    std::fs::create_dir_all(&mime_dir)?;
    // Atomic replaces (like mimeapps.list below): a torn package or
    // desktop entry breaks the association until the next register.
    openrecorder_engine::write_file_atomic(
        &mime_dir.join(MCR_MIME_PACKAGE_FILE),
        mime_package_text().as_bytes(),
    )?;

    let icon_path = data_home.join(MCR_ICON_REL_PATH);
    let icon = icon_path
        .parent()
        .map(std::fs::create_dir_all)
        .transpose()
        .and_then(|_| openrecorder_engine::write_file_atomic(&icon_path, EMBEDDED_APP_ICON_PNG))
        .ok()
        .map(|_| icon_path.as_path());

    let apps_dir = data_home.join("applications");
    std::fs::create_dir_all(&apps_dir)?;
    openrecorder_engine::write_file_atomic(
        &apps_dir.join(MCR_DESKTOP_FILE),
        desktop_entry_text(exe, icon).as_bytes(),
    )?;

    let mimeapps = config_home.join("mimeapps.list");
    if let Some(parent) = mimeapps.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let existing = openrecorder_engine::read_store_text(&mimeapps).unwrap_or_default();
    // mimeapps.list is a SHARED user file (every app's defaults) —
    // atomic replace so a crash mid-write can't truncate it.
    openrecorder_engine::write_file_atomic(&mimeapps, merge_mimeapps(&existing).as_bytes())?;

    refresh_linux_mime_database(&data_home.join("mime"));
    refresh_linux_desktop_database(&apps_dir);
    Ok(())
}

/// Best-effort: `update-mime-database <mime_dir>`; missing binary or
/// non-zero exit is ignored (the package file is already in place).
#[cfg(target_os = "linux")]
fn refresh_linux_mime_database(mime_dir: &Path) {
    let _ = std::process::Command::new("update-mime-database")
        .arg(mime_dir)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

/// Best-effort: `update-desktop-database <apps_dir>`; missing binary or
/// non-zero exit is ignored.
#[cfg(target_os = "linux")]
fn refresh_linux_desktop_database(apps_dir: &Path) {
    let _ = std::process::Command::new("update-desktop-database")
        .arg(apps_dir)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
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
    fn registry_values_match_csharp_format() {
        let exe = Path::new("C:\\Program Files\\OpenRecorder\\openrecorder.exe");
        assert_eq!(
            icon_value(exe),
            "C:\\Program Files\\OpenRecorder\\openrecorder.exe,0"
        );
        // Exe path quoted: the unquoted reference form breaks under
        // `C:\\Program Files` (shell runs `C:\\Program`).
        assert_eq!(
            open_command_value(exe),
            "\"C:\\Program Files\\OpenRecorder\\openrecorder.exe\" \"%1\""
        );
    }

    /// `std::env::current_exe()` on Windows can return a verbatim `\\?\`
    /// path; `Assembly.GetExecutingAssembly().Location` never does, so
    /// this implementation strips the prefix before writing registry values
    /// (internal notes AC17). Verbatim UNC (`\\?\UNC\server\share`)
    /// canonicalises to `\\server\share`.
    #[test]
    fn registry_values_strip_verbatim_prefix() {
        let exe = Path::new("\\\\?\\C:\\Program Files\\OpenRecorder\\openrecorder.exe");
        assert_eq!(
            icon_value(exe),
            "C:\\Program Files\\OpenRecorder\\openrecorder.exe,0"
        );
        assert_eq!(
            open_command_value(exe),
            "\"C:\\Program Files\\OpenRecorder\\openrecorder.exe\" \"%1\""
        );
        // Verbatim UNC becomes canonical UNC, not `UNC\\server\\...`.
        let unc = Path::new("\\\\?\\UNC\\server\\share\\openrecorder.exe");
        assert_eq!(icon_value(unc), "\\\\server\\share\\openrecorder.exe,0");
        assert_eq!(
            open_command_value(unc),
            "\"\\\\server\\share\\openrecorder.exe\" \"%1\""
        );
        // A path that merely CONTAINS `\\?\` is not stripped — only the
        // leading prefix is.
        let exe2 = Path::new("C:\\dir\\\\?\\file.exe");
        assert_eq!(icon_value(exe2), "C:\\dir\\\\?\\file.exe,0");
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

        #[test]
        fn desktop_exec_quotes_paths_with_spaces() {
            let exe = Path::new("/opt/My Apps/openrecorder");
            assert_eq!(desktop_exec_value(exe), "\"/opt/My Apps/openrecorder\" %f");
            assert_eq!(
                desktop_exec_value(Path::new("/usr/bin/openrecorder")),
                "/usr/bin/openrecorder %f"
            );
            // `%` is a field code in Exec — a literal percent doubles.
            assert_eq!(
                desktop_exec_value(Path::new("/opt/100%/openrecorder")),
                "/opt/100%%/openrecorder %f"
            );
            // Reserved chars force quoting; `"`/`$`/backtick/backslash
            // take the double-escape GLib's two layers expect (a bare
            // `\"` in the file is an invalid keyfile escape).
            assert_eq!(
                desktop_exec_value(Path::new("/opt/a\"b$c`d\\e f/openrecorder")),
                "\"/opt/a\\\\\"b\\\\$c\\\\`d\\\\e f/openrecorder\" %f"
            );
            assert_eq!(
                desktop_exec_value(Path::new("/opt/a;b&c/openrecorder")),
                "\"/opt/a;b&c/openrecorder\" %f"
            );
        }

        #[test]
        fn desktop_entry_has_mime_and_exec() {
            let text = desktop_entry_text(Path::new("/usr/bin/openrecorder"), None);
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
            let text = desktop_entry_text(Path::new("/usr/bin/openrecorder"), Some(icon));
            assert!(text.contains(&format!("Icon={}\n", icon.display())));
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
        fn mimeapps_merge_drops_duplicate_stale_entries() {
            // Duplicate lines / duplicate sections: GLib keeps the
            // last value, so every stale copy must go, leaving one.
            let existing = format!(
                "[Default Applications]\n{MCR_MIME_TYPE}=OldApp.desktop\n\
                 [Default Applications]\n{MCR_MIME_TYPE}=OlderApp.desktop\n\
                 text/plain=gedit.desktop\n"
            );
            let merged = merge_mimeapps(&existing);
            assert_eq!(merged.matches(MCR_MIME_TYPE).count(), 1, "{merged}");
            assert!(merged.contains(&format!("{MCR_MIME_TYPE}={MCR_DESKTOP_FILE}\n")));
            assert!(!merged.contains("OldApp.desktop"));
            assert!(!merged.contains("OlderApp.desktop"));
            assert!(merged.contains("text/plain=gedit.desktop\n"));
            assert_eq!(merge_mimeapps(&merged), merged);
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
    }
}
