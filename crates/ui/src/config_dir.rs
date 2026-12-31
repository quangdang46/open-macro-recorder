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
//! between check and chmod cannot redirect it. Owner read/write
//! bits are preserved, so a read-only config dir stays
//! read-only; the one owner bit restored is execute, without
//! which the owner cannot reach anything inside the leaf at
//! all — a config dir that lost it (stray recursive chmod,
//! backup restore) made every UI-first save fail with EACCES,
//! though the owner could still chmod the leaf itself, exactly
//! as the engine's ensure already heals. A leaf with no owner
//! read bit cannot be opened for the fd chmod, so that one
//! case chmods the named entry under the same guards,
//! re-checked immediately before. `mkdir`'s mode is masked by
//! the process umask, so a directory this call creates is
//! healed back to usable owner access after creation — the
//! leaf exactly `0700`, a shared ancestor only regaining owner
//! `rwx` over its masked group/other bits — or an extreme
//! umask (`0777`, `0277`) would mint it `0000`/`0500` and
//! every first save would fail; that heal applies only to
//! directories this call created, never to an existing
//! read-only leaf. Off unix this is plain `create_dir_all`,
//! as before.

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
            // `mkdir`'s mode is masked by the process umask, so
            // the requested mode above is only a ceiling: under
            // an extreme umask (`0777`, or `0277` stripping
            // owner write) a directory this call just created
            // lands `0000`/`0500` and the first save inside it
            // fails — or, for a missing ancestor, the next
            // level cannot even be created inside it. Heal a
            // directory we created ourselves back to usable
            // owner access before descending; an existing
            // directory (the `AlreadyExists` arm, or one found
            // by the caller) keeps the preserve-owner-bits
            // tightening, so a read-only leaf stays read-only.
            Ok(()) => heal_freshly_created_dir_mode(path, is_leaf),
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

/// Restore usable owner access on a directory
/// [`create_config_dir`] just created, whose requested mode
/// the process umask may have masked away (see the call
/// site). The leaf lands exactly `0700` — group/other were
/// never granted at creation, so nothing is widened; a
/// created ancestor keeps its group/other (and inherited
/// special) bits exactly as masked and only regains owner
/// `rwx`, so a restrictive umask's tightening of a shared
/// ancestor is never loosened. Best-effort, like the
/// tightening, and under the same identity guards: the chmod
/// goes through an opened fd re-checked against the named
/// entry, or — when the masked mode has no owner read bit to
/// open with — through the named entry re-checked
/// immediately before, so a swapped-in symlink's target is
/// never chmod-ed. Off unix this is a no-op.
fn heal_freshly_created_dir_mode(dir: &Path, owner_only: bool) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let Ok(named) = fs::symlink_metadata(dir) else {
            return;
        };
        if !named.file_type().is_dir() {
            return;
        }
        let target_for = |mode: u32| if owner_only { 0o700 } else { mode | 0o700 };
        let mode = named.permissions().mode() & 0o7777;
        if target_for(mode) == mode {
            return;
        }
        match fs::File::open(dir) {
            Ok(opened) => {
                let Ok(current) = opened.metadata() else {
                    return;
                };
                if current.dev() != named.dev()
                    || current.ino() != named.ino()
                    || current.uid() != named.uid()
                {
                    return;
                }
                let current_mode = current.permissions().mode() & 0o7777;
                if target_for(current_mode) != current_mode {
                    let _ = opened
                        .set_permissions(fs::Permissions::from_mode(target_for(current_mode)));
                }
            }
            Err(_) => {
                if let Ok(rechecked) = fs::symlink_metadata(dir) {
                    let rechecked_mode = rechecked.permissions().mode() & 0o7777;
                    if rechecked.file_type().is_dir()
                        && rechecked.dev() == named.dev()
                        && rechecked.ino() == named.ino()
                        && rechecked.uid() == named.uid()
                        && target_for(rechecked_mode) != rechecked_mode
                    {
                        let _ = fs::set_permissions(
                            dir,
                            fs::Permissions::from_mode(target_for(rechecked_mode)),
                        );
                    }
                }
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (dir, owner_only);
    }
}

