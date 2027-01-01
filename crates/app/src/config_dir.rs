//! Owner-only creation of the app config directory from app code.
//!
//! The engine's own stores ensure `<config>/OpenMacroRecorder`
//! owner-only on unix (created `0700`, a wide-open legacy dir
//! tightened best-effort) and the UI mirrors that for its
//! first-in-a-launch writes, but that helper is engine-private
//! and the scheduler writes in this crate can also be first: the
//! `scheduled.json` store save, the applied-marker sidecar and
//! the probe-rotation sidecar. Those used plain `create_dir_all`,
//! which mints the config dir `0755` under a typical umask and
//! leaves it group/world-traversable until some later engine/UI
//! save happens to tighten it: another local user could enumerate
//! its entries and reach anything inside whose own mode is wider
//! (a legacy store, a backup slot, a macro saved there).
//!
//! This mirrors the engine behaviour for exactly the app's own
//! directory: only a leaf named [`APP_DIR_NAME`] is created
//! owner-only / tightened; any other directory (a user- or
//! test-chosen store parent) keeps plain `create_dir_all`
//! semantics and is never chmod-ed. A symlink at the leaf is
//! followed as `create_dir_all` always did, never chmod-ed
//! through (a dotfiles-managed config dir keeps its target's
//! mode), and tightening an existing real directory is
//! best-effort, only when it is owned by the effective user,
//! through an opened fd whose identity is re-checked against
//! the named entry so a swap between check and chmod cannot
//! redirect it. Owner read/write bits are preserved, so a
//! read-only config dir stays read-only; the one owner bit
//! restored is execute, without which the owner cannot reach
//! anything inside the leaf at all — a config dir that lost it
//! (stray recursive chmod, backup restore) made every
//! scheduler-first save fail with EACCES, though the owner
//! could still chmod the leaf itself, exactly as the engine's
//! ensure already heals. A leaf with no owner read bit cannot
//! be opened for the fd chmod, so that one case chmods the
//! named entry under the same guards, re-checked immediately
//! before. `mkdir`'s mode is masked by the process umask, so
//! a directory this call creates is healed back to usable
//! owner access after creation — the leaf exactly `0700`, a
//! shared ancestor only regaining owner `rwx` over its masked
//! group/other bits — or an extreme umask (`0777`, `0277`)
//! would mint it `0000`/`0500` and every first save would
//! fail; that heal applies only to directories this call
//! created, never to an existing read-only leaf. Off unix
//! this is plain `create_dir_all`, as before.
//!
//! The same extreme-umask minting applied to the SHARED
//! directories this crate creates — the XDG data/config dirs
//! file association writes into and the macOS `LaunchAgents`
//! dir the scheduler writes into — and to the ones the UI
//! crate's autostart registration creates (the XDG `autostart`
//! dir, its icon theme chain, and its own `LaunchAgents`
//! write, which shares this helper through the crate root),
//! which used plain
//! `create_dir_all` at every site: minted `0000`/`0500`, the
//! writes inside failed (or, for the best-effort icon, were
//! silently skipped), and every later launch kept failing
//! because `create_dir_all` no-ops on the existing unwritable
//! dirs even once the umask is sane again.
//! [`ensure_shared_dir`] is the shared-dir counterpart: only
//! directories it creates are healed, regaining owner `rwx`
//! over their masked group/other bits; an existing directory
//! (read-only, another user's, a symlink's target) is never
//! chmod-ed, and group/other are never tightened — these
//! dirs are shared with the desktop environment, not private
//! to the app.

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
        Err(e) if e.kind() == io::ErrorKind::NotFound => create_dirs(dir, true),
        Err(e) => Err(e),
    }
}

