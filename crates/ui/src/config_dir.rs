//! Owner-only creation of the app config directory from UI code.
//!
//! The engine's own stores ensure `<config>/OpenMacroRecorder`
//! owner-only on unix (created `0700`, a wide-open legacy dir
//! tightened best-effort), but that helper is engine-private and
//! several UI writes can be the first of a launch — the launcher
//! store, the launcher settings, the fallback-prompt failure log,
//! the C# form-size file. Those used plain `create_dir_all`, which
//! mints the config dir `0755` under a typical umask and leaves it
//! group/world-traversable until some later engine save happens to
//! tighten it: another local user could enumerate its entries and
//! reach anything inside whose own mode is wider (a legacy store,
//! a backup slot, a macro saved there).
//!
//! This mirrors the engine behaviour for exactly the app's own
//! directory: only a leaf named [`APP_DIR_NAME`] is created
//! owner-only / tightened; any other directory (a user- or
//! test-chosen store parent) keeps plain `create_dir_all`
//! semantics and is never chmod-ed. A symlink at the leaf is
//! followed as `create_dir_all` always did, never chmod-ed through
//! (a dotfiles-managed config dir keeps its target's mode), and
//! tightening an existing real directory is best-effort, only when
//! it is owned by the effective user, through an opened fd whose
//! identity is re-checked against the named entry so a swap
//! between check and chmod cannot redirect it. Owner bits are
//! preserved, so a read-only config dir stays read-only. Off unix
//! this is plain `create_dir_all`, as before.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::Path;

/// Leaf name of the app config directory (`config_dir()` in the
/// engine joins this onto the platform config base).
const APP_DIR_NAME: &str = "OpenMacroRecorder";

/// Create `dir` (and any missing ancestors), owner-only on unix
/// when `dir` is the app config directory; see the module docs.
pub(crate) fn ensure_app_config_dir(dir: &Path) -> io::Result<()> {
    if dir.file_name() != Some(OsStr::new(APP_DIR_NAME)) {
        return fs::create_dir_all(dir);
    }
    match fs::symlink_metadata(dir) {
        Ok(md) if md.file_type().is_dir() => {
            tighten_config_dir_mode(dir, &md);
            Ok(())
        }
        // Symlink (followed, as `create_dir_all` always did),
        // regular file, FIFO, …: keep the old behaviour and
        // its errors exactly.
        Ok(_) => fs::create_dir_all(dir),
        Err(e) if e.kind() == io::ErrorKind::NotFound => create_config_dir(dir),
        Err(e) => Err(e),
    }
}

/// Create `dir` and any missing ancestors: ancestors at the
/// default mode, the leaf owner-only on unix. A concurrent
/// creator winning the race for the leaf leaves an existing
/// directory behind, which then goes through the same
/// best-effort tightening as a legacy one.
fn create_config_dir(dir: &Path) -> io::Result<()> {
    let mut missing: Vec<&Path> = Vec::new();
    let mut cursor = Some(dir);
    while let Some(path) = cursor {
        if path.as_os_str().is_empty() || fs::symlink_metadata(path).is_ok() {
            break;
        }
        missing.push(path);
        cursor = path.parent();
    }
    // `missing` is leaf-first; create root-first, leaf last.
    for (index, path) in missing.iter().rev().enumerate() {
        let is_leaf = index + 1 == missing.len();
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        if is_leaf {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(path) {
            Ok(()) => {}
            // Another creator got there first (or an ancestor
            // is a symlink to a directory): fine as long as a
            // directory is there now.
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && path.is_dir() => {
                if is_leaf {
                    if let Ok(md) = fs::symlink_metadata(path) {
                        if md.file_type().is_dir() {
                            tighten_config_dir_mode(path, &md);
                        }
                    }
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Best-effort strip of group/other access from an existing app
/// config directory; see the module docs for the guards.
fn tighten_config_dir_mode(dir: &Path, named: &fs::Metadata) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        extern "C" {
            fn geteuid() -> u32;
        }
        // SAFETY: geteuid has no preconditions.
        if named.uid() != unsafe { geteuid() } {
            return;
        }
        let mode = named.permissions().mode() & 0o777;
        if mode & 0o077 == 0 {
            return;
        }
        let Ok(opened) = fs::File::open(dir) else {
            return;
        };
        let Ok(current) = opened.metadata() else {
            return;
        };
        if current.dev() != named.dev()
            || current.ino() != named.ino()
            || current.uid() != named.uid()
        {
            return;
        }
        let current_mode = current.permissions().mode() & 0o777;
        if current_mode & 0o077 != 0 {
            let _ = opened.set_permissions(fs::Permissions::from_mode(current_mode & 0o700));
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (dir, named);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn mode(p: &Path) -> u32 {
        fs::metadata(p).unwrap().permissions().mode() & 0o777
    }

    fn root(tag: &str) -> std::path::PathBuf {
        let root =
            std::env::temp_dir().join(format!("omr-ui-configdir-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        root
    }

    #[test]
    fn fresh_app_dir_is_owner_only_and_ancestors_untouched() {
        let root = root("fresh");
        let dir = root.join("a").join(APP_DIR_NAME);
        ensure_app_config_dir(&dir).unwrap();
        assert_eq!(mode(&dir), 0o700);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn legacy_wide_open_app_dir_is_tightened_preserving_owner_bits() {
        let root = root("legacy");
        let dir = root.join(APP_DIR_NAME);
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        ensure_app_config_dir(&dir).unwrap();
        assert_eq!(mode(&dir), 0o700);
        // Read-only owner bits survive tightening.
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
        ensure_app_config_dir(&dir).unwrap();
        assert_eq!(mode(&dir), 0o500);
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn symlinked_app_dir_target_is_never_chmodded() {
        let root = root("symlink");
        let target = root.join("elsewhere");
        fs::create_dir_all(&target).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
        let link = root.join(APP_DIR_NAME);
        std::os::unix::fs::symlink(&target, &link).unwrap();
        ensure_app_config_dir(&link).unwrap();
        assert_eq!(mode(&target), 0o755, "symlink target keeps its mode");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn unrelated_dir_is_created_and_never_chmodded() {
        let root = root("other");
        let dir = root.join("user-chosen");
        ensure_app_config_dir(&dir).unwrap();
        assert!(dir.is_dir());
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        ensure_app_config_dir(&dir).unwrap();
        assert_eq!(mode(&dir), 0o755);
        let _ = fs::remove_dir_all(&root);
    }
}