/// Best-effort strip of group/other access from an existing app
/// config directory, restoring a missing owner execute bit;
/// see the module docs for the guards.
fn tighten_config_dir_mode(dir: &Path, named: &fs::Metadata) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        extern "C" {
            fn geteuid() -> u32;
        }
        // SAFETY: geteuid has no preconditions.
        let euid = unsafe { geteuid() };
        if named.uid() != euid {
            return;
        }
        // Owner read/write preserved, owner execute restored,
        // group/other stripped — the engine ensure's healed
        // mode, so whichever surface writes first lands the
        // same directory state.
        let healed = |mode: u32| (mode & 0o700) | 0o100;
        let mode = named.permissions().mode() & 0o777;
        if healed(mode) == mode {
            return;
        }
        let opened = match fs::File::open(dir) {
            Ok(opened) => opened,
            Err(_) => {
                // Unopenable (no owner read bit): no fd to chmod
                // through, but the owner can still chmod the
                // named entry, so a `0200` leaf does not stay
                // unreachable forever. Re-check the named entry
                // immediately before the path chmod; a swapper
                // would need write access to the containing
                // directory, where they could already replace
                // the leaf outright.
                if let Ok(rechecked) = fs::symlink_metadata(dir) {
                    let rechecked_mode = rechecked.permissions().mode() & 0o777;
                    if rechecked.file_type().is_dir()
                        && rechecked.uid() == euid
                        && rechecked.dev() == named.dev()
                        && rechecked.ino() == named.ino()
                        && healed(rechecked_mode) != rechecked_mode
                    {
                        let _ = fs::set_permissions(
                            dir,
                            fs::Permissions::from_mode(healed(rechecked_mode)),
                        );
                    }
                }
                return;
            }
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
        if healed(current_mode) != current_mode {
            let _ = opened.set_permissions(fs::Permissions::from_mode(healed(current_mode)));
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
    fn existing_app_dir_without_owner_execute_is_healed() {
        // Mirrors the engine/app ensures: owner read/write are
        // preserved and group/other stripped, but a missing
        // owner execute bit is restored — without it the leaf
        // is untraversable and every UI-first save fails with
        // EACCES. The 0200 case has no owner read bit, so it
        // cannot be opened for an fd chmod and must go through
        // the guarded named-entry chmod; 0300 stays as-is.
        let root = root("no-owner-execute");
        for (before, after) in [
            (0o600, 0o700),
            (0o644, 0o700),
            (0o200, 0o300),
            (0o300, 0o300),
        ] {
            let dir = root.join(format!("case-{before:o}")).join(APP_DIR_NAME);
            fs::create_dir_all(&dir).unwrap();
            fs::set_permissions(&dir, fs::Permissions::from_mode(before)).unwrap();
            ensure_app_config_dir(&dir).unwrap();
            let healed = mode(&dir);
            let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
            assert_eq!(
                healed, after,
                "config dir {before:o} must heal to {after:o}"
            );
        }
        let _ = fs::remove_dir_all(&root);
    }

    /// Child half of [`fresh_app_dir_survives_extreme_umask`]:
    /// runs only when the parent test re-execs this binary with
    /// the target directory and umask in the environment
    /// (umask is process-wide, so setting it in-process would
    /// race the parallel tests). Without the environment it is
    /// a no-op.
    #[test]
    fn extreme_umask_ensure_child() {
        let (Ok(dir), Ok(mask)) = (
            std::env::var("OMR_UI_EXTREME_UMASK_CHILD_DIR"),
            std::env::var("OMR_UI_EXTREME_UMASK_CHILD_MASK"),
        ) else {
            return;
        };
        extern "C" {
            fn umask(mask: u32) -> u32;
        }
        let mask = u32::from_str_radix(&mask, 8).unwrap();
        // SAFETY: umask has no preconditions; this process runs
        // only this test (the parent passes `--exact`).
        unsafe { umask(mask) };
        let dir = Path::new(&dir);
        ensure_app_config_dir(dir).unwrap();
        fs::write(dir.join("probe"), b"x").unwrap();
    }

    #[test]
    fn fresh_app_dir_survives_extreme_umask() {
        // `mkdir`'s mode is masked by the process umask, so
        // under an extreme umask (0777, or 0277 stripping owner
        // write) a UI-first config dir was minted 0000/0500
        // despite the requested 0700 — and with a missing
        // ancestor chain the leaf could not even be created
        // inside its 0000 parent. A directory this call creates
        // must land with owner access restored (the leaf
        // exactly 0700, a created ancestor only regaining owner
        // rwx), mirroring the engine/app ensures.
        let root = root("extreme-umask");
        fs::create_dir_all(&root).unwrap();
        for mask in [0o777u32, 0o277] {
            let parent = root.join(format!("mask-{mask:o}"));
            let dir = parent.join(APP_DIR_NAME);
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "config_dir::tests::extreme_umask_ensure_child",
                    "--nocapture",
                ])
                .env("OMR_UI_EXTREME_UMASK_CHILD_DIR", &dir)
                .env("OMR_UI_EXTREME_UMASK_CHILD_MASK", format!("{mask:o}"))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "ensure under umask {mask:o} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(mode(&dir), 0o700, "leaf under umask {mask:o}");
            assert_eq!(
                mode(&parent) & 0o700,
                0o700,
                "created ancestor under umask {mask:o} lacks owner access"
            );
            assert!(dir.join("probe").exists());
        }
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