/// Create `dir` (and any missing ancestors) for a directory
/// shared with other software — XDG data/config dirs,
/// `LaunchAgents` — healing owner access on the directories
/// this call creates; see the module docs. An existing
/// directory, a symlink (followed, as `create_dir_all`
/// always did) and every other existing entry keep plain
/// `create_dir_all` semantics and are never chmod-ed, so a
/// read-only or another user's shared dir is left exactly as
/// found and the caller's write surfaces the real error.
pub fn ensure_shared_dir(dir: &Path) -> io::Result<()> {
    if dir.as_os_str().is_empty() {
        return fs::create_dir_all(dir);
    }
    match fs::symlink_metadata(dir) {
        Ok(md) if md.file_type().is_dir() => Ok(()),
        Ok(_) => fs::create_dir_all(dir),
        Err(e) if e.kind() == io::ErrorKind::NotFound => create_dirs(dir, false),
        Err(e) => Err(e),
    }
}

/// Create `dir` and any missing ancestors: ancestors at the
/// default mode, the leaf owner-only on unix when
/// `leaf_owner_only` (the app config dir), otherwise at the
/// default mode like a shared dir. A concurrent creator
/// winning the race for an owner-only leaf leaves an existing
/// directory behind, which then goes through the same
/// best-effort tightening as a legacy one; a shared leaf won
/// by another creator is left untouched.
fn create_dirs(dir: &Path, leaf_owner_only: bool) -> io::Result<()> {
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
        if is_leaf && leaf_owner_only {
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
            Ok(()) => heal_freshly_created_dir_mode(path, is_leaf && leaf_owner_only),
            // Another creator got there first (or an ancestor
            // is a symlink to a directory): fine as long as a
            // directory is there now.
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && path.is_dir() => {
                if is_leaf && leaf_owner_only {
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
/// [`create_dirs`] just created, whose requested mode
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
        match crate::open_directory_without_blocking(dir) {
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
        let opened = match crate::open_directory_without_blocking(dir) {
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
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::path::PathBuf;

    fn tmp_root(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "openrecorder-config-dir-{tag}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn mode(p: &Path) -> u32 {
        fs::metadata(p).unwrap().permissions().mode() & 0o777
    }

    /// The shared-dir heal applies only to directories the
    /// call itself creates: an existing directory keeps its
    /// mode exactly — read-only stays read-only (the caller's
    /// write then fails loudly instead of the app silently
    /// re-permissioning a shared dir) and group/other are
    /// never tightened the way the private config dir is. A
    /// symlinked shared dir's target is likewise untouched,
    /// and a regular file at the leaf keeps the plain
    /// `create_dir_all` error.
    #[test]
    fn ensure_shared_dir_leaves_existing_entries_untouched() {
        let root = tmp_root("shared-existing");

        let readonly = root.join("applications");
        fs::create_dir_all(&readonly).unwrap();
        fs::set_permissions(&readonly, fs::Permissions::from_mode(0o500)).unwrap();
        ensure_shared_dir(&readonly).unwrap();
        assert_eq!(mode(&readonly), 0o500, "existing read-only dir chmod-ed");

        let wide = root.join("mime");
        fs::create_dir_all(&wide).unwrap();
        fs::set_permissions(&wide, fs::Permissions::from_mode(0o755)).unwrap();
        ensure_shared_dir(&wide).unwrap();
        assert_eq!(
            mode(&wide),
            0o755,
            "shared dir tightened like a private one"
        );

        let target = root.join("real-LaunchAgents");
        fs::create_dir_all(&target).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o750)).unwrap();
        let link = root.join("LaunchAgents");
        symlink(&target, &link).unwrap();
        ensure_shared_dir(&link).unwrap();
        assert_eq!(mode(&target), 0o750, "symlink target chmod-ed");

        let file = root.join("autostart");
        fs::write(&file, b"not a dir").unwrap();
        assert!(ensure_shared_dir(&file).is_err(), "file leaf accepted");
        assert_eq!(fs::read(&file).unwrap(), b"not a dir");

        // A missing leaf under an existing ancestor is
        // created with owner access, ancestor untouched.
        let leaf = wide.join("packages");
        ensure_shared_dir(&leaf).unwrap();
        assert_eq!(mode(&leaf) & 0o700, 0o700, "fresh leaf lacks owner access");
        assert_eq!(mode(&wide), 0o755, "existing ancestor chmod-ed");

        fs::set_permissions(&readonly, fs::Permissions::from_mode(0o700)).unwrap();
        let _ = fs::remove_dir_all(&root);
    }
}
