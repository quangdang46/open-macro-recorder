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
//! The translation is deliberately conservative: the literal spelling
//! wins whenever it exists (a Unix file really named `a\b.txt` keeps
//! working), and the `\` -> `/` spelling is used only when it (for a
//! write target: it or its parent directory) actually exists. A path
//! that exists in neither spelling is returned verbatim, so error
//! reporting and missing-file behaviour are unchanged. On Windows
//! both separators are native and every path is returned verbatim.
//!
//! Relative paths still resolve against the process working
//! directory on every surface (UI, `--play`, scheduler, launcher,
//! compiled runner), exactly like the specified `File.Exists` /
//! `Process.Start`; nothing here anchors them to the `.mcr` folder.
//! Environment-variable spellings (`%TEMP%\x`, `~/x`, `$HOME/x`) are
//! likewise left verbatim: the specified passes the string straight
//! to the OS APIs, so any expansion is the OS shell's business
//! (Windows `ShellExecuteW`), not the macro engine's.

use std::borrow::Cow;
#[cfg(not(windows))]
use std::path::Path;

/// Resolve a path that is about to be read / opened / tested for
/// existence.
pub(crate) fn resolve_existing(path: &str) -> Cow<'_, str> {
    resolve(path, false)
}

/// Resolve a path that is about to be written (COPY FILE target),
/// where the file itself usually does not exist yet: the translated
/// spelling is used when its parent directory exists, so the copy
/// lands in `sub\` instead of creating a literal `sub\dst.txt` file
/// in the working directory.
pub(crate) fn resolve_for_write(path: &str) -> Cow<'_, str> {
    resolve(path, true)
}

#[cfg(windows)]
fn resolve(path: &str, _for_write: bool) -> Cow<'_, str> {
    Cow::Borrowed(path)
}

#[cfg(not(windows))]
fn resolve(path: &str, for_write: bool) -> Cow<'_, str> {
    if !path.contains('\\') || Path::new(path).exists() {
        return Cow::Borrowed(path);
    }
    let translated = path.replace('\\', "/");
    let translated_path = Path::new(&translated);
    let usable = translated_path.exists()
        || (for_write
            && translated_path
                .parent()
                .is_some_and(|parent| parent.is_dir()));
    if usable {
        Cow::Owned(translated)
    } else {
        Cow::Borrowed(path)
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
    fn write_target_uses_translated_parent() {
        let dir = fixture("write");
        let target = format!("{}\\sub\\new.txt", dir.display());
        assert_eq!(
            resolve_for_write(&target),
            format!("{}/sub/new.txt", dir.display())
        );
        // Parent missing in both spellings: verbatim (the copy error
        // surfaces exactly as before).
        let orphan = format!("{}\\gone\\new.txt", dir.display());
        assert_eq!(resolve_for_write(&orphan), orphan);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
