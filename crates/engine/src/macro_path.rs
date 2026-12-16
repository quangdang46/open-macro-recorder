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
/// spelling is used so the copy lands in `sub\` instead of creating
/// a literal `sub\dst.txt` file in the working directory — and when
/// `sub\` does not exist either, the copy errors like the specified
/// `File.Copy` instead of silently creating that literal file.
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
    if for_write {
        // A literal parent directory whose own name contains a
        // backslash (`a\b\new.txt` under a real `a\b` folder) is
        // a genuine Unix spelling; keep it. Any other write target
        // translates even when the translated parent is missing, so
        // the copy fails with DirectoryNotFound like the specified
        // `File.Copy` instead of creating a literal backslash file.
        let literal_parent_is_backslash_dir = Path::new(path)
            .parent()
            .is_some_and(|parent| parent.to_string_lossy().contains('\\') && parent.is_dir());
        return if literal_parent_is_backslash_dir {
            Cow::Borrowed(path)
        } else {
            Cow::Owned(translated)
        };
    }
    if Path::new(&translated).exists() {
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
        let _ = std::fs::remove_dir_all(&dir);
    }
}
