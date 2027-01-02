//! Persistence for [`Settings`] and the recent-files list.
//!
//! internal design notes E1: JSON store on all platforms at
//! `<config dir>/OpenMacroRecorder/` (`settings.json` + `recent.json`),
//! keeping the specified `SettingsData` key names. On Windows a one-time
//! `HKCU\Software\OpenMacroRecorder` import runs when the JSON files
//! do not exist yet (see the "Windows registry import" section).
//!
//! behaviour compatibility notes (`Settings.Load`/`Save`, `MainForm.AddRecent`):
//! - Missing or corrupt files fall back to defaults / an empty list; the
//!   specified swallows all I/O errors, so loads are infallible here.
//! - `WindowTop/Left/Width/Height` persist in JSON like every other
//!   setting — C# keeps them in the same registry key as the rest of
//!   `Settings`, and JSON is our single store (see the field comment on
//!   [`Settings`]). Their `-1` "unset" sentinel is never written: unset
//!   keys are omitted on save so a stored `-1` stays distinguishable
//!   (audit F1 — stored negatives clamp to 0, absent keys centre).
//! - The `PausePlayKey == 19 -> P+Ctrl` migration is a registry-path quirk
//!   in C#; we apply it on every JSON load since JSON is our only store.
//! - W4-M8: loads are per-field tolerant — one wrong-typed JSON field
//!   falls back to that field's default instead of resetting all 37
//!   settings (the specified registry reads each value independently; serde's
//!   container `default` cannot express that, so each key is validated
//!   in isolation — see [`parse_settings_lenient`]).
//! - W4-H1: saves merge per-key. `Settings.Save` writes each value
//!   individually via registry `SetValue`, so the recorder and launcher
//!   processes can never clobber values they didn't touch. The JSON
//!   store is a single file, so [`save_settings_to`] re-reads the
//!   current document and overlays only the keys THIS process changed
//!   since its last load (tracked via a per-path snapshot recorded by
//!   [`load_settings_from`] / refreshed after every successful save).
//!   Keys this process never touched keep whatever the file currently
//!   holds — a newer value written by another process wins. Foreign
//!   keys (`Email`/`Code`/`Hotkey*`/`RecentFile*` equivalents stored by
//!   sibling stores, or unknown keys) are preserved verbatim, matching
//!   `SetValue`'s never-delete semantics. One exception: a known key
//!   whose raw stored value load had to sanitize away (clamped, reset,
//!   wrong-typed, migrated) heals to the sanitized value on the next
//!   save, while the file still holds that exact raw value — otherwise
//!   the garbage would persist forever, since the sanitized value
//!   equals the load snapshot and no save would ever rewrite it.
//!   See [`merge_settings_document`].

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::primitives::{is_unbound_key_name, keycode_escape_tail, vk_by_key_name};
use crate::settings::Settings;
use crate::HotkeyModifiers;

/// Registry key the specified behaviour and the specified port use on Windows; the JSON
/// store mirrors its layout under the platform config dir.
const APP_DIR_NAME: &str = "OpenMacroRecorder";
const SETTINGS_FILE: &str = "settings.json";
const RECENT_FILE: &str = "recent.json";
const LICENSE_FILE: &str = "license.json";
/// The ui launcher-settings store's canonical name. The store
/// itself lives in the ui crate, but its name and lossy
/// predicate live here so the shared writer can judge the file
/// on disk itself (see `known_store_document_is_lossy`) instead
/// of relying on the caller's preserve step having run in this
/// process.
pub const LAUNCHER_SETTINGS_FILE: &str = "launcher_settings.json";
/// The ui launcher hotkey store's canonical name; like
/// [`LAUNCHER_SETTINGS_FILE`], the store lives in the ui crate
/// but its name, entry cap and lossy predicate live here so the
/// shared writer judges the file on disk itself.
pub const LAUNCHER_FILE: &str = "launcher.json";
/// Load-time safety cap on launcher entries (the ui load
/// truncates past it), shared so the lossy predicate below
/// judges over-cap documents exactly as the load drops them.
pub const MAX_LAUNCHER_ENTRIES: usize = 4096;
/// The app scheduler store's canonical name; the store lives in
/// the app crate, its name and lossy predicate here, for the
/// same writer-side judging as [`LAUNCHER_FILE`].
pub const SCHEDULED_FILE: &str = "scheduled.json";

/// Specified recent-files cap (`RecentFile1..5`).
pub const MAX_RECENT_FILES: usize = 5;

/// Largest store file a load will read whole. Every store here is a
/// small config document (settings/license/recent/launcher JSON, the
/// scheduler list, `mimeapps.list`); even a launcher at its entry
/// cap or thousands of schedules stays far below this. The cap is
/// what stops a sync-duplicated or hand-mangled multi-hundred-MB
/// store — or a symlink to an endless device — from being loaded
/// into memory at startup. An over-cap file loads as defaults/empty
/// like a corrupt one, and [`preserve_corrupt_store`] renames our
/// own such file aside to `.bak` before the first save replaces it,
/// so the bytes stay recoverable by hand; another user's over-cap
/// file is left in place and the save refuses instead (see
/// [`preserve_store_aside`]).
const MAX_STORE_BYTES: u64 = 16 * 1024 * 1024;

/// Read a store file's exact bytes with the guards every store load
/// and preserve-before-save needs: a non-regular file (FIFO,
/// device, socket, directory — including through a symlink, e.g. a
/// dotfiles-managed `settings.json` link repointed at `/dev/zero`)
/// fails fast instead of blocking the open/read indefinitely or
/// streaming without end, and a regular file over
/// [`MAX_STORE_BYTES`] fails instead of being read whole. The
/// store can be swapped between any path-metadata check and the
/// open — a sync tool or stray cleanup racing a load — so on unix
/// the open itself is non-blocking (a swapped-in FIFO cannot park
/// it) and the opened fd is judged regular and within the cap
/// before any byte is read, like the in-place backup source. The
/// size is checked again on the bytes actually read, so a file
/// that grows after the fd check still fails with a clear error.
/// A missing path (or dangling symlink) fails at the open, so its
/// error stays the OS "not found".
fn read_store_bytes(path: &Path) -> io::Result<Vec<u8>> {
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NONBLOCK);
    }
    let file = opts.open(path)?;
    let md = file.metadata()?;
    if !md.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a regular file", path.display()),
        ));
    }
    if md.len() > MAX_STORE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{} is too large to load ({} bytes, limit {MAX_STORE_BYTES} bytes)",
                path.display(),
                md.len()
            ),
        ));
    }
    let mut bytes = Vec::new();
    file.take(MAX_STORE_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_STORE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{} is too large to load (over {MAX_STORE_BYTES} bytes)",
                path.display()
            ),
        ));
    }
    Ok(bytes)
}

/// Read a user-touchable text store (settings/recent/license JSON,
/// scheduler/launcher stores, shared config files) tolerating the
/// encodings a Windows editor may save it in: UTF-8 BOM, UTF-16/32
/// with BOM, stray non-UTF-8 bytes. Plain `fs::read_to_string` +
/// serde rejected all of those, so the store silently fell back to
/// defaults/empty and the next save overwrote the user's real values
/// (for `mimeapps.list`, every other app's defaults). Decoding is
/// the same BOM-sniff + lossy fallback `.mcr` loading uses; valid
/// UTF-8 without BOM decodes identically. Non-regular and
/// over-[`MAX_STORE_BYTES`] files error instead of blocking or
/// being read whole — see [`read_store_bytes`].
pub fn read_store_text(path: &Path) -> io::Result<String> {
    Ok(crate::mcr::decode_csharp_bytes(&read_store_bytes(path)?))
}

/// Top-level JSON shape a store file must have to be loadable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreShape {
    Object,
    Array,
}

/// Preserve a corrupt store file before a save overwrites it.
///
/// Loads are infallible: a truncated/hand-mangled store (missing
/// closing brace, `NaN`, a sync-conflict splice) loads as
/// defaults/empty — or, since [`parse_store_value`], salvages the
/// intact fields — and the first save after that used to replace the
/// file wholesale — destroying settings/schedules/credentials that
/// were still mostly recoverable by hand, with no log line. When the
/// existing file is non-empty but does not parse as the store's
/// expected shape, copy its exact bytes to `<file>.bak` (owner-only
/// on unix, like the stores themselves — `license.json.bak` holds the
/// same credentials) and warn on stderr, so the user can recover the
/// original values. A valid-shaped file, an empty file and a missing
/// file preserve nothing; an identical `.bak` is left alone, a stale
/// one is replaced by the newest corrupt content. A `.bak` entry
/// owned by another user (regular, symlink or hard link alike) or
/// a non-regular node is never renamed over, removed or rewritten:
/// the copy lands in the first free backup slot of our own
/// (`.bak.1`, `.bak.2`, …) instead. A non-empty regular file that
/// cannot be read at all (permission/ACL denial, over
/// [`MAX_STORE_BYTES`]) is renamed aside to a backup slot instead
/// of copied — the load already fell back to defaults, and the save
/// that follows would otherwise replace bytes nobody ever read,
/// with no backup and no warning — unless the file (or the symlink
/// naming it) belongs to another user: renaming it would steal
/// their inode out from under its path and let the save mint a
/// replacement of ours, so it is left exactly where it is and
/// [`write_json_atomic`] then refuses the save rather than
/// overwriting bytes nobody loaded. A loadable document that still
/// contains a shadowed duplicate object key (at any depth) is
/// preserved too: parsing keeps only the last value, so no
/// parsed-document lossy check can see the shadowed spelling the
/// save is about to destroy.
///
/// Returns whether the save that follows may proceed: `true` when
/// nothing needed preserving or the original now also exists in a
/// backup slot of our own, `false` when preservation was needed
/// but failed — every backup slot blocked (another user's entry
/// or a non-regular node), the slot writes erroring, or an
/// unreadable/over-cap original that could not be renamed aside.
/// A `false` is also recorded for [`write_json_atomic`], which
/// refuses to overwrite the still-unpreserved original (retrying
/// the preserve first, in case a slot has since been freed), so
/// callers that cannot act on the return value still cannot
/// destroy the only salvageable copy. The original bytes stay
/// exactly where they were until a slot is freed and the save is
/// retried — the same refusal the unreadable/over-cap path has
/// always produced, now covering the readable-corrupt, lossy and
/// duplicate-key paths too.
pub fn preserve_corrupt_store(path: &Path, shape: StoreShape) -> bool {
    let bytes = match read_store_bytes(path) {
        Ok(bytes) => bytes,
        Err(_) => return preserve_store_aside(path, "could not be read", true),
    };
    if bytes.iter().all(|b| b.is_ascii_whitespace()) {
        clear_stale_unpreserved(path, &bytes);
        return true;
    }
    let text = crate::mcr::decode_csharp_bytes(&bytes);
    let loadable = matches!(
        (serde_json::from_str::<serde_json::Value>(&text), shape),
        (Ok(serde_json::Value::Object(_)), StoreShape::Object)
            | (Ok(serde_json::Value::Array(_)), StoreShape::Array)
    );
    if loadable {
        if store_text_has_duplicate_keys(&text) {
            return preserve_store_backup_bytes(
                path,
                &bytes,
                "contains duplicate keys that could not all be loaded",
                true,
            );
        }
        clear_stale_unpreserved(path, &bytes);
        return true;
    }
    preserve_store_backup_bytes(path, &bytes, "is corrupt and could not be loaded", true)
}

/// Whether a STRICT-parsed store document contains a duplicate
/// object key at any depth. `serde_json::Value` keeps only the
/// last value for a repeated key, so every check that works on
/// the parsed document is blind to the shadowed spelling — yet
/// the next save re-serializes the parsed form and destroys it.
/// A token scan of the raw text is the only place the duplicate
/// is still visible; keys compare after escape decoding, so
/// `"Email"` and `"Em\u0061il"` collide like they do in the
/// parser. The caller guarantees the text strict-parsed, so the
/// scan may assume well-formed JSON and bail out (not lossy) on
/// anything unexpected — that input is the corrupt guard's case.
fn store_text_has_duplicate_keys(text: &str) -> bool {
    struct Scan<'a> {
        text: &'a str,
        pos: usize,
    }
    impl Scan<'_> {
        fn peek(&self) -> Option<u8> {
            self.text.as_bytes().get(self.pos).copied()
        }
        fn skip_ws(&mut self) {
            while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
                self.pos += 1;
            }
        }
        /// Scan one value; `Ok(true)` once a duplicate key is
        /// found (the rest need not be scanned), `Err` on input
        /// that is not the well-formed JSON the caller promised.
        fn value(&mut self, depth: usize) -> Result<bool, ()> {
            if depth > MAX_SALVAGE_DEPTH {
                return Err(());
            }
            self.skip_ws();
            match self.peek().ok_or(())? {
                b'{' => {
                    self.pos += 1;
                    let mut seen = std::collections::HashSet::new();
                    self.skip_ws();
                    if self.peek() == Some(b'}') {
                        self.pos += 1;
                        return Ok(false);
                    }
                    loop {
                        self.skip_ws();
                        let key = self.string()?;
                        if !seen.insert(key) {
                            return Ok(true);
                        }
                        self.skip_ws();
                        if self.peek() != Some(b':') {
                            return Err(());
                        }
                        self.pos += 1;
                        if self.value(depth + 1)? {
                            return Ok(true);
                        }
                        self.skip_ws();
                        match self.peek().ok_or(())? {
                            b',' => self.pos += 1,
                            b'}' => {
                                self.pos += 1;
                                return Ok(false);
                            }
                            _ => return Err(()),
                        }
                    }
                }
                b'[' => {
                    self.pos += 1;
                    self.skip_ws();
                    if self.peek() == Some(b']') {
                        self.pos += 1;
                        return Ok(false);
                    }
                    loop {
                        if self.value(depth + 1)? {
                            return Ok(true);
                        }
                        self.skip_ws();
                        match self.peek().ok_or(())? {
                            b',' => self.pos += 1,
                            b']' => {
                                self.pos += 1;
                                return Ok(false);
                            }
                            _ => return Err(()),
                        }
                    }
                }
                b'"' => {
                    self.string()?;
                    Ok(false)
                }
                // Number / `true` / `false` / `null`: runs to the
                // next structural delimiter.
                _ => {
                    let start = self.pos;
                    while matches!(self.peek(), Some(b) if !matches!(b, b',' | b'}' | b']' | b' ' | b'\t' | b'\n' | b'\r'))
                    {
                        self.pos += 1;
                    }
                    if self.pos == start {
                        return Err(());
                    }
                    Ok(false)
                }
            }
        }
        /// Scan one string, returning it escape-decoded so key
        /// comparison matches the parser's.
        fn string(&mut self) -> Result<String, ()> {
            if self.peek() != Some(b'"') {
                return Err(());
            }
            self.pos += 1;
            let mut out = String::new();
            loop {
                let ch = self.text[self.pos..].chars().next().ok_or(())?;
                self.pos += ch.len_utf8();
                match ch {
                    '"' => return Ok(out),
                    '\\' => {
                        let esc = self.text[self.pos..].chars().next().ok_or(())?;
                        self.pos += esc.len_utf8();
                        match esc {
                            '"' => out.push('"'),
                            '\\' => out.push('\\'),
                            '/' => out.push('/'),
                            'b' => out.push('\u{8}'),
                            'f' => out.push('\u{c}'),
                            'n' => out.push('\n'),
                            'r' => out.push('\r'),
                            't' => out.push('\t'),
                            'u' => {
                                let unit = self.hex4()?;
                                if (0xD800..0xDC00).contains(&unit) {
                                    // High surrogate: a strict parse
                                    // guarantees the `\uDC00`-`\uDFFF`
                                    // partner follows.
                                    if !self.text[self.pos..].starts_with("\\u") {
                                        return Err(());
                                    }
                                    self.pos += 2;
                                    let low = self.hex4()?;
                                    let c = 0x10000
                                        + ((unit - 0xD800) << 10)
                                        + low.checked_sub(0xDC00).ok_or(())?;
                                    out.push(char::from_u32(c).ok_or(())?);
                                } else {
                                    out.push(char::from_u32(unit).ok_or(())?);
                                }
                            }
                            _ => return Err(()),
                        }
                    }
                    _ => out.push(ch),
                }
            }
        }
        fn hex4(&mut self) -> Result<u32, ()> {
            let digits = self.text.get(self.pos..self.pos + 4).ok_or(())?;
            let value = u32::from_str_radix(digits, 16).map_err(|_| ())?;
            self.pos += 4;
            Ok(value)
        }
    }
    Scan { text, pos: 0 }.value(0).unwrap_or(false)
}

/// Preserve a store file's exact bytes as `<file>.bak` before a save
/// overwrites it, for callers that know the load was LOSSY even
/// though the file parsed as the expected shape — e.g. the launcher
/// store dropping a malformed `Hotkeys[]` element, truncating an
/// over-cap list, or ignoring unknown keys: the first save-on-close
/// used to destroy that content silently because
/// [`preserve_corrupt_store`] (correctly) saw a valid document.
/// Same `.bak` discipline as [`preserve_corrupt_store`]: owner-only
/// tmp+rename replace, identical `.bak` left alone, another user's
/// `.bak` entry bypassed for a backup slot of our own — and the
/// same refusal when no slot can take the copy: returns `false`
/// and [`write_json_atomic`] then refuses the save rather than
/// destroy entries the load already dropped once.
pub fn preserve_store_backup(path: &Path) -> bool {
    let bytes = match read_store_bytes(path) {
        Ok(bytes) => bytes,
        Err(_) => return preserve_store_aside(path, "could not be read", true),
    };
    if bytes.iter().all(|b| b.is_ascii_whitespace()) {
        clear_stale_unpreserved(path, &bytes);
        return true;
    }
    preserve_store_backup_bytes(
        path,
        &bytes,
        "contains entries that could not be loaded",
        true,
    )
}

/// Preserve-before-save for this module's stores and sibling
/// stores in other crates (ui `launcher_settings.json` /
/// `launcher.json`, app `scheduled.json`): a
/// valid-shaped but LOSSY document (entries load drops/clamps —
/// see the `*_document_is_lossy` checks) is `.bak`-preserved like
/// the launcher store's, anything else goes through the corrupt
/// guard (which also catches shadowed duplicate keys). An
/// unreadable/over-cap/non-regular file reads as
/// not-lossy here and lands in the corrupt guard, which renames
/// our own file aside, or leaves another user's file (or a
/// non-regular node) in place for the save to refuse. Returns
/// whether the save may proceed (see [`preserve_corrupt_store`]).
pub fn preserve_store_before_save(
    path: &Path,
    shape: StoreShape,
    is_lossy: fn(&str) -> bool,
) -> bool {
    let lossy_on_disk = read_store_text(path)
        .ok()
        .is_some_and(|text| is_lossy(&text));
    if lossy_on_disk {
        preserve_store_backup(path)
    } else {
        preserve_corrupt_store(path, shape)
    }
}

/// Backup slots tried for one store: `<file>.bak`, then
/// `<file>.bak.1` … `<file>.bak.15`. The numbered slots exist for
/// the shared-directory case where `.bak` itself belongs to
/// another user (or is a non-regular node): that entry is never
/// renamed over, removed or rewritten, so our copy needs a name
/// of its own. Sixteen slots bound the search when a directory is
/// planted with other-owned entries; the first usable slot wins,
/// so repeated preserves keep reusing the same numbered slot
/// rather than littering a new one per save.
const MAX_BAK_SLOTS: usize = 16;

fn bak_candidate(path: &Path, slot: usize) -> PathBuf {
    let mut bak_os = path.as_os_str().to_os_string();
    if slot == 0 {
        bak_os.push(".bak");
    } else {
        bak_os.push(format!(".bak.{slot}"));
    }
    PathBuf::from(bak_os)
}

/// Whether the directory entry described by `md` (from
/// `symlink_metadata`, so a symlink reports its own owner, not its
/// target's) belongs to another user. Non-unix platforms have no
/// per-entry owner to protect here, so this is always false.
fn entry_other_owned(md: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        is_other_owned(md)
    }
    #[cfg(not(unix))]
    {
        let _ = md;
        false
    }
}

/// Whether a backup slot may be used for our copy / rename-aside:
/// a missing slot, or our own regular file or symlink (replacing
/// our own symlink replaces the link itself, never its target —
/// a planted `.bak` symlink at a victim file stays harmless, and
/// a hard link of ours keeps serving the old content under its
/// other name). Another user's entry of ANY kind — regular,
/// symlink, hard link, node — is never renamed over, removed or
/// rewritten, and neither is a non-regular node of our own (a
/// FIFO/directory planted at `.bak` is left for its owner; the
/// copy goes to the next slot). Pure decision, split out so the
/// owner cases are testable without a second uid.
fn bak_slot_usable(exists: bool, other_owned: bool, regular_or_symlink: bool) -> bool {
    !exists || (!other_owned && regular_or_symlink)
}

fn bak_slot_is_usable(bak: &Path) -> bool {
    match fs::symlink_metadata(bak) {
        Ok(md) => bak_slot_usable(
            true,
            entry_other_owned(&md),
            md.file_type().is_file() || md.file_type().is_symlink(),
        ),
        // A missing slot is ours to create; any other metadata
        // failure (directory search denied, …) is not proof the
        // slot is free, so skip it like a blocked one.
        Err(e) => e.kind() == io::ErrorKind::NotFound,
    }
}

/// Whether backup slot `bak` resolves to the very file the store
/// at `path` resolves to — a `.bak` symlink or hard link to the
/// store, the store symlinked onto its own `.bak` slot, or any
/// spelling of those. Such a slot's bytes are identical to the
/// original only because it IS the original: counting it as the
/// preserved copy lets the save destroy the only copy (an
/// in-place save rewrites the shared inode, a rename save
/// replaces the target the slot link points at). Identity first
/// (catches hard links, whose canonical paths differ), canonical
/// path second (catches a symlink alias whose identity probe
/// cannot open the file).
fn bak_slot_aliases_store(path: &Path, bak: &Path) -> bool {
    let identity = recent_file_identity(path);
    if identity.is_some() && identity == recent_file_identity(bak) {
        return true;
    }
    match (fs::canonicalize(path), fs::canonicalize(bak)) {
        (Ok(store), Ok(slot)) => store == slot,
        _ => false,
    }
}

/// Whether `bak` is another name for the store's own directory
/// ENTRY (a hard link to the store file, or to the store link
/// itself): `rename(path, bak)` is then a no-op success that
/// moves nothing, so a rename-aside preserve claiming that slot
/// would leave the original in place for the save to refuse —
/// or, where the writer's own re-check also mistook the alias
/// for a preserved copy, destroy. Unix-only entry identity; off
/// unix the copy preserve's alias check still covers the
/// readable case.
fn bak_entry_is_store_entry(path: &Path, bak: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match (fs::symlink_metadata(path), fs::symlink_metadata(bak)) {
            (Ok(store), Ok(slot)) => store.dev() == slot.dev() && store.ino() == slot.ino(),
            _ => false,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (path, bak);
        false
    }
}

/// Landing-path keys of every live store that shares `path`'s
/// directory: `path` itself plus the known sibling stores
/// (settings/recent/license/launcher/scheduler) beside it. A
/// backup or lock slot that IS one of those landing paths does
/// not hold a backup or a lock at all — it holds that store
/// (a sibling symlinked onto this store's `.bak` slot, this
/// store symlinked onto its own `.lock` slot) — so replacing,
/// renaming over or stale-removing the slot would destroy the
/// store that lands there. Compared by [`snapshot_key`] so
/// `./` and symlinked-parent spellings still match. A sibling
/// that is a plain regular file contributes only its own name,
/// which no `.bak`/`.lock` slot of another store can equal.
fn live_store_landing_keys(path: &Path) -> Vec<PathBuf> {
    let dir = match path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d,
        _ => Path::new("."),
    };
    let mut keys = Vec::new();
    if let Ok(target) = resolve_symlink_target(path) {
        keys.push(snapshot_key(&target));
    }
    for name in [
        SETTINGS_FILE,
        RECENT_FILE,
        LICENSE_FILE,
        LAUNCHER_SETTINGS_FILE,
        LAUNCHER_FILE,
        SCHEDULED_FILE,
    ] {
        let sibling = dir.join(name);
        if snapshot_key(&sibling) == snapshot_key(path) {
            continue;
        }
        if let Ok(target) = resolve_symlink_target(&sibling) {
            keys.push(snapshot_key(&target));
        }
    }
    keys.sort();
    keys.dedup();
    keys
}

/// Whether backup slot `bak` is a copy this slot owns outright:
/// a regular-file ENTRY (not a symlink to somewhere else) with,
/// on unix, a single link. Only such a slot can count as
/// already preserved when its bytes happen to match: a symlink
/// or hard link to another live file — the store itself, its
/// `.lock` slot (stale-removed by the very save being
/// preserved for), a sibling store or its backup — matches
/// only until that file is rewritten or removed, taking the
/// "preserved" copy with it. An alias slot instead falls
/// through to the copy below, whose rename replaces the alias
/// entry with a real copy while the aliased file stays put.
/// Off unix the link count is not available here, so a
/// hard-linked alias to a file other than the store can still
/// count as preserved there; the store-alias check in the
/// caller still covers the store itself.
fn bak_slot_is_own_copy(bak: &Path) -> bool {
    let Ok(md) = fs::symlink_metadata(bak) else {
        return false;
    };
    if !md.file_type().is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        md.nlink() == 1
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// A store whose original bytes a preserve step needed to copy
/// or rename aside but could not: every backup slot blocked, the
/// slot writes erroring, or an unreadable/over-cap file that
/// could not be moved. Recorded in-process so
/// [`write_json_atomic`] — the one writer every store save goes
/// through, including sibling-crate callers that cannot act on
/// the preserve return value — refuses to overwrite the original
/// until a preserve succeeds. `bytes` is the exact readable
/// content that still needs a backup slot, or `None` when the
/// content could not be read at all (the rename-aside case).
/// Entries are matched by path identity (the preserve path, its
/// resolved symlink target, its canonical form) and, on unix,
/// by device+inode, so a save spelled through the link, the
/// target or a hard-link alias is refused alike. An entry whose
/// bytes no longer match the file is stale — the file changed
/// underneath us — and is dropped instead of refusing.
#[derive(Clone)]
struct UnpreservedStore {
    /// Path the preserve was attempted for; backup slots are its
    /// siblings, so a retry must use the same base.
    slot_base: PathBuf,
    keys: Vec<PathBuf>,
    inode: Option<(u64, u64)>,
    bytes: Option<Vec<u8>>,
    reason: &'static str,
    error_kind: io::ErrorKind,
    error_detail: String,
}

static UNPRESERVED_STORES: Mutex<Vec<UnpreservedStore>> = Mutex::new(Vec::new());

fn unpreserved_stores() -> std::sync::MutexGuard<'static, Vec<UnpreservedStore>> {
    // A poisoned lock just means a previous holder panicked
    // mid-update; the entries stay valid, so recover.
    UNPRESERVED_STORES.lock().unwrap_or_else(|e| e.into_inner())
}

/// Path spellings that name the same store for
/// [`UnpreservedStore`] matching: the path as given (parent
/// canonicalized, final component verbatim — see
/// [`snapshot_key`]), its resolved symlink target, and its fully
/// canonical form when it exists.
fn store_identity_keys(path: &Path) -> Vec<PathBuf> {
    let mut keys = vec![snapshot_key(path)];
    if let Ok(target) = resolve_symlink_target(path) {
        keys.push(snapshot_key(&target));
    }
    if let Ok(canon) = fs::canonicalize(path) {
        keys.push(canon);
    }
    keys.sort();
    keys.dedup();
    keys
}

fn store_inode(path: &Path) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        fs::metadata(path).ok().map(|md| (md.dev(), md.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

fn unpreserved_matches(
    entry: &UnpreservedStore,
    keys: &[PathBuf],
    inode: Option<(u64, u64)>,
) -> bool {
    entry.keys.iter().any(|k| keys.contains(k)) || (inode.is_some() && entry.inode == inode)
}

/// Record (or replace) the failed preserve for `path`, so the
/// writer refuses until a preserve succeeds.
fn record_unpreserved(
    path: &Path,
    bytes: Option<&[u8]>,
    reason: &'static str,
    error_kind: io::ErrorKind,
    error_detail: String,
) {
    let keys = store_identity_keys(path);
    let inode = store_inode(path);
    let mut entries = unpreserved_stores();
    entries.retain(|e| !unpreserved_matches(e, &keys, inode));
    entries.push(UnpreservedStore {
        slot_base: path.to_path_buf(),
        keys,
        inode,
        bytes: bytes.map(<[u8]>::to_vec),
        reason,
        error_kind,
        error_detail,
    });
}

/// Drop every failed-preserve record for `path`: a preserve just
/// succeeded, or the original is no longer at the path (renamed
/// aside, removed, replaced by a node the writer refuses).
fn clear_unpreserved(path: &Path) {
    let keys = store_identity_keys(path);
    let inode = store_inode(path);
    clear_unpreserved_matching(&keys, inode);
}

/// [`clear_unpreserved`] by identity captured before the
/// original moved (a rename-aside takes the inode with it, so
/// the path alone no longer identifies the record).
fn clear_unpreserved_matching(keys: &[PathBuf], inode: Option<(u64, u64)>) {
    unpreserved_stores().retain(|e| !unpreserved_matches(e, keys, inode));
}

/// Drop failed-preserve records for `path` that the current
/// content has made stale: the file now holds `current` and a
/// preserve step judged that content needs no backup. A record
/// for these exact bytes is kept — another preserve judgment
/// (a different store shape sharing the path) may still need
/// them backed up before any overwrite.
fn clear_stale_unpreserved(path: &Path, current: &[u8]) {
    let keys = store_identity_keys(path);
    let inode = store_inode(path);
    unpreserved_stores()
        .retain(|e| !(unpreserved_matches(e, &keys, inode) && e.bytes.as_deref() != Some(current)));
}

/// What [`preserve_store_aside`] may do with an unreadable /
/// over-cap store. Pure decision, split out so the owner cases
/// are testable without a second uid (and without root, whose
/// reads ignore the mode bits an unreadable test would set).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AsideDecision {
    /// Our own non-empty regular file (directly, through our own
    /// symlink to our own file, or one hard link of ours): rename
    /// it aside as before.
    RenameAside,
    /// The entry at the store path, or the file it resolves to,
    /// belongs to another user. Renaming it aside would move
    /// their inode (or their link) out from under its path and
    /// let the save mint a replacement of ours in its place —
    /// exactly the takeover the other-owned in-place writer
    /// exists to prevent. Leave it; [`write_json_atomic`]
    /// refuses the save instead of overwriting unloaded bytes.
    LeaveOtherOwned,
    /// Missing/dangling, empty, or non-regular: nothing to move;
    /// the save creates the file fresh or refuses the node.
    NothingToPreserve,
}

fn aside_decision(
    entry_other_owned: bool,
    target_other_owned: bool,
    target_is_regular: bool,
    target_len: u64,
) -> AsideDecision {
    if !target_is_regular || target_len == 0 {
        AsideDecision::NothingToPreserve
    } else if entry_other_owned || target_other_owned {
        AsideDecision::LeaveOtherOwned
    } else {
        AsideDecision::RenameAside
    }
}

/// Rename a store that could not be read (see
/// [`preserve_corrupt_store`]) aside to a backup slot before the
/// save replaces it. Only a non-empty regular file of our own is
/// moved — renaming needs directory write access, not file read
/// access, so this preserves exactly the bytes a copy could not
/// reach, and an over-cap file is preserved without being read or
/// copied. A symlinked store moves the LINK (the target's bytes
/// stay where they were, reachable through the `.bak` link); a
/// hard-linked store moves one link and the other keeps serving
/// the content. Another user's store — the file itself, a hard
/// link to it, their symlink, or our symlink to their file — is
/// never moved (see [`AsideDecision::LeaveOtherOwned`]); the
/// save that follows refuses instead. The destination slot is
/// chosen by [`bak_slot_usable`], so an other-owned `.bak` is
/// bypassed for `.bak.1` etc. rather than renamed over. A
/// missing/empty/non-regular path preserves nothing: the save
/// either creates the file fresh or refuses the node outright.
///
/// Returns whether the save may proceed. When the original had
/// to stay — another user's file, every slot blocked, every
/// rename erroring — the failure is recorded for
/// [`write_json_atomic`] and `false` is returned, so the save
/// refuses with the original intact instead of overwriting
/// bytes nobody loaded. `log` is off for the writer's own
/// retry, whose refusal error carries the message instead.
fn preserve_store_aside(path: &Path, reason: &'static str, log: bool) -> bool {
    // Identity before any rename: clearing a record after the
    // original moved aside needs the inode it took with it.
    let keys = store_identity_keys(path);
    let inode = store_inode(path);
    let (Ok(entry_md), Ok(target_md)) = (fs::symlink_metadata(path), fs::metadata(path)) else {
        // Missing or dangling: nothing at the path to destroy,
        // and any earlier failed-preserve record is stale.
        clear_unpreserved_matching(&keys, inode);
        return true;
    };
    // The refusal kind mirrors the writer's own guard, so a
    // save refused for an unpreserved original reports the same
    // kind whether it is caught here or there.
    let error_kind = if target_md.len() > MAX_STORE_BYTES {
        io::ErrorKind::InvalidData
    } else {
        io::ErrorKind::PermissionDenied
    };
    match aside_decision(
        entry_other_owned(&entry_md),
        entry_other_owned(&target_md),
        target_md.is_file(),
        target_md.len(),
    ) {
        AsideDecision::NothingToPreserve => {
            clear_unpreserved_matching(&keys, inode);
            return true;
        }
        AsideDecision::LeaveOtherOwned => {
            if log {
                crate::err_line!(
                    "openrecorder: {} {reason} and is owned by another user; \
                     leaving it in place — the save will refuse rather than replace it",
                    path.display()
                );
            }
            record_unpreserved(
                path,
                None,
                reason,
                error_kind,
                "the file is owned by another user".to_string(),
            );
            return false;
        }
        AsideDecision::RenameAside => {}
    }
    let mut last_err: Option<io::Error> = None;
    for slot in 0..MAX_BAK_SLOTS {
        let bak = bak_candidate(path, slot);
        // Live landing keys are recomputed per slot, not once
        // before the loop: a sibling store link retargeted onto
        // a later slot while earlier slots were tried must not
        // have its landing file renamed over.
        if !bak_slot_is_usable(&bak)
            || live_store_landing_keys(path).contains(&snapshot_key(&bak))
            || bak_entry_is_store_entry(path, &bak)
        {
            // A slot that is a live store's landing path (this
            // store's own, or a sibling store symlinked onto
            // the slot), or another name for this store's
            // entry, cannot receive the rename-aside (see the
            // helpers): the first would unlink/replace that
            // store, the second is a no-op rename that
            // preserves nothing. A later slot still can.
            continue;
        }
        // Re-judge immediately before the rename: the store
        // entry/target judged above must still be the file
        // being moved (a retarget/replace since the decision
        // would move an unjudged file aside and leave the
        // judged original for the save to destroy), and the
        // slot must still be usable and not a live landing
        // path. A changed store ends the preserve — the writer
        // refuses and a retry re-judges the current file; a
        // changed slot just moves to the next one.
        let store_unchanged = fs::symlink_metadata(path)
            .is_ok_and(|md| entry_identity_unchanged(&entry_md, &md))
            && fs::metadata(path).is_ok_and(|md| entry_identity_unchanged(&target_md, &md));
        if !store_unchanged {
            last_err = Some(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} changed while preserving it aside", path.display()),
            ));
            break;
        }
        if !bak_slot_is_usable(&bak)
            || live_store_landing_keys(path).contains(&snapshot_key(&bak))
            || bak_entry_is_store_entry(path, &bak)
        {
            continue;
        }
        match fs::rename(path, &bak) {
            Ok(()) => {
                sync_parent_dir(path);
                if log {
                    crate::err_line!(
                        "openrecorder: {} {reason}; original preserved at {}",
                        path.display(),
                        bak.display()
                    );
                }
                clear_unpreserved_matching(&keys, inode);
                return true;
            }
            // A slot that raced us (swapped for another user's
            // entry, directory made read-only, …) must not end
            // the preserve: the store is still in place, so try
            // the next usable slot before giving up.
            Err(e) => last_err = Some(e),
        }
    }
    let detail = match &last_err {
        Some(e) => e.to_string(),
        None => "every backup slot is owned by another user, not a regular file, or aliases a live store".to_string(),
    };
    if log {
        crate::err_line!(
            "openrecorder: {} {reason}; preserving it aside failed: {detail} — \
             the save will refuse rather than replace it",
            path.display()
        );
    }
    record_unpreserved(path, None, reason, error_kind, detail);
    false
}

/// Copy readable-but-unloadable store `bytes` (corrupt, lossy or
/// duplicate-key) into the first usable backup slot. Returns
/// whether the save may proceed: when no slot can take the copy
/// — all sixteen blocked, or every slot write erroring — the
/// failure is recorded for [`write_json_atomic`] and `false` is
/// returned, so the save refuses with the original intact
/// instead of destroying the only salvageable copy. `log` is
/// off for the writer's own retry, whose refusal error carries
/// the message instead.
fn preserve_store_backup_bytes(path: &Path, bytes: &[u8], reason: &'static str, log: bool) -> bool {
    // Replace the chosen backup slot itself via tmp + rename,
    // never truncate in place and never write through it: a
    // symlinked slot would otherwise clobber its target with
    // corrupt-store bytes, a hard-linked one would rewrite the
    // other link, and a pre-existing group/world-readable slot
    // would keep its loose mode around credential bytes (the
    // 0600 creation mode only applies to a fresh file). The fresh
    // tmp is owner-only from creation, so the replacement always
    // is too. No attribute preservation: an ACL/xattr on a
    // previous backup must not re-loosen the owner-only
    // replacement. A slot owned by another user — regular,
    // symlink or hard link — is not replaced, removed or
    // rewritten in place either (rewriting it would destroy
    // their backup and land credential bytes under whatever
    // sharing its mode grants); the copy goes to the first
    // usable slot of our own instead (see [`bak_slot_usable`]).
    let mut last_err: Option<io::Error> = None;
    for slot in 0..MAX_BAK_SLOTS {
        let bak = bak_candidate(path, slot);
        // Fresh live landing keys per slot (see
        // `preserve_store_aside`); the commit guard below
        // re-judges again after the tmp write.
        if !bak_slot_is_usable(&bak) || live_store_landing_keys(path).contains(&snapshot_key(&bak))
        {
            // A live store's landing path cannot hold the copy:
            // that store's save lands there and would overwrite
            // it (see `live_store_landing_keys`). A later slot
            // still can.
            continue;
        }
        // Identical backup left alone — but only compare through
        // the guarded read: a slot symlinked at a FIFO/device
        // must not block or stream forever here, and a
        // different-length backup cannot be identical anyway.
        // Only a usable (our own) slot is compared: an identical
        // other-owned `.bak` is still bypassed, so the preserved
        // bytes also exist in a copy we own. A slot aliasing
        // another live file is not identical-by-preservation
        // either — the store itself, its `.lock` slot, a
        // sibling store — because that file's next rewrite or
        // removal takes the match with it (see
        // `bak_slot_is_own_copy`); it falls through to the copy
        // below, whose rename replaces the alias entry with a
        // real copy while the aliased file stays put.
        if fs::metadata(&bak).is_ok_and(|md| md.is_file() && md.len() == bytes.len() as u64)
            && bak_slot_is_own_copy(&bak)
            && !bak_slot_aliases_store(path, &bak)
            && read_store_bytes(&bak).is_ok_and(|existing| existing == bytes)
            // Re-judged after the read: a slot that became a
            // live store's landing path, another user's entry
            // or an alias during the read no longer counts as
            // the preserved copy (that file's next rewrite
            // would take the match with it); it falls through
            // to the guarded copy / next slot instead.
            && bak_slot_is_usable(&bak)
            && bak_slot_is_own_copy(&bak)
            && !bak_slot_aliases_store(path, &bak)
            && !live_store_landing_keys(path).contains(&snapshot_key(&bak))
        {
            // Already preserved in a slot of our own (an earlier
            // save, or the user freed/copied a slot by hand).
            clear_unpreserved(path);
            return true;
        }
        // The slot was judged usable and not a live store's
        // landing path above; re-judge at the commit point,
        // because a sibling store link retargeted onto this
        // slot during the tmp write would otherwise have its
        // landing file clobbered by the backup copy. A guard
        // refusal is just another slot failure: the loop moves
        // to the next slot with the original still in place.
        let slot_guard = || {
            if bak_slot_is_usable(&bak)
                && !live_store_landing_keys(path).contains(&snapshot_key(&bak))
            {
                Ok(())
            } else {
                Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "{} changed while preserving a backup — trying the next slot",
                        bak.display()
                    ),
                ))
            }
        };
        match atomic_replace_guarded(&bak, bytes, 0o600, false, &slot_guard, &mut || {}) {
            Ok(()) => {
                if log {
                    crate::err_line!(
                        "openrecorder: {} {reason}; original preserved at {}",
                        path.display(),
                        bak.display()
                    );
                }
                clear_unpreserved(path);
                return true;
            }
            // As in `preserve_store_aside`: a slot that raced us
            // must not end the preserve while the bytes are still
            // only in memory — try the next usable slot.
            Err(e) => last_err = Some(e),
        }
    }
    let (error_kind, detail) = match &last_err {
        Some(e) => (e.kind(), e.to_string()),
        None => (
            io::ErrorKind::PermissionDenied,
            "every backup slot is owned by another user, not a regular file, or aliases a live store".to_string(),
        ),
    };
    if log {
        crate::err_line!(
            "openrecorder: {} {reason}; preserving it failed: {detail} — \
             the save will refuse rather than replace it",
            path.display()
        );
    }
    record_unpreserved(path, Some(bytes), reason, error_kind, detail);
    false
}

/// Parse a store document, salvaging minor syntax damage.
///
/// Strict parse first: a valid document returns exactly what
/// `serde_json` produces (duplicate keys last-wins, unknown keys
/// verbatim) and never goes through repair. Only when strict parsing
/// fails — a torn write missing the final `}`/`]`, a trailing comma,
/// a hand-edited `NaN`/`Infinity` in one field, JSONC
/// comments (`//`/`/* */` outside strings), an
/// unterminated last string, a lone-surrogate `\u` escape — is the
/// text run through the bounded
/// repair in [`repair_store_json`] and parsed again, so the intact
/// fields survive and only the damaged field falls back to its
/// default via the callers' per-field lenient probes. Repair never
/// invents values (a damaged token becomes `null`, an incomplete
/// member is dropped) and refuses ambiguous input (oversized or
/// absurdly nested text), which keeps the old
/// whole-document-defaults fallback. Two concatenated documents
/// (sync splice / append after a torn save) salvage the FIRST
/// complete document: saves are atomic replaces, never appends, so
/// there is no evidence the second is newer, and trailing garbage
/// after a complete document is dropped the same way. Note the
/// file on disk is still
/// corrupt after a salvaged load, so [`preserve_corrupt_store`]
/// deliberately keeps using the STRICT parse: the first save still
/// preserves the original bytes as `.bak`.
pub fn parse_store_value(text: &str) -> Option<serde_json::Value> {
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(text) {
        return Some(value);
    }
    let repaired = repair_store_json(text)?;
    serde_json::from_str::<serde_json::Value>(&repaired).ok()
}

/// Salvage bounds: stores are small config documents; anything bigger
/// or deeper than this is not a hand-edit/torn-write accident worth
/// guessing at, and the caps keep repair linear and stack-safe.
const MAX_SALVAGE_BYTES: usize = 4 * 1024 * 1024;
const MAX_SALVAGE_DEPTH: usize = 512;

#[derive(Clone, Copy, PartialEq, Eq)]
enum FrameKind {
    Object,
    Array,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Object: expecting a member key (or the closing brace).
    Key,
    /// Object: key read, expecting `:`.
    Colon,
    /// Expecting a value (object member value or array element).
    Value,
    /// A member/element just completed; expecting `,` or the closer.
    AfterValue,
}

struct Frame {
    kind: FrameKind,
    phase: Phase,
    /// Output length to truncate back to in order to drop the current
    /// incomplete member — just before its preceding comma, or just
    /// after the opener for the first member.
    member_start: usize,
    member_started: bool,
    has_member: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TokenPos {
    Key,
    Value,
}

/// Prepare to emit a string/scalar token (or, with `container`, an
/// opening bracket): insert a missing `:`/`,` where the grammar
/// position makes the intent unambiguous. `None` = ambiguous input
/// (a second top-level document, a container where a key belongs) —
/// salvage refuses rather than guess.
fn prepare_token(
    out: &mut Vec<u8>,
    stack: &mut [Frame],
    top_done: bool,
    container: bool,
) -> Option<TokenPos> {
    let Some(top) = stack.last_mut() else {
        // Top level: one document only. Anything after a completed
        // top-level value is a sync splice of two documents — which
        // one wins is not ours to guess.
        return if top_done {
            None
        } else {
            Some(TokenPos::Value)
        };
    };
    match (top.kind, top.phase) {
        (FrameKind::Object, Phase::Key) => {
            if container {
                None
            } else {
                top.member_started = true;
                Some(TokenPos::Key)
            }
        }
        (FrameKind::Object, Phase::Colon) => {
            // Missing colon: `"key" value`.
            out.push(b':');
            top.phase = Phase::Value;
            Some(TokenPos::Value)
        }
        (FrameKind::Object, Phase::Value) => Some(TokenPos::Value),
        (FrameKind::Object, Phase::AfterValue) => {
            // Missing comma: the next token starts a new member, so
            // it must be a key.
            if container {
                None
            } else {
                top.member_start = out.len();
                out.push(b',');
                top.phase = Phase::Key;
                top.member_started = true;
                Some(TokenPos::Key)
            }
        }
        (FrameKind::Array, Phase::Value) => {
            top.member_started = true;
            Some(TokenPos::Value)
        }
        (FrameKind::Array, Phase::AfterValue) => {
            // Missing comma between elements.
            top.member_start = out.len();
            out.push(b',');
            top.phase = Phase::Value;
            top.member_started = true;
            Some(TokenPos::Value)
        }
        (FrameKind::Array, Phase::Key | Phase::Colon) => None,
    }
}

fn complete_value(stack: &mut [Frame], top_done: &mut bool) {
    match stack.last_mut() {
        Some(top) => {
            top.phase = Phase::AfterValue;
            top.has_member = true;
        }
        None => *top_done = true,
    }
}

/// Close the innermost frame: drop an incomplete member (dangling
/// key, missing value becomes `null`, kept trailing comma removed),
/// emit the closer, and mark the parent member complete.
fn close_frame(out: &mut Vec<u8>, stack: &mut Vec<Frame>, top_done: &mut bool) {
    let Some(frame) = stack.pop() else {
        return;
    };
    match (frame.kind, frame.phase) {
        (FrameKind::Object, Phase::Value) => out.extend_from_slice(b"null"),
        (FrameKind::Object, Phase::Key | Phase::Colon) => {
            out.truncate(frame.member_start.min(out.len()))
        }
        (FrameKind::Array, Phase::Value) if !frame.member_started => {
            out.truncate(frame.member_start.min(out.len()))
        }
        _ => {}
    }
    out.push(match frame.kind {
        FrameKind::Object => b'}',
        FrameKind::Array => b']',
    });
    complete_value(stack, top_done);
}

/// Strict JSON number grammar. Magnitude is not judged here:
/// `1e999` overflows `f64` but is a valid JSON number (the
/// arbitrary-precision parse keeps its spelling), and the
/// per-field load coercions clamp it exactly like the strict
/// path does — nulling it in salvage would make the same
/// stored value heal differently depending on unrelated
/// syntax damage elsewhere in the document.
fn is_json_number_token(token: &str) -> bool {
    let bytes = token.as_bytes();
    let mut i = 0;
    if bytes.get(i) == Some(&b'-') {
        i += 1;
    }
    match bytes.get(i) {
        Some(b'0') => i += 1,
        Some(b'1'..=b'9') => {
            while bytes.get(i).is_some_and(u8::is_ascii_digit) {
                i += 1;
            }
        }
        _ => return false,
    }
    if bytes.get(i) == Some(&b'.') {
        i += 1;
        if !bytes.get(i).is_some_and(u8::is_ascii_digit) {
            return false;
        }
        while bytes.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
    }
    if matches!(bytes.get(i), Some(b'e' | b'E')) {
        i += 1;
        if matches!(bytes.get(i), Some(b'+' | b'-')) {
            i += 1;
        }
        if !bytes.get(i).is_some_and(u8::is_ascii_digit) {
            return false;
        }
        while bytes.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
    }
    i == bytes.len()
}

/// Bounded syntax repair for [`parse_store_value`]. One linear scan
/// tracking string/escape state and the bracket stack; see
/// `parse_store_value` for the contract. Returns `None` for
/// ambiguous/oversized input instead of guessing.
fn repair_store_json(text: &str) -> Option<String> {
    if text.len() > MAX_SALVAGE_BYTES {
        return None;
    }
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len() + 16);
    let mut stack: Vec<Frame> = Vec::new();
    let mut top_done = false;
    // The top-level value was an object/array (every store shape):
    // once it completes, anything after it is a spliced second
    // document or trailing garbage and is dropped (first wins).
    let mut top_was_container = false;
    let mut in_string = false;
    let mut string_pos = TokenPos::Value;
    // Output length before a trailing incomplete escape (`\` or
    // `\u12` at EOF): truncated away before the closing quote.
    let mut incomplete_escape: Option<usize> = None;
    let mut i = 0;
    while i < bytes.len() {
        if top_done && top_was_container && stack.is_empty() {
            break;
        }
        let b = bytes[i];
        if in_string {
            match b {
                b'"' => {
                    out.push(b);
                    in_string = false;
                    match string_pos {
                        TokenPos::Key => {
                            if let Some(top) = stack.last_mut() {
                                top.phase = Phase::Colon;
                            }
                        }
                        TokenPos::Value => complete_value(&mut stack, &mut top_done),
                    }
                    i += 1;
                }
                b'\\' => {
                    let Some(&next) = bytes.get(i + 1) else {
                        incomplete_escape = Some(out.len());
                        break;
                    };
                    match next {
                        b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => {
                            out.push(b'\\');
                            out.push(next);
                            i += 2;
                        }
                        b'u' => {
                            let hex = bytes.get(i + 2..i + 6);
                            if hex.is_some_and(|h| h.iter().all(u8::is_ascii_hexdigit)) {
                                let unit = u16::from_str_radix(
                                    std::str::from_utf8(hex.unwrap()).unwrap_or("0"),
                                    16,
                                )
                                .unwrap_or(0);
                                if (0xD800..0xDC00).contains(&unit) {
                                    // High surrogate: only valid as half
                                    // of a pair. A torn/hand-edited lone
                                    // half makes serde_json reject the
                                    // WHOLE document, so degrade it to
                                    // U+FFFD instead of passing it
                                    // through and losing every field.
                                    let pair = (bytes.get(i + 6) == Some(&b'\\')
                                        && bytes.get(i + 7) == Some(&b'u'))
                                    .then(|| bytes.get(i + 8..i + 12))
                                    .flatten()
                                    .filter(|h| h.iter().all(u8::is_ascii_hexdigit))
                                    .and_then(|h| {
                                        u16::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok()
                                    })
                                    .is_some_and(|low| (0xDC00..0xE000).contains(&low));
                                    if pair {
                                        out.extend_from_slice(&bytes[i..i + 12]);
                                        i += 12;
                                    } else {
                                        out.extend_from_slice(b"\\ufffd");
                                        i += 6;
                                    }
                                } else if (0xDC00..0xE000).contains(&unit) {
                                    // Lone low surrogate: same U+FFFD
                                    // degradation as above.
                                    out.extend_from_slice(b"\\ufffd");
                                    i += 6;
                                } else {
                                    out.extend_from_slice(&bytes[i..i + 6]);
                                    i += 6;
                                }
                            } else if bytes[i + 2..].iter().all(u8::is_ascii_hexdigit) {
                                // `\u12` torn at EOF.
                                incomplete_escape = Some(out.len());
                                break;
                            } else {
                                // Not an escape: keep the literal
                                // backslash (`C:\users` hand-edit).
                                out.extend_from_slice(b"\\\\u");
                                i += 2;
                            }
                        }
                        _ => {
                            // Invalid escape (`\m` in a Windows path):
                            // double the backslash so the literal
                            // character survives.
                            out.extend_from_slice(b"\\\\");
                            if next < 0x20 {
                                out.extend_from_slice(format!("\\u{next:04x}").as_bytes());
                            } else {
                                out.push(next);
                            }
                            i += 2;
                        }
                    }
                }
                0x00..=0x1f => {
                    // Raw control character (hand-edited newline in a
                    // string): escape it.
                    match b {
                        b'\n' => out.extend_from_slice(b"\\n"),
                        b'\r' => out.extend_from_slice(b"\\r"),
                        b'\t' => out.extend_from_slice(b"\\t"),
                        _ => out.extend_from_slice(format!("\\u{b:04x}").as_bytes()),
                    }
                    i += 1;
                }
                _ => {
                    out.push(b);
                    i += 1;
                }
            }
            continue;
        }
        match b {
            // UTF-8 BOM outside a string (an editor re-save).
            0xef if bytes.get(i + 1..i + 3) == Some(&[0xbb, 0xbf][..]) => {
                i += 3;
            }
            b' ' | b'\t' | b'\n' | b'\r' => {
                out.push(b);
                i += 1;
            }
            b'{' | b'[' => {
                if stack.is_empty() {
                    top_was_container = true;
                }
                prepare_token(&mut out, &mut stack, top_done, true)?;
                if stack.len() >= MAX_SALVAGE_DEPTH {
                    return None;
                }
                out.push(b);
                stack.push(Frame {
                    kind: if b == b'{' {
                        FrameKind::Object
                    } else {
                        FrameKind::Array
                    },
                    phase: if b == b'{' { Phase::Key } else { Phase::Value },
                    member_start: out.len(),
                    member_started: false,
                    has_member: false,
                });
                i += 1;
            }
            b'}' | b']' => {
                let want = if b == b'}' {
                    FrameKind::Object
                } else {
                    FrameKind::Array
                };
                // Mismatched closer (`{"a":[1,2}`): auto-close the
                // intervening frames, then the matching one. A
                // closer with no matching opener is stray — drop it.
                if let Some(idx) = stack.iter().rposition(|f| f.kind == want) {
                    while stack.len() > idx {
                        close_frame(&mut out, &mut stack, &mut top_done);
                    }
                }
                i += 1;
            }
            b',' => {
                // Trailing comma (before a closer or EOF): drop it,
                // the member it followed is already complete.
                let next = bytes[i + 1..]
                    .iter()
                    .find(|c| !matches!(c, b' ' | b'\t' | b'\n' | b'\r'));
                if matches!(next, None | Some(b'}' | b']')) {
                    i += 1;
                    continue;
                }
                match stack.last_mut() {
                    None => {} // stray top-level comma
                    Some(top) if top.phase == Phase::AfterValue => {
                        top.member_start = out.len();
                        out.push(b',');
                        top.phase = match top.kind {
                            FrameKind::Object => Phase::Key,
                            FrameKind::Array => Phase::Value,
                        };
                        top.member_started = false;
                    }
                    Some(top)
                        if top.phase == Phase::Value
                            && (top.kind == FrameKind::Object || !top.member_started) =>
                    {
                        // Empty slot: `{"a":,}` / `[1,,2]` — the
                        // missing value defaults via `null`.
                        out.extend_from_slice(b"null");
                        top.has_member = true;
                        top.member_start = out.len();
                        out.push(b',');
                        top.phase = match top.kind {
                            FrameKind::Object => Phase::Key,
                            FrameKind::Array => Phase::Value,
                        };
                        top.member_started = false;
                    }
                    Some(top)
                        if top.kind == FrameKind::Object
                            && matches!(top.phase, Phase::Key | Phase::Colon)
                            && top.member_started =>
                    {
                        // Incomplete member before the comma
                        // (`{"a","b":2}`): drop it, keep the rest.
                        out.truncate(top.member_start.min(out.len()));
                        if top.has_member {
                            top.member_start = out.len();
                            out.push(b',');
                        }
                        top.phase = Phase::Key;
                        top.member_started = false;
                    }
                    Some(_) => {} // extra comma: drop
                }
                i += 1;
            }
            b':' => {
                if let Some(top) = stack.last_mut() {
                    if top.kind == FrameKind::Object && top.phase == Phase::Colon {
                        out.push(b':');
                        top.phase = Phase::Value;
                    }
                    // Stray colon elsewhere: drop.
                }
                i += 1;
            }
            b'"' => {
                string_pos = prepare_token(&mut out, &mut stack, top_done, false)?;
                out.push(b'"');
                in_string = true;
                i += 1;
            }
            // JSONC comment outside a string (hand-edited store):
            // whitespace-equivalent, so emit one space and skip it.
            // A lone `/` is not a comment and falls through to the
            // bare-token arm as garbage. An unterminated block
            // comment runs to EOF; the fields before it still
            // salvage and EOF closing applies as usual. Block
            // comments do not nest — the first `*/` ends one.
            b'/' if matches!(bytes.get(i + 1), Some(b'/' | b'*')) => {
                out.push(b' ');
                if bytes[i + 1] == b'/' {
                    while i < bytes.len() && bytes[i] != b'\n' {
                        i += 1;
                    }
                } else {
                    i += 2;
                    while i < bytes.len() && !(bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/'))
                    {
                        i += 1;
                    }
                    i = (i + 2).min(bytes.len());
                }
            }
            _ => {
                // Bare token: number, literal, or garbage word.
                let start = i;
                while i < bytes.len()
                    && !matches!(
                        bytes[i],
                        b' ' | b'\t'
                            | b'\n'
                            | b'\r'
                            | b','
                            | b'{'
                            | b'}'
                            | b'['
                            | b']'
                            | b':'
                            | b'"'
                    )
                    // A comment hugging a token (`9/*fast*/`) ends
                    // the token; a lone `/` (`1/2`) stays in it and
                    // the whole token salvages as garbage.
                    && !(bytes[i] == b'/'
                        && matches!(bytes.get(i + 1), Some(b'/' | b'*')))
                {
                    i += 1;
                }
                let token = &text[start..i];
                match prepare_token(&mut out, &mut stack, top_done, false)? {
                    TokenPos::Key => {
                        // Unquoted key (`{PlaybackSpeed: 9}`).
                        out.extend_from_slice(serde_json::to_string(token).ok()?.as_bytes());
                        if let Some(top) = stack.last_mut() {
                            top.phase = Phase::Colon;
                        }
                    }
                    TokenPos::Value => {
                        if matches!(token, "true" | "false" | "null") || is_json_number_token(token)
                        {
                            out.extend_from_slice(token.as_bytes());
                        } else {
                            // `NaN`/`Infinity`, a torn literal
                            // (`tru`), or a garbage word: this field
                            // defaults, siblings survive.
                            out.extend_from_slice(b"null");
                        }
                        complete_value(&mut stack, &mut top_done);
                    }
                }
            }
        }
    }
    if in_string {
        if let Some(cut) = incomplete_escape {
            out.truncate(cut.min(out.len()));
        }
        out.push(b'"');
        match string_pos {
            TokenPos::Key => {
                if let Some(top) = stack.last_mut() {
                    top.phase = Phase::Colon;
                }
            }
            TokenPos::Value => complete_value(&mut stack, &mut top_done),
        }
    }
    while !stack.is_empty() {
        close_frame(&mut out, &mut stack, &mut top_done);
    }
    if out.iter().all(u8::is_ascii_whitespace) {
        return None;
    }
    String::from_utf8(out).ok()
}

/// `<config>/OpenMacroRecorder` — `BaseDirs::config_dir()` maps to
/// `%AppData%` (Roaming) on Windows, `~/Library/Application Support` on
/// macOS and `$XDG_CONFIG_HOME`/`~/.config` on Linux, matching
/// `Environment.SpecialFolder.ApplicationData` semantics.
///
/// A relative result counts as no config directory: on Unix a
/// relative (or `.`) `HOME` with no absolute `XDG_CONFIG_HOME`
/// makes `BaseDirs` hand back a cwd-relative path, so every store
/// rooted here (settings, recent, license, launcher, scheduler)
/// would load from — and save into — whatever directory the app
/// happened to be launched from, scattering copies and losing
/// the user's real values between launches. Loads then fall back
/// to defaults and saves report the missing directory instead,
/// the same rule the Linux file-association registration applies
/// to a relative `HOME`.
pub fn config_dir() -> Option<PathBuf> {
    absolute_base_dir(directories::BaseDirs::new().map(|b| b.config_dir().join(APP_DIR_NAME)))
}

/// Reject a relative per-user base directory, treating it as
/// missing. On Unix a relative (or `.`) `HOME` with no absolute
/// XDG override makes `BaseDirs` hand back cwd-relative paths,
/// so anything rooted there (config, data, home) would load
/// from — and save into — whatever directory the app happened
/// to be launched from. Every direct `BaseDirs` use goes
/// through this filter so the rule stays consistent; an
/// absolute path passes through untouched.
pub fn absolute_base_dir(dir: Option<PathBuf>) -> Option<PathBuf> {
    dir.filter(|dir| dir.is_absolute())
}

/// Create the app config directory (or a store/lock directory
/// handed to the `*_to`/`*_in` seams, which production always
/// roots at [`config_dir`]) owner-only on unix, tightening a
/// wide-open one an older build left behind. See
/// [`ensure_owner_only_dir`].
pub(crate) fn ensure_config_dir(dir: &Path) -> io::Result<()> {
    ensure_owner_only_dir(dir, &[APP_DIR_NAME])
}

/// Create `dir` owner-only on unix, tightening a wide-open one
/// an older build left behind.
///
/// The stores/markers inside such a directory are already
/// owner-only, but the directory itself was created `0755`
/// under a typical umask: another local user could enumerate
/// its entries and reach anything whose own mode is wider — a
/// legacy store, a backup slot, a macro saved there, the trial
/// marker. A directory this call creates is `0700` (missing
/// ancestors are capped at `0755`, never group/world-writable
/// even under a loose umask, so another user cannot delete the
/// leaf out from under us; ancestors the caller names as its
/// own — see [`ensure_owner_only_dir_with_owned_ancestors`] —
/// are created `0700` too; `mkdir`'s mode is masked by the
/// process umask, so a directory this call creates is healed
/// back to usable owner access after creation — the leaf
/// exactly `0700`, a shared ancestor only regaining owner
/// `rwx` over its masked group/other bits — or an extreme
/// umask would mint it `0000`/`0500` and every first save
/// would fail). An existing directory is tightened
/// best-effort only when it is recognisably the app's own —
/// leaf name in `owned_leaf_names`, a real directory (never
/// chmod through a symlink: a dotfiles-managed config dir
/// keeps its target's mode), owned by the effective user — and
/// the chmod goes through an opened fd whose identity is
/// re-checked against the named entry, so a swap between the
/// check and the chmod cannot redirect it. Owner read/write
/// bits are preserved, so a read-only directory stays
/// read-only (the one exception is
/// [`restore_owner_write_for_missing_entry`], where an entry
/// that must be created inside is missing); the one owner
/// bit restored here is execute, without
/// which the owner cannot reach anything inside the leaf at
/// all — a trial leaf that lost it (stray recursive chmod,
/// backup restore) made even an existing marker answer EACCES
/// and panicked startup, though the owner could still chmod
/// the leaf itself. A leaf with no owner read bit cannot be
/// opened for the fd chmod, so that one case chmods the named
/// entry under the same guards, re-checked immediately
/// before. An unrelated existing directory is never chmod-ed.
/// Tightening failure is ignored: it must never turn a save or
/// a lock acquire into an error. Off unix this is plain
/// `create_dir_all`, as before.
pub(crate) fn ensure_owner_only_dir(dir: &Path, owned_leaf_names: &[&str]) -> io::Result<()> {
    ensure_owner_only_dir_with_owned_ancestors(dir, owned_leaf_names, &[])
}

/// [`ensure_owner_only_dir`] for a leaf whose immediate
/// ancestors are also app-created (the trial marker's
/// `Microsoft.Windows/Installer` chain): a missing ancestor
/// whose name matches `owned_ancestor_names` at its distance
/// above the leaf (parent first) is created owner-only like
/// the leaf, instead of merely capped at `0755`, so another
/// local user cannot traverse the chain to stat the leaf.
/// Existing ancestors are the caller's to tighten (it knows
/// the exact chain); every other ancestor keeps the cap.
pub(crate) fn ensure_owner_only_dir_with_owned_ancestors(
    dir: &Path,
    owned_leaf_names: &[&str],
    owned_ancestor_names: &[&str],
) -> io::Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(md) if md.file_type().is_dir() => {
            tighten_owner_only_dir_mode(dir, &md, owned_leaf_names, false);
            Ok(())
        }
        // Symlink (followed, as `create_dir_all` always did),
        // regular file, FIFO, …: keep the old behaviour and
        // its errors exactly.
        Ok(_) => fs::create_dir_all(dir),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            create_owner_only_dir(dir, owned_leaf_names, owned_ancestor_names)
        }
        Err(e) => Err(e),
    }
}

/// Create `dir` and any missing ancestors: ancestors capped at
/// `0755` on unix, the leaf (and any named owned ancestor)
/// owner-only. A concurrent creator winning the race for the
/// leaf leaves an existing directory behind, which then goes
/// through the same best-effort tightening as a legacy one.
fn create_owner_only_dir(
    dir: &Path,
    owned_leaf_names: &[&str],
    owned_ancestor_names: &[&str],
) -> io::Result<()> {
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
        // Distance above the leaf: 1 is the parent, matching
        // `owned_ancestor_names[0]`, and so on. A partially
        // existing chain still lines up, because `missing`
        // always ends at the leaf.
        let distance = missing.len() - 1 - index;
        let is_owned_ancestor = distance >= 1
            && owned_ancestor_names
                .get(distance - 1)
                .is_some_and(|name| path.file_name() == Some(OsStr::new(name)));
        #[cfg(not(unix))]
        let _ = is_owned_ancestor;
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(if is_leaf || is_owned_ancestor {
                0o700
            } else {
                0o755
            });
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
            Ok(()) => heal_freshly_created_dir_mode(path, is_leaf || is_owned_ancestor),
            // Another creator got there first (or an ancestor
            // is a symlink to a directory): fine as long as a
            // directory is there now.
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && path.is_dir() => {
                if is_leaf {
                    if let Ok(md) = fs::symlink_metadata(path) {
                        if md.file_type().is_dir() {
                            tighten_owner_only_dir_mode(path, &md, owned_leaf_names, false);
                        }
                    }
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Open `dir` as a directory for syncing or fd chmod, without
/// ever parking on a swapped-in non-directory. Every caller
/// judged the path a directory moments earlier (or, for the
/// parent-dir sync, just renamed a file into it), but the path
/// can be replaced between that judgement and the open — a
/// sync tool or stray cleanup racing a settings/recent/license
/// save or the trial check — and a plain blocking `File::open`
/// of a swapped-in FIFO (or a symlink to one) parks forever,
/// in the sync case after the save's rename already landed.
/// On unix the open is non-blocking and directory-only, so a
/// FIFO/device/regular-file replacement fails fast and the
/// callers' best-effort / identity-recheck handling takes
/// over; `O_NONBLOCK` is inert on a real directory, and a
/// symlink to one still opens, as before.
pub(crate) fn open_directory(dir: &Path) -> io::Result<fs::File> {
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NONBLOCK | libc::O_DIRECTORY);
    }
    opts.open(dir)
}

/// Restore usable owner access on a directory the caller
/// just created ([`create_owner_only_dir`], the `RUN CSHARP`
/// throwaway project dir), whose requested mode the process
/// umask may have masked away (see the call sites). An
/// owner-only directory (the leaf, a named owned
/// ancestor) lands exactly `0700` — group/other were never
/// granted at creation, so nothing is widened; any other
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
pub(crate) fn heal_freshly_created_dir_mode(dir: &Path, owner_only: bool) {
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
        match open_directory(dir) {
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

/// Restore the owner write bit on an existing app-owned
/// directory, but only while `entry_name` inside it is
/// missing and must be created there.
///
/// [`ensure_owner_only_dir`] deliberately preserves owner
/// read/write, so a read-only leaf stays read-only — fine
/// while the entry it holds exists and is only stat-ed (the
/// trial marker), but with the entry missing the exclusive
/// create answers EACCES and, on the trial path, startup
/// panics on every launch. Exactly that case restores owner
/// write (execute restored and group/other stripped in the
/// same pass, owner read preserved) under the same guards
/// as the tightening: a real directory with an owned leaf
/// name, owned by the effective user, never through a
/// symlink and never an unrelated directory. An entry that
/// exists in any form — regular file, directory, dangling
/// symlink — keeps the leaf read-only. Best-effort, like the
/// tightening; off unix this is a no-op.
pub(crate) fn restore_owner_write_for_missing_entry(
    dir: &Path,
    owned_leaf_names: &[&str],
    entry_name: &str,
) {
    #[cfg(unix)]
    {
        let Ok(named) = fs::symlink_metadata(dir) else {
            return;
        };
        if !named.file_type().is_dir() {
            return;
        }
        // Heal execute first so the entry check below can
        // stat through the leaf at all.
        tighten_owner_only_dir_mode(dir, &named, owned_leaf_names, false);
        match fs::symlink_metadata(dir.join(entry_name)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            _ => return,
        }
        if let Ok(named) = fs::symlink_metadata(dir) {
            if named.file_type().is_dir() {
                tighten_owner_only_dir_mode(dir, &named, owned_leaf_names, true);
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (dir, owned_leaf_names, entry_name);
    }
}

/// Best-effort strip of group/other access from an existing
/// app-owned directory, restoring a missing owner execute
/// bit (and owner write too when `restore_owner_write`, for
/// [`restore_owner_write_for_missing_entry`]); see
/// [`ensure_owner_only_dir`] for the guards.
fn tighten_owner_only_dir_mode(
    dir: &Path,
    named: &fs::Metadata,
    owned_leaf_names: &[&str],
    restore_owner_write: bool,
) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let Some(leaf) = dir.file_name() else {
            return;
        };
        if !owned_leaf_names.iter().any(|name| leaf == OsStr::new(name)) {
            return;
        }
        // SAFETY: geteuid has no preconditions.
        let euid = unsafe { libc::geteuid() };
        if named.uid() != euid {
            return;
        }
        // Owner read preserved, owner execute restored (and
        // owner write too when the caller must create a
        // missing entry inside), group/other stripped.
        let restored = if restore_owner_write { 0o300 } else { 0o100 };
        let healed = |mode: u32| (mode & 0o700) | restored;
        let mode = named.permissions().mode() & 0o777;
        if healed(mode) == mode {
            return;
        }
        let opened = match open_directory(dir) {
            Ok(opened) => opened,
            Err(_) => {
                // Unopenable (no owner read bit): no fd to chmod
                // through, but the owner can still chmod the
                // named entry, so a `0077`/`0200` leaf does not
                // stay unreachable — and group/world-accessible
                // — forever. Re-check the named entry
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
        let _ = (dir, named, owned_leaf_names, restore_owner_write);
    }
}

pub fn settings_path() -> Option<PathBuf> {
    config_dir().map(|d| d.join(SETTINGS_FILE))
}

pub fn recent_path() -> Option<PathBuf> {
    config_dir().map(|d| d.join(RECENT_FILE))
}

pub fn license_path() -> Option<PathBuf> {
    config_dir().map(|d| d.join(LICENSE_FILE))
}

/// Load settings from the platform path. Missing file, unreadable file or
/// parse error all yield [`Settings::default`] (`Load` catches
/// everything and keeps defaults; no backup is kept).
pub fn load_settings() -> Settings {
    sweep_config_dir_orphans_once();
    match settings_path() {
        Some(path) => {
            // E1 one-time import: a missing JSON store on Windows means
            // first run of this implementation — pull `HKCU\Software\OpenMacroRecorder\Macro
            // Recorder` once and persist it so later loads stay JSON.
            // A present-but-UNUSABLE file also triggers the import: the
            // cross-platform design non-atomic save could leave torn JSON that would
            // otherwise shadow the HKCU values forever. "Unusable" now
            // means "not a JSON object" — a wrong-typed FIELD is handled
            // per-field by `parse_settings_lenient` (W4-M8) and no longer
            // discards the whole document, so it must not trigger import.
            #[cfg(windows)]
            let registry_shadowed = match read_store_text(&path) {
                Ok(text) => !matches!(parse_store_value(&text), Some(serde_json::Value::Object(_))),
                Err(_) => true,
            };
            #[cfg(windows)]
            if registry_shadowed {
                if let Some(mut imported) = import_windows_registry_settings() {
                    apply_pause_play_key_migration(&mut imported);
                    sanitize_loaded_settings(&mut imported);
                    // Imported values were never "loaded" by this
                    // process — drop any stale snapshot so the save
                    // below writes the full imported document instead
                    // of diffing against keys this process didn't set.
                    clear_settings_snapshot(&path);
                    let _ = save_settings_to(&path, &imported);
                    return imported;
                }
            }
            load_settings_from(&path)
        }
        None => Settings::default(),
    }
}

/// Load settings from `path` with the same fallbacks as [`load_settings`].
///
/// Per-field tolerant (W4-M8): a wrong-typed field falls back to that
/// field's default while the other fields still load — see
/// [`parse_settings_lenient`]. Also records the per-path snapshot that
/// [`save_settings_to`] diffs against for the per-key merge (W4-H1).
pub fn load_settings_from(path: &Path) -> Settings {
    let (settings, raw_text) = match read_store_text(path) {
        Ok(text) => (settings_from_store_text(&text), Some(text)),
        Err(_) => (Settings::default(), None),
    };
    let (garbage, heal_insert) = raw_text
        .as_deref()
        .map(|text| garbage_settings_values(text, &settings))
        .unwrap_or_default();
    record_settings_snapshot(path, &settings, garbage, heal_insert);
    settings
}

/// The full load pipeline for one store document: per-field lenient
/// parse, stored-origin normalization, the `PausePlayKey == 19`
/// migration, and range sanitizing. Shared by
/// [`load_settings_from`] and [`settings_document_is_lossy`] so the
/// lossy check compares the raw document against exactly what a
/// load of it produces.
fn settings_from_store_text(text: &str) -> Settings {
    let mut settings = parse_settings_lenient(text);
    normalize_stored_window_origin(text, &mut settings);
    apply_pause_play_key_migration(&mut settings);
    sanitize_loaded_settings(&mut settings);
    settings
}

/// Canonical settings key names: every serialized field plus the
/// `Window*` geometry keys the default document omits while unset.
/// Derived from the serialized defaults so a future field is
/// covered automatically.
fn canonical_settings_keys() -> &'static [String] {
    static KEYS: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    KEYS.get_or_init(|| {
        let mut keys: Vec<String> = settings_to_json_map(&Settings::default())
            .map(|doc| doc.keys().cloned().collect())
            .unwrap_or_default();
        for key in ["WindowTop", "WindowLeft", "WindowWidth", "WindowHeight"] {
            keys.push(key.to_string());
        }
        keys
    })
}

/// The canonical spelling of a known settings key, matched
/// case-insensitively. The store this JSON mirrors is a registry
/// key, whose value names look up case-insensitively, and some
/// settings (e.g. `UiScalePercent`) are only reachable by
/// hand-editing the file — a `playbackspeed` / `uiscalpercent`
/// spelling the user plainly meant must load as that setting
/// instead of being silently ignored forever as a foreign key
/// (and left behind as a stale shadow once the canonical key is
/// written). `None` for genuinely foreign/unknown keys, which
/// keep the verbatim-preservation semantics.
fn canonical_settings_key(key: &str) -> Option<&'static str> {
    canonical_settings_keys()
        .iter()
        .find(|known| known.eq_ignore_ascii_case(key))
        .map(String::as_str)
}

/// The canonical spelling a whitespace-padded key plainly means
/// (`" Enabled "` -> `Enabled`), matched case-insensitively on
/// the trimmed form like [`canonical_settings_key`]. `None`
/// when the key carries no surrounding whitespace (exact and
/// case-variant spellings are the existing rules' business) or
/// the trimmed form is not a known key.
pub fn padded_known_key(key: &str, known: &[impl AsRef<str>]) -> Option<String> {
    let trimmed = key.trim();
    if trimmed == key || trimmed.is_empty() {
        return None;
    }
    known
        .iter()
        .map(AsRef::as_ref)
        .find(|known| known.eq_ignore_ascii_case(trimmed))
        .map(str::to_string)
}

/// The padded spellings in one store object that unambiguously
/// mean a known key, mapped to that key's canonical spelling:
/// exactly one padded spelling claims the key, and neither the
/// exact key nor a case-variant spelling is present to claim
/// it too. A hand-edited `" Enabled ": false` otherwise loads
/// as a foreign key and the field silently defaults — a
/// disabled launcher entry arms, a disabled recording channel
/// records. Ambiguous padded spellings (an exact/case-variant
/// claim beside them, or two padded spellings) are NOT in the
/// map: they stay foreign verbatim, never guessed and never
/// dropped, exactly like genuinely unknown keys. Shared by
/// every JSON store loader and lossy predicate so the rule
/// cannot drift between stores.
pub fn unambiguous_padded_keys<'a>(
    keys: impl IntoIterator<Item = &'a str>,
    known: &[impl AsRef<str>],
) -> std::collections::HashMap<String, String> {
    let keys: Vec<&str> = keys.into_iter().collect();
    let mut recognized = std::collections::HashMap::new();
    for canonical in known.iter().map(AsRef::as_ref) {
        if keys.iter().any(|key| key.eq_ignore_ascii_case(canonical)) {
            // Exact or case-variant claim: the padded spelling
            // beside it is ambiguous shadow, left foreign.
            continue;
        }
        let mut padded = keys
            .iter()
            .filter(|key| padded_known_key(key, &[canonical]).is_some());
        if let (Some(only), None) = (padded.next(), padded.next()) {
            recognized.insert(only.to_string(), canonical.to_string());
        }
    }
    recognized
}

/// Exact decimal normal form of a JSON number spelling:
/// `(negative, digits, exponent)` with value
/// `digits * 10^exponent`, digits stripped of leading/trailing
/// zeros (zero itself is `(false, "", 0)`, so `-0`/`-0.0`/`0e9`
/// all match). `None` when the exponent literal overflows
/// `i64` — callers then fall back to spelling equality, the
/// safe direction (judged changed/lossy, never silently equal).
fn normalized_decimal(spelling: &str) -> Option<(bool, String, i64)> {
    let (negative, rest) = match spelling.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, spelling),
    };
    let (mantissa, exponent) = match rest.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, exponent.parse::<i64>().ok()?),
        None => (rest, 0),
    };
    let (int_digits, frac_digits) = match mantissa.split_once('.') {
        Some((int, frac)) => (int, frac),
        None => (mantissa, ""),
    };
    if int_digits.is_empty()
        || !int_digits.bytes().all(|b| b.is_ascii_digit())
        || !frac_digits.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let digits = format!("{int_digits}{frac_digits}");
    let digits = digits.trim_start_matches('0');
    if digits.is_empty() {
        return Some((false, String::new(), 0));
    }
    let trimmed = digits.trim_end_matches('0');
    let exponent = exponent
        .checked_sub(frac_digits.len() as i64)?
        .checked_add((digits.len() - trimmed.len()) as i64)?;
    Some((negative, trimmed.to_string(), exponent))
}

/// Whether two JSON numbers denote exactly the same value,
/// whatever their spellings (`7.00`, `1e2`, `-0` vs `7`, `100`,
/// `0`). Number equality itself is spelling-sensitive since
/// arbitrary-precision parsing keeps the stored digits, so
/// every change/loss judgement below must compare values, not
/// spellings — while the write side keeps the stored spelling
/// digit-for-digit. Exact decimal comparison, never `f64`:
/// `7.000000000000000001` is NOT `7`, however it rounds.
fn json_numbers_equal(a: &serde_json::Value, b: &serde_json::Value) -> bool {
    let (Some(a), Some(b)) = (a.as_number(), b.as_number()) else {
        return false;
    };
    match (
        normalized_decimal(&a.to_string()),
        normalized_decimal(&b.to_string()),
    ) {
        (Some(a), Some(b)) => a == b,
        _ => a.to_string() == b.to_string(),
    }
}

/// [`json_numbers_equal`] lifted over whole values: numbers
/// compare by exact value at any depth, everything else by
/// ordinary equality (a respelled foreign counter nested in an
/// object/array is the same value, not a lost one).
fn json_values_equal(a: &serde_json::Value, b: &serde_json::Value) -> bool {
    match (a, b) {
        (serde_json::Value::Number(_), serde_json::Value::Number(_)) => json_numbers_equal(a, b),
        (serde_json::Value::Array(a), serde_json::Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| json_values_equal(a, b))
        }
        (serde_json::Value::Object(a), serde_json::Value::Object(b)) => {
            a.len() == b.len()
                && a.iter().all(|(key, value)| {
                    b.get(key)
                        .is_some_and(|other| json_values_equal(value, other))
                })
        }
        _ => a == b,
    }
}

/// Known keys whose raw stored value load had to alter or drop —
/// clamped (`PlaybackSpeed: 1000`), reset (`WindowWidth: 0`),
/// wrong-typed (`NumberOfPlaybacks: "many"`), migrated
/// (`PausePlayKey: 19`), or normalized (stored `WindowTop: -1`).
/// The per-key merge would otherwise keep that raw garbage in the
/// file forever: the sanitized in-memory value equals the load
/// snapshot, so no save ever rewrites the key. Remembering the exact
/// raw value lets the next save heal it — but only while the file
/// still holds that exact value, so a foreign edit after load wins.
/// Unknown/foreign keys are never garbage; absent keys are not
/// garbage either (a deleted key must not be resurrected).
///
/// A case-variant spelling of a known key (see
/// [`canonical_settings_key`]) is garbage too: load recognized it,
/// so the next save removes the variant spelling instead of
/// leaving it as a stale shadow of the canonical key. When the
/// canonical key was absent at load, the loaded value is also
/// returned in the second map so the heal can materialize the
/// canonical key (the merge diff alone would not: the loaded
/// value equals the snapshot). When the canonical key was
/// present at load it was authoritative, so no insert is owed —
/// a canonical key deleted after load must stay deleted.
fn garbage_settings_values(
    text: &str,
    settings: &Settings,
) -> (SettingsDocument, SettingsDocument) {
    let Some(serde_json::Value::Object(raw)) = parse_store_value(text) else {
        return (SettingsDocument::new(), SettingsDocument::new());
    };
    let Ok(loaded) = settings_to_json_map(settings) else {
        return (SettingsDocument::new(), SettingsDocument::new());
    };
    let mut garbage = SettingsDocument::new();
    let mut heal_insert = SettingsDocument::new();
    // A recognized padded spelling is garbage like a
    // case-variant: load read it as the canonical key, so the
    // next save removes the padded spelling and materializes
    // the canonical key. Ambiguous padded spellings are
    // foreign and stay verbatim.
    let padded = unambiguous_padded_keys(raw.keys().map(String::as_str), canonical_settings_keys());
    for (key, value) in &raw {
        if let Some(canonical) = padded.get(key) {
            garbage.insert(key.clone(), value.clone());
            if let Some(loaded_value) = loaded.get(canonical) {
                heal_insert.insert(canonical.clone(), loaded_value.clone());
            }
            continue;
        }
        match canonical_settings_key(key) {
            Some(canonical) if canonical != key => {
                garbage.insert(key.clone(), value.clone());
                if !raw.contains_key(canonical) {
                    if let Some(loaded_value) = loaded.get(canonical) {
                        heal_insert.insert(canonical.to_string(), loaded_value.clone());
                    }
                }
            }
            Some(_) => {
                // A numeric spelling of exactly the loaded value
                // (`7.00`, `1e2`, `-0`) is not garbage: load
                // altered nothing, so the merge keeps the stored
                // spelling instead of churning it to the
                // canonical integer on a no-change save. A
                // wrong-typed spelling (`"7"`, `1` for a bool)
                // still heals to the canonical JSON type.
                if loaded
                    .get(key)
                    .is_none_or(|loaded_value| !json_values_equal(loaded_value, value))
                {
                    garbage.insert(key.clone(), value.clone());
                }
            }
            None => {}
        }
    }
    (garbage, heal_insert)
}

/// Whether a STRICT-parsed settings document would lose content
/// going through load + the next save: a known key whose raw value
/// load had to drop, clamp, reset or mask (`PlaybackSpeed: "fast"`
/// or `1000`, `SpyMode: "maybe"`, a garbage hotkey VK,
/// unmasked modifier bits, an unusable window size) is healed to
/// the loaded value by the garbage-heal merge — destroying the
/// original spelling silently, because [`preserve_corrupt_store`]
/// (correctly) saw a valid document. The launcher store already
/// `.bak`-preserves its lossy-but-valid documents; this is the same
/// guard for settings. NOT lossy: foreign/unknown keys (the per-key
/// merge preserves them verbatim), absent keys, value-preserving
/// spellings (`7.0`, `"7"`, `0`/`1`/`"false"` for a bool — the
/// coercions [`coerce_stored_spelling`] applies), a stored
/// `Window*` `-1`
/// (the unset/clamp-to-0 sentinel the load normalizes), and the
/// deliberate `PausePlayKey == 19` migration. A document that does
/// not strict-parse as an object is not lossy here — that is
/// [`preserve_corrupt_store`]'s case.
fn settings_document_is_lossy(text: &str) -> bool {
    settings_document_is_lossy_carried(text, None)
}

/// Payload-aware form of [`settings_document_is_lossy`] for the
/// writer's own disk check on a payload ambiguous between the
/// settings and license stores (see
/// [`payload_signature_document_is_lossy`]): a settings-lossy
/// entry the payload carries verbatim is not destroyed by this
/// write — under the license reading it is a foreign key riding
/// along — so only a lossy entry the payload heals, replaces
/// or drops counts.
fn settings_payload_would_lose(payload: &str, text: &str) -> bool {
    let payload_map = match serde_json::from_str::<serde_json::Value>(payload) {
        Ok(serde_json::Value::Object(map)) => map,
        _ => serde_json::Map::new(),
    };
    settings_document_is_lossy_carried(text, Some(&payload_map))
}

fn settings_document_is_lossy_carried(
    text: &str,
    carried: Option<&serde_json::Map<String, serde_json::Value>>,
) -> bool {
    let Ok(serde_json::Value::Object(raw)) = serde_json::from_str::<serde_json::Value>(text) else {
        return false;
    };
    let Ok(loaded) = settings_to_json_map(&settings_from_store_text(text)) else {
        return false;
    };
    // The migration rewrites PausePlayKey (and its modifier) by
    // design; only a modifier the migration itself overwrote with
    // a different chord counts as lost.
    let padded = unambiguous_padded_keys(raw.keys().map(String::as_str), canonical_settings_keys());
    let migrating = raw
        .iter()
        .filter(|(key, _)| {
            key.as_str() == "PausePlayKey"
                || padded
                    .get(key.as_str())
                    .is_some_and(|c| c == "PausePlayKey")
        })
        .any(|(_, value)| {
            json_numbers_equal(value, &serde_json::json!(19))
                || value.as_str().and_then(decimal_string_i64) == Some(19)
        });
    raw.iter().any(|(key, value)| {
        if carried
            .and_then(|map| map.get(key))
            .is_some_and(|carried_value| json_values_equal(carried_value, value))
        {
            return false;
        }
        // A recognized padded spelling heals to the canonical
        // key on save: value-preserving spellings need no
        // `.bak` (unlike a case-variant, whose original
        // spelling the heal destroys — the padded form denotes
        // the same key with only whitespace lost), while a
        // clamped/sanitized/wrong-typed value stays lossy like
        // its exact spelling. Ambiguous padded spellings are
        // foreign, preserved verbatim, never lossy.
        if let Some(canonical) = padded.get(key) {
            return !(migrating && canonical == "PausePlayKey")
                && !stored_value_is_preserving(canonical, value, loaded.get(canonical));
        }
        match canonical_settings_key(key) {
            // A case-variant spelling load recognized is removed
            // by the heal on the next save (see
            // `garbage_settings_values`): the original spelling
            // would be lost, so it is `.bak`-preserved like a
            // shadowed duplicate key.
            Some(canonical) if canonical != key => true,
            Some(_) => {
                !(migrating && key == "PausePlayKey")
                    && !stored_value_is_preserving(key, value, loaded.get(key))
            }
            None => false,
        }
    })
}

/// Whether `raw` denotes exactly the loaded value `loaded` for
/// `key`, under the spellings load coerces without losing
/// information (see [`settings_document_is_lossy`]).
fn stored_value_is_preserving(
    key: &str,
    raw: &serde_json::Value,
    loaded: Option<&serde_json::Value>,
) -> bool {
    // A stored Window* -1 is the unset sentinel: size keys omit it
    // on save, origin keys normalize it to the clamped 0. Either
    // way the stored -1 and the loaded form mean the same thing.
    if matches!(
        key,
        "WindowTop" | "WindowLeft" | "WindowWidth" | "WindowHeight"
    ) && (json_numbers_equal(raw, &serde_json::json!(-1))
        || raw.as_str().and_then(decimal_string_i64) == Some(-1))
    {
        return true;
    }
    let Some(loaded) = loaded else {
        return false;
    };
    if raw == loaded {
        return true;
    }
    // Integral-float spelling of an integer field (`7.0` loads
    // as 7), judged by exact decimal value: a spelling that
    // only rounds onto the loaded value through `f64`
    // (`7.000000000000000001`) denotes a distinct value the
    // heal destroys, so it stays lossy and earns the `.bak`.
    if raw.is_number() && loaded.is_number() {
        return json_numbers_equal(raw, loaded);
    }
    // Numeric spelling of a boolean field (`0`/`1`/`2` load as
    // false/true/true) — likewise exact: only a spelling that
    // denotes an integer preserves its value.
    if let Some(loaded_b) = loaded.as_bool() {
        if let Some((_, digits, exponent)) = raw
            .as_number()
            .and_then(|n| normalized_decimal(&n.to_string()))
        {
            return exponent >= 0 && (!digits.is_empty()) == loaded_b;
        }
    }
    // String spellings load coerces: `"false"`/`"1"` for a bool,
    // a decimal string for an integer. An oversize or
    // out-of-range string denotes a value the loaded side was
    // clamped/sanitized away from, so it stays lossy.
    if let Some(text) = raw.as_str() {
        if let Some(loaded_b) = loaded.as_bool() {
            return launcher_coerce_bool(raw) == Some(loaded_b);
        }
        if let Some(loaded_n) = loaded.as_i64() {
            return decimal_string_i64(text) == Some(loaded_n);
        }
    }
    false
}

/// The canonical spelling of a known license key, matched
/// case-insensitively. The store this JSON mirrors is a registry
/// key, whose value names look up case-insensitively, so a
/// hand-edited `email`/`CODE` spelling the user plainly meant
/// must load as that credential instead of being silently
/// ignored forever as a foreign key (and left behind as a stale
/// shadow once the canonical key is written) — the same rule
/// [`canonical_settings_key`] applies to settings. `None` for
/// genuinely foreign/unknown keys (including non-case aliases
/// like `username`), which keep verbatim preservation.
fn canonical_license_key(key: &str) -> Option<&'static str> {
    ["Email", "Code"]
        .into_iter()
        .find(|known| known.eq_ignore_ascii_case(key))
}

/// Whether a STRICT-parsed license document would lose content
/// on a [`save_license_to`] save: the save writes the
/// `Email`/`Code` pair and preserves foreign/future keys
/// verbatim, so only a case-variant spelling (healed to the
/// canonical key, the original spelling destroyed) or a
/// wrong-typed credential field (dropped to empty by the
/// lenient load) is lossy — the same lossy-but-valid class
/// [`settings_document_is_lossy`] guards. A non-object document
/// is [`preserve_corrupt_store`]'s case, not this one's.
fn license_document_is_lossy(text: &str) -> bool {
    let Ok(serde_json::Value::Object(raw)) = serde_json::from_str::<serde_json::Value>(text) else {
        return false;
    };
    let padded = unambiguous_padded_keys(raw.keys().map(String::as_str), &["Email", "Code"]);
    raw.iter().any(|(key, value)| {
        // Recognized padded credential: heals to the canonical
        // key, value-preserving when it is a string; a
        // wrong-typed value drops to empty, lossy like exact.
        if padded.contains_key(key) {
            return !value.is_string();
        }
        match canonical_license_key(key) {
            Some(canonical) => canonical != key || !value.is_string(),
            None => false,
        }
    })
}

/// Payload-aware form of [`license_document_is_lossy`] for the
/// writer's own disk check, where the exact bytes about to land
/// are known: a canonical string credential is overwritten by
/// design (a register/clear replaces the pair), but anything
/// else the payload does not carry verbatim — a foreign/future
/// key a direct exact-`{Email, Code}` write would drop, a
/// case-variant spelling the canonical save heals away, a
/// wrong-typed credential — would be destroyed, so the
/// original is `.bak`-preserved (or the write refused when no
/// slot can take it). The canonical merged save carries every
/// foreign key verbatim, so it stays preserve-free.
fn license_payload_would_lose(payload: &str, text: &str) -> bool {
    let Ok(serde_json::Value::Object(raw)) = serde_json::from_str::<serde_json::Value>(text) else {
        return false;
    };
    let payload_map = match serde_json::from_str::<serde_json::Value>(payload) {
        Ok(serde_json::Value::Object(map)) => map,
        _ => serde_json::Map::new(),
    };
    let padded = unambiguous_padded_keys(raw.keys().map(String::as_str), &["Email", "Code"]);
    raw.iter().any(|(key, value)| {
        // A recognized padded string credential is healed into
        // the canonical pair the payload carries, like the
        // exact pair; an ambiguous padded spelling must ride
        // along verbatim or its loss earns the `.bak`.
        let overwritten_pair = value.is_string()
            && (canonical_license_key(key) == Some(key.as_str()) || padded.contains_key(key));
        !overwritten_pair
            && payload_map
                .get(key)
                .is_none_or(|carried| !json_values_equal(carried, value))
    })
}

/// Whether a STRICT-parsed recent-files document would lose
/// content on save: the load keeps only the first
/// [`MAX_RECENT_FILES`] unique non-blank entries, so an
/// undecodable element, a blank/duplicate entry, or entries past
/// the cap would be destroyed by the next save with no trace. A
/// non-array document is [`preserve_corrupt_store`]'s case.
fn recent_document_is_lossy(text: &str) -> bool {
    recent_document_is_lossy_within(
        text,
        recent_canonicalize_deadline(),
        &RECENT_CANONICALIZE_REGISTRY,
        &recent_fs_canonicalizer(),
    )
}

/// [`recent_document_is_lossy`] under a caller-shared
/// canonicalisation deadline (see [`add_and_save_recent_file`]):
/// the save that follows an add must not start a second budget
/// probing the next dead spelling behind the one the add just
/// registered as timed out. Past the deadline the check still
/// catches blank/lexical-duplicate/over-cap damage lexically,
/// an alias-duplicate pair an earlier phase resolved via the
/// canonical cache (see [`RecentCanonicalizeState`]), and a
/// `..`/case-variant alias pair via the normalised lexical
/// fallback; while budget remains it also probes same-file-name
/// alias candidates before unique-name spellings, so a fast
/// local pair behind a dead entry resolves before the dead
/// entry can eat the budget. Only an alias pair never resolved
/// in this process, with distinct file names (a renamed file
/// symlink), sitting behind a dead spelling that already ate
/// the budget can still slip past — and then the spelling the
/// save drops is a redundant alias of the retained entry, so
/// no distinct file is lost, only the duplicate spelling's
/// `.bak` trace.
fn recent_document_is_lossy_within(
    text: &str,
    deadline: Instant,
    registry: &RecentCanonicalizeRegistry,
    canonicalize: &RecentCanonicalizer,
) -> bool {
    let Ok(serde_json::Value::Array(raw)) = serde_json::from_str::<serde_json::Value>(text) else {
        return false;
    };
    let mut entries = Vec::with_capacity(raw.len());
    for value in &raw {
        let Some(entry) = recent_entry_from_json(value) else {
            return true;
        };
        entries.push(entry);
    }
    clean_recent_files_within(entries.clone(), deadline, registry, canonicalize, true) != entries
}

/// Whether a STRICT-parsed launcher-settings document would
/// lose content on save: an `AutoStart` the lenient load
/// cannot coerce (dropped to the `false` default) is healed
/// away, and a case-variant spelling (`autostart`) load
/// recognized is removed by the heal to the canonical key,
/// like settings. The value-preserving spellings load coerces
/// (`1`, `1.0`, `"true"`, `"1"`, `"yes"` — the same set the launcher
/// entries and settings booleans accept) are NOT lossy.
/// Genuinely foreign/future keys are NOT lossy either: the ui
/// save merges them verbatim from the current document, like
/// the settings per-key merge. A non-object document is
/// [`preserve_corrupt_store`]'s case, and a shadowed duplicate
/// key is caught there too. `pub` so the ui caller's preserve
/// step and this module's writer share the one predicate: the
/// writer applying it itself is what covers a direct write (or
/// another process) that never ran the caller's preserve step.
pub fn launcher_settings_document_is_lossy(text: &str) -> bool {
    let Ok(serde_json::Value::Object(raw)) = serde_json::from_str::<serde_json::Value>(text) else {
        return false;
    };
    let padded = unambiguous_padded_keys(raw.keys().map(String::as_str), &["AutoStart"]);
    raw.iter().any(|(key, value)| {
        // Recognized padded `AutoStart` heals to the canonical
        // key: lossy only when the value itself cannot coerce,
        // like the exact spelling. Ambiguous padded spellings
        // stay foreign verbatim.
        if padded.contains_key(key) {
            return exact_coerce_bool(value).is_none();
        }
        (key == "AutoStart" && exact_coerce_bool(value).is_none())
            || (key != "AutoStart" && key.eq_ignore_ascii_case("AutoStart"))
    })
}

/// The parts of a decimal-string spelling (`" 88 "`, `"-1.0"`):
/// sign, integer digits, fraction digits (empty when absent).
/// Only that grammar counts — no exponent, hex, or unit suffix
/// a hand editor might mean something else by.
fn decimal_string_parts(text: &str) -> Option<(bool, &str, &str)> {
    let text = text.trim();
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    let (int_digits, frac_digits) = match digits.split_once('.') {
        Some((int, frac)) => (int, frac),
        None => (digits, ""),
    };
    if int_digits.is_empty()
        || !int_digits.bytes().all(|b| b.is_ascii_digit())
        || (digits.contains('.')
            && (frac_digits.is_empty() || !frac_digits.bytes().all(|b| b.is_ascii_digit())))
    {
        return None;
    }
    Some((negative, int_digits, frac_digits))
}

/// The integer a decimal string denotes, clamped to the `i32`
/// bound like an oversize JSON number, so the field's own
/// range rule (clamp, mask, drop-to-unbound) applies instead
/// of the field default. `None` for a non-integral or
/// non-decimal spelling. `pub` so the scheduler store coerces
/// the same spellings (`"DayOfMonth":"15.0"` is 15 there too,
/// not an unparseable entry that never runs).
pub fn decimal_string_i32(text: &str) -> Option<i32> {
    let (negative, int_digits, frac_digits) = decimal_string_parts(text)?;
    if !frac_digits.bytes().all(|b| b == b'0') {
        return None;
    }
    let significant = int_digits.trim_start_matches('0');
    if significant.len() > 10 {
        return Some(if negative { i32::MIN } else { i32::MAX });
    }
    let magnitude: i64 = if significant.is_empty() {
        0
    } else {
        significant.parse().ok()?
    };
    let value = if negative { -magnitude } else { magnitude };
    Some(value.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32)
}

/// The exact integer a decimal string denotes, when it fits
/// `i64` — for judging whether a spelling preserved its value
/// or was clamped/sanitized away from it.
fn decimal_string_i64(text: &str) -> Option<i64> {
    let (negative, int_digits, frac_digits) = decimal_string_parts(text)?;
    if !frac_digits.bytes().all(|b| b == b'0') {
        return None;
    }
    let magnitude: i64 = int_digits.parse().ok()?;
    Some(if negative {
        magnitude.checked_neg()?
    } else {
        magnitude
    })
}

/// The word spellings of a boolean a hand editor writes in a
/// store field, beyond `true`/`false`: `yes`/`no`, `on`/`off`
/// and `enabled`/`disabled` (trimmed, ASCII case-insensitive)
/// — the boolean words the macro flag slots already treat as
/// flag spellings. Single letters (`y`/`n`/`t`/`f`) stay
/// ambiguous in a persisted field and yield `None`. `pub` so
/// the sibling boolean surfaces (the ui launcher load, the
/// compile CLI's `--flag=value`) share the one grammar.
pub fn word_bool(text: &str) -> Option<bool> {
    match text.trim().to_ascii_lowercase().as_str() {
        "yes" | "on" | "enabled" => Some(true),
        "no" | "off" | "disabled" => Some(false),
        _ => None,
    }
}

/// Unambiguous boolean coercion the launcher load applies: a
/// JSON bool, a registry-DWORD-style integer, an integral
/// float, or a true/false/integer/word string. The load
/// itself coerces through `f64`; the lossy predicates judge
/// the same spellings exactly via [`exact_coerce_bool`].
/// This form judges whether a stored settings spelling
/// preserved its value, so it accepts the same set.
fn launcher_coerce_bool(value: &serde_json::Value) -> Option<bool> {
    if let Some(b) = value.as_bool() {
        return Some(b);
    }
    if let Some(n) = value.as_i64() {
        return Some(n != 0);
    }
    if let Some(n) = value.as_u64() {
        return Some(n != 0);
    }
    if let Some(f) = value.as_f64() {
        return (f.is_finite() && f.fract() == 0.0).then_some(f != 0.0);
    }
    match value.as_str()?.trim() {
        s if s.eq_ignore_ascii_case("true") => Some(true),
        s if s.eq_ignore_ascii_case("false") => Some(false),
        s => word_bool(s).or_else(|| decimal_string_i32(s).map(|n| n != 0)),
    }
}

/// Exact integral normal form of a JSON number, or `None`
/// when it denotes a fraction: [`normalized_decimal`] filtered
/// to a non-negative exponent (zero is `(false, "", 0)`).
/// The lossy predicates below judge with this, never `f64`:
/// the loads coerce through `f64`, so a spelling that only
/// rounds onto an integer (`88.000000000000000001`, `1e-400`)
/// loads as that integer while denoting a distinct value the
/// healing save destroys — lossy, earning the `.bak`, exactly
/// as the settings store judges its known keys. A respelled
/// but exactly equal number (`88.00`, `1e2`, `-0`) is
/// integral here and stays value-preserving.
fn exact_integral_number(value: &serde_json::Value) -> Option<(bool, String, i64)> {
    let spelling = value.as_number()?.to_string();
    match normalized_decimal(&spelling) {
        Some((negative, digits, exponent)) => {
            (exponent >= 0).then_some((negative, digits, exponent))
        }
        // The exponent literal overflows `i64` arithmetic: a
        // zero mantissa is still zero, a huge positive exponent
        // is integral beyond any bound below, and a huge
        // negative one is a tiny fraction.
        None => {
            let (mantissa, exponent) = spelling.split_once(['e', 'E'])?;
            if !mantissa.bytes().any(|b| (b'1'..=b'9').contains(&b)) {
                return Some((false, String::new(), 0));
            }
            (!exponent.starts_with('-'))
                .then(|| (spelling.starts_with('-'), "1".to_string(), 1_000_000))
        }
    }
}

/// The exact `i32` a JSON number denotes, `None` when it is
/// fractional or outside the `i32` range.
fn exact_integral_i32(value: &serde_json::Value) -> Option<i32> {
    let (negative, digits, exponent) = exact_integral_number(value)?;
    if digits.is_empty() {
        return Some(0);
    }
    if digits.len() as i64 + exponent > 10 {
        return None;
    }
    let magnitude: i64 = format!("{digits}{}", "0".repeat(exponent as usize))
        .parse()
        .ok()?;
    i32::try_from(if negative { -magnitude } else { magnitude }).ok()
}

/// The launcher load's integer coercion judged exactly: the
/// same spellings (JSON number, decimal string) clamped to
/// the `i32` bound, but a number must denote an integer
/// exactly — one that only rounds onto an integer through
/// `f64` is garbage here so the predicate counts it lossy
/// (see [`exact_integral_number`]).
fn exact_coerce_i32(value: &serde_json::Value) -> Option<i32> {
    if value.is_number() {
        if let Some(n) = exact_integral_i32(value) {
            return Some(n);
        }
        let (negative, _, _) = exact_integral_number(value)?;
        return Some(if negative { i32::MIN } else { i32::MAX });
    }
    decimal_string_i32(value.as_str()?)
}

/// [`launcher_coerce_bool`] judged exactly, like
/// [`exact_coerce_i32`]: a numeric spelling must denote an
/// integer exactly to count as value-preserving.
fn exact_coerce_bool(value: &serde_json::Value) -> Option<bool> {
    if let Some(b) = value.as_bool() {
        return Some(b);
    }
    if value.is_number() {
        let (_, digits, _) = exact_integral_number(value)?;
        return Some(!digits.is_empty());
    }
    match value.as_str()?.trim() {
        s if s.eq_ignore_ascii_case("true") => Some(true),
        s if s.eq_ignore_ascii_case("false") => Some(false),
        s => word_bool(s).or_else(|| decimal_string_i32(s).map(|n| n != 0)),
    }
}

/// The modifier flags a hand-edited name spelling denotes, or
/// `None` when any token is unknown. The stored form is the
/// raw flag integer (Alt=1, Control=2, Shift=4, Win=8), but
/// every surface the user sees names the modifiers instead —
/// the chord label is `Shift+Ctrl+Alt+Windows+P`
/// (`keys_representation`) and the C# `[Flags]` enum prints
/// `Alt, Control` — so a hand editor copying what they saw
/// writes `"Ctrl"`, `"ctrl+alt"` or `"Alt, Control"`. Those
/// previously failed the integer coercion and fell back to
/// the field default: `StepByStepPlayKeyMod: "Ctrl"` armed
/// Ctrl+Alt, `RecordKeyMod: "Shift"` armed Ctrl, and a
/// launcher `Modifier: "Ctrl"` armed the bare key with no
/// modifier at all. `"None"` is the label shown for no
/// modifiers and denotes 0. Separators are the ones those
/// surfaces use (`+`, `,`, `-`, whitespace, `|`); an unknown token
/// (`"Ctrl+Banana"`, `"oops"`) is ambiguous and yields `None`
/// so the field keeps its fallback, never a partial chord.
pub fn hotkey_modifiers_from_name(text: &str) -> Option<i32> {
    let mut flags = 0i32;
    let mut named = false;
    for token in text.split(|c: char| matches!(c, '+' | ',' | '|' | '-') || c.is_whitespace()) {
        if token.is_empty() {
            continue;
        }
        let bit = if token.eq_ignore_ascii_case("alt") {
            HotkeyModifiers::ALT.0
        } else if token.eq_ignore_ascii_case("ctrl") || token.eq_ignore_ascii_case("control") {
            HotkeyModifiers::CONTROL.0
        } else if token.eq_ignore_ascii_case("shift") {
            HotkeyModifiers::SHIFT.0
        } else if token.eq_ignore_ascii_case("win") || token.eq_ignore_ascii_case("windows") {
            HotkeyModifiers::WIN.0
        } else if token.eq_ignore_ascii_case("none") {
            0
        } else {
            return None;
        };
        // "None" beside a real modifier contradicts itself.
        if bit == 0 && (named || flags != 0) {
            return None;
        }
        if bit != 0 && named && flags == 0 {
            return None;
        }
        named = true;
        flags |= bit;
    }
    named.then_some(flags)
}

/// The VK code a hand-edited key-name spelling denotes, or
/// `None` when the name is unknown. The stored form is the raw
/// VK integer, but every surface the user sees names the key
/// instead — the chord label is `Ctrl+F9` / `Space` / `PageUp`
/// (`keys_representation`) — so a hand editor copying what they
/// saw writes `"F9"` into a `*Key` field or a launcher `Key`.
/// Those previously failed the integer coercion and fell back:
/// `RecordKey: "F9"` armed the default R, and a launcher
/// `Key: "F9"` silently unbound the entry. Resolution reuses
/// the one name table every other entry point shares
/// ([`vk_by_key_name`]: both displayed-name tables, aliases,
/// case-insensitive, padded); `"None"` is the unbound label and
/// denotes 0, as does the `KeyCode0` escape, while an unknown
/// name (`"Banana"`, `"F25"`) yields `None` so the field keeps
/// its fallback. Callers try the numeric coercion first, so a
/// numeric string keeps denoting that VK (`"5"` is VK 5, not
/// the D5 row the bare digit displays as).
pub fn hotkey_key_from_name(text: &str) -> Option<i32> {
    if is_unbound_key_name(text) {
        return Some(0);
    }
    let vk = vk_by_key_name(text);
    if vk != 0 {
        return Some(vk);
    }
    // `vk_by_key_name` returns 0 for the recognised `KeyCode0`
    // escape exactly as for an unknown name; tell them apart
    // through the lookup's own escape tail.
    if keycode_escape_tail(text).is_some_and(|tail| tail.trim().parse::<i32>() == Ok(0)) {
        return Some(0);
    }
    None
}

/// Whether a launcher entry `Path` value decodes on this
/// platform: the plain string form, or this platform's tagged
/// unit array (`{"unix": [<bytes>]}` / `{"windows": [<UTF-16
/// units>]}`) within the load's unit cap. A foreign tag or a
/// garbage unit array loads as the empty path. A NUL-bearing
/// spelling (embedded `\u0000` in the string, a 0 unit in the
/// array) also loads as the empty path — no filesystem allows
/// NUL in a path, so it can never replay — and counts as not
/// decodable here so the healing save `.bak`-preserves the
/// original store.
fn launcher_entry_path_decodable(value: &serde_json::Value) -> bool {
    if let Some(text) = value.as_str() {
        return !text.contains('\0');
    }
    let Some(map) = value.as_object() else {
        return false;
    };
    if map.len() != 1 {
        return false;
    }
    const MAX_ENTRY_PATH_UNITS: usize = 1 << 20;
    // A padded platform tag (`{" unix ": [...]}`) is the same
    // tag hand-edited; the lone key cannot be ambiguous.
    let tagged = |tag: &str| {
        map.get(tag).or_else(|| {
            map.iter()
                .find(|(key, _)| key.trim() == tag && key.as_str() != tag)
                .map(|(_, value)| value)
        })
    };
    #[cfg(unix)]
    {
        let Some(units) = tagged("unix").and_then(|v| v.as_array()) else {
            return false;
        };
        units.len() <= MAX_ENTRY_PATH_UNITS
            && units.iter().all(|u| {
                u.as_u64()
                    .is_some_and(|n| n != 0 && u8::try_from(n).is_ok())
            })
    }
    #[cfg(windows)]
    {
        let Some(units) = tagged("windows").and_then(|v| v.as_array()) else {
            return false;
        };
        units.len() <= MAX_ENTRY_PATH_UNITS
            && units.iter().all(|u| {
                u.as_u64()
                    .is_some_and(|n| n != 0 && u16::try_from(n).is_ok())
            })
    }
    #[cfg(not(any(unix, windows)))]
    {
        false
    }
}

/// Whether a STRICT-parsed launcher document (`launcher.json`)
/// would lose content going through the ui lenient load + save:
/// a case-variant spelling of a known key (top-level or
/// per-entry — load recognized it, the save heals it to the
/// canonical spelling, like settings), a non-array `Hotkeys`,
/// non-object elements, entries past [`MAX_LAUNCHER_ENTRIES`],
/// fields that fall back to their default instead of coercing,
/// modifier bits the load masks away, out-of-byte VKs (and the
/// LWin/RWin codes 91/92, which render as "None" in the capture
/// control) the load drops to unbound, and entry paths that do
/// not decode on this platform or bear an embedded NUL (healed
/// to the empty path). Genuinely unknown/future keys
/// are NOT lossy: the
/// ui save keeps top-level ones verbatim from the current
/// document and per-entry ones ride along with their entry.
/// Value-preserving coercions (`"88"`, `88.0`, `"88.0"`,
/// `Enabled: 0` / `0.0` / `"0"`) are NOT lossy — the loaded
/// value is the stored value, judged by exact decimal value
/// (see [`exact_integral_number`]). An oversize Key/Modifier clamps
/// then drops/masks on load, so it stays lossy above. A
/// non-object document is [`preserve_corrupt_store`]'s case,
/// and a shadowed duplicate key is caught there too. `pub` so
/// the ui caller's preserve step and this module's writer share
/// the one predicate, like
/// [`launcher_settings_document_is_lossy`].
pub fn launcher_document_is_lossy(text: &str) -> bool {
    let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(text) else {
        return false;
    };
    let padded_top = unambiguous_padded_keys(
        map.keys().map(String::as_str),
        &["Hotkeys", "StartLauncherMinimized"],
    );
    for (key, value) in &map {
        // Judge a recognized padded key as the canonical key
        // it heals to; ambiguous padded spellings fall through
        // as foreign (preserved verbatim, not lossy).
        let effective = padded_top.get(key).map_or(key.as_str(), String::as_str);
        match effective {
            "Hotkeys" => {
                let serde_json::Value::Array(arr) = value else {
                    return true;
                };
                if arr.len() > MAX_LAUNCHER_ENTRIES {
                    return true;
                }
                for element in arr {
                    let serde_json::Value::Object(fields) = element else {
                        return true;
                    };
                    let padded_fields = unambiguous_padded_keys(
                        fields.keys().map(String::as_str),
                        &["Key", "Modifier", "Path", "Enabled"],
                    );
                    for (field, field_value) in fields {
                        let effective_field = padded_fields
                            .get(field)
                            .map_or(field.as_str(), String::as_str);
                        let lossy = match effective_field {
                            "Key" => exact_coerce_i32(field_value)
                                .is_none_or(|vk| !(0..=255).contains(&vk) || vk == 91 || vk == 92),
                            "Modifier" => {
                                exact_coerce_i32(field_value).is_none_or(|mods| mods & !0xF != 0)
                            }
                            "Path" => !launcher_entry_path_decodable(field_value),
                            "Enabled" => exact_coerce_bool(field_value).is_none(),
                            // Case-variant of a known field: load
                            // recognized it, the heal removes the
                            // spelling. Genuinely unknown fields
                            // ride along with the entry verbatim.
                            _ => ["Key", "Modifier", "Path", "Enabled"]
                                .iter()
                                .any(|known| field.eq_ignore_ascii_case(known)),
                        };
                        if lossy {
                            return true;
                        }
                    }
                }
            }
            "StartLauncherMinimized" => {
                if exact_coerce_bool(value).is_none() {
                    return true;
                }
            }
            // Case-variant of a known key: load recognized it,
            // the heal removes the spelling. Genuinely unknown
            // keys are merged verbatim by the save.
            _ => {
                if key.eq_ignore_ascii_case("Hotkeys")
                    || key.eq_ignore_ascii_case("StartLauncherMinimized")
                {
                    return true;
                }
            }
        }
    }
    false
}

/// Whether a STRICT-parsed scheduler document
/// (`scheduled.json`, a JSON array of scheduled-macro entries)
/// would lose content on save: a non-object element (the app
/// load keeps it verbatim only in its own process — a direct
/// write destroys it), a case-variant spelling of a known
/// entry key (load recognizes it as that field and the save
/// heals it to the canonical spelling, dropping any variant
/// shadow of an exact key), a `File` that is neither a string
/// nor this platform's exact tagged unit array for a
/// non-UTF-8 path (a foreign tag does not decode here), a
/// `Frequency` that is not one of
/// the five stored spellings (a case-variant loads as that
/// frequency and heals; anything else loads as `Daily`), a
/// `null`/wrong-typed `File`/`Time`/`FirstRun` (loads as the
/// empty/`"09:00"` default), an out-of-`i32` numeric field
/// (load clamps it to the bound), or an ambiguous numeric
/// field (`3.5`, `"Mon"` — the whole entry then fails to parse
/// and only the loading process re-emits it). The
/// value-preserving numeric spellings load coerces (exactly
/// integral float, decimal string, in range) are NOT lossy,
/// like the launcher store's. Genuinely unknown/future
/// entry keys are NOT lossy — the entry carries them verbatim
/// across load/save. Absent fields are NOT lossy either — the
/// load defaults them and the save writes the defaults back,
/// destroying nothing stored. A non-array document is
/// [`preserve_corrupt_store`]'s case, and a shadowed duplicate
/// key is caught there too. `pub` so the app caller's preserve
/// step and this module's writer share the one predicate, like
/// [`launcher_document_is_lossy`].
/// Whether a scheduler entry `File` value is in the exact
/// form the save re-emits: a plain string, or this platform's
/// tagged unit array (`{"unix": [<bytes>]}` / `{"windows":
/// [<UTF-16 units>]}`) spelling a path that is NOT valid
/// UTF-8 (a UTF-8 spelling heals to the plain string, a
/// padded/foreign tag or garbage units do not decode — all
/// lossy, so the original is `.bak`-preserved).
fn scheduled_file_value_is_canonical(value: &serde_json::Value) -> bool {
    if value.is_string() {
        return true;
    }
    let Some(map) = value.as_object() else {
        return false;
    };
    if map.len() != 1 {
        return false;
    }
    const MAX_UNITS: usize = 1 << 20;
    #[cfg(unix)]
    {
        let Some(units) = map.get("unix").and_then(|v| v.as_array()) else {
            return false;
        };
        if units.len() > MAX_UNITS {
            return false;
        }
        let bytes: Option<Vec<u8>> = units
            .iter()
            .map(|u| u.as_u64().and_then(|n| u8::try_from(n).ok()))
            .collect();
        bytes.is_some_and(|b| std::str::from_utf8(&b).is_err())
    }
    #[cfg(windows)]
    {
        let Some(units) = map.get("windows").and_then(|v| v.as_array()) else {
            return false;
        };
        if units.len() > MAX_UNITS {
            return false;
        }
        let wide: Option<Vec<u16>> = units
            .iter()
            .map(|u| u.as_u64().and_then(|n| u16::try_from(n).ok()))
            .collect();
        wide.is_some_and(|w| String::from_utf16(&w).is_err())
    }
    #[cfg(not(any(unix, windows)))]
    {
        false
    }
}

pub fn scheduled_document_is_lossy(text: &str) -> bool {
    let Ok(serde_json::Value::Array(entries)) = serde_json::from_str::<serde_json::Value>(text)
    else {
        return false;
    };
    const KNOWN_KEYS: [&str; 8] = [
        "File",
        "Time",
        "Frequency",
        "DayOfWeek",
        "DayOfMonth",
        "IntervalHours",
        "IntervalMinutes",
        "FirstRun",
    ];
    entries.iter().any(|entry| {
        let serde_json::Value::Object(fields) = entry else {
            return true;
        };
        let padded = unambiguous_padded_keys(fields.keys().map(String::as_str), &KNOWN_KEYS);
        fields.iter().any(|(key, value)| {
            match padded.get(key).map_or(key.as_str(), String::as_str) {
                // `File` also accepts this platform's tagged
                // unit array for a non-UTF-8 path, but only in
                // the exact canonical form the save re-emits:
                // a foreign/padded tag, garbage units, or units
                // spelling a UTF-8 path (healed to the plain
                // string) lose their spelling on save.
                "File" => !scheduled_file_value_is_canonical(value),
                "Time" | "FirstRun" => !value.is_string(),
                "Frequency" => !matches!(
                    value.as_str(),
                    Some("Daily" | "Weekly" | "Monthly" | "OneTime" | "Hourly")
                ),
                "DayOfWeek" | "DayOfMonth" | "IntervalHours" | "IntervalMinutes" => {
                    // In-range integer, exactly integral float
                    // spelling and decimal string all load as
                    // the value they denote; oversize clamps,
                    // ambiguous spellings and numbers that only
                    // round onto an integer through `f64`
                    // (`7.000000000000000001`, `1e-400`) lose
                    // their exact value on the healing save, so
                    // all are lossy here.
                    let in_range = |n: i64| i32::try_from(n).is_ok();
                    !(exact_integral_i32(value).is_some()
                        || value
                            .as_str()
                            .and_then(decimal_string_i64)
                            .is_some_and(in_range))
                }
                // A case-variant of a known key heals on save; a
                // genuinely unknown key is preserved verbatim.
                _ => KNOWN_KEYS
                    .iter()
                    .any(|known| known.eq_ignore_ascii_case(key)),
            }
        })
    })
}

/// Coerce the unambiguous spellings a hand editor or sync tool
/// can emit for a known field, so they load as the value they
/// denote instead of failing the probe below and falling back
/// to the field default: an integral float or decimal string
/// for an integer field (`RecordKey: 0.0` / `"0"` is an unbound
/// hotkey, not the default chord; `NumberOfPlaybacks: "7"` is
/// 7, not 1) and a numeric or string boolean for a boolean
/// field (`EnableKeyboardRecording: 0` / `"false"` / `"no"` is
/// off — dropping it to the `true` default would record the
/// keyboard the user turned off; the launcher and scheduler
/// stores coerce the same numeric spellings, and the word
/// spellings `yes`/`no`/`on`/`off`/`enabled`/`disabled` load
/// here too, see [`word_bool`]). An integral value outside `i32`
/// range clamps to the nearest `i32` bound instead of failing
/// the probe: `PlaybackSpeed: 1000` already clamps to 9 in
/// [`sanitize_loaded_settings`], so `3000000000` (or its string
/// spelling) must not fall back to the default 5, and a hotkey
/// VK that large must drop to unbound there, not resurrect the
/// default chord. A magnitude that overflows `f64` (`1e999`,
/// a several-hundred digit integer) is still an out-of-range
/// integer and clamps the same way, judged exactly. The
/// mirror spelling underflows `f64` to 0.0 (`1e-999`): it is
/// a fraction, not the integer 0 — coercing it minted the
/// infinite-playback sentinel for `NumberOfPlaybacks` and
/// switched keyboard recording off, so it keeps the per-field
/// fallback like `0.5`. (A fraction that merely rounds onto
/// a nonzero integer through `f64`, `7.000000000000000001`,
/// still loads as that integer; the lossy-document check
/// `.bak`-preserves the precision-distinct original.)
/// Anything ambiguous passes through untouched
/// and keeps the per-field fallback: non-integral floats,
/// non-decimal strings (`"700px"`, `"maybe"`), booleans in
/// numeric fields, and unknown keys. The named spellings
/// that do coerce are a hotkey field's (`*KeyMod: "Ctrl"`,
/// see [`hotkey_modifiers_from_name`]; `*Key: "F9"`, see
/// [`hotkey_key_from_name`]): the modifier and key names are
/// what the UI shows, so they denote the flags/VK exactly,
/// unlike a unit-suffixed number.
fn coerce_stored_spelling(
    key: &str,
    value: serde_json::Value,
    defaults: &SettingsDocument,
) -> serde_json::Value {
    let is_bool_field = defaults.get(key).is_some_and(|d| d.is_boolean());
    let is_int_field = defaults.get(key).is_some_and(|d| d.is_number())
        || matches!(
            key,
            "WindowTop" | "WindowLeft" | "WindowWidth" | "WindowHeight"
        );
    if is_bool_field {
        if let Some(b) = exact_coerce_bool(&value) {
            return serde_json::json!(b);
        }
        // A fraction rounding onto a nonzero integer through
        // `f64` still coerces (see the doc comment); one that
        // underflows to 0.0 must not mint `false`.
        if let Some(n) = value.as_f64() {
            if n.is_finite() && n != 0.0 && n.fract() == 0.0 {
                return serde_json::json!(true);
            }
        }
    } else if is_int_field {
        if let Some(n) = exact_coerce_i32(&value) {
            return serde_json::json!(n);
        }
        if key.ends_with("KeyMod") {
            if let Some(flags) = value.as_str().and_then(hotkey_modifiers_from_name) {
                return serde_json::json!(flags);
            }
        } else if key.ends_with("Key") {
            if let Some(vk) = value.as_str().and_then(hotkey_key_from_name) {
                return serde_json::json!(vk);
            }
        }
        // Same rounding rule as the boolean arm: onto a
        // nonzero integer coerces, underflow to 0.0 does not
        // mint the integer 0.
        if let Some(n) = value.as_f64() {
            if n.is_finite() && n != 0.0 && n.fract() == 0.0 {
                return serde_json::json!(n.clamp(i32::MIN as f64, i32::MAX as f64) as i64);
            }
        }
    }
    value
}

/// W4-M8: per-field tolerant document parse. `Settings.Load` reads
/// each registry value independently (`GetValue` per key), so one bad
/// value only affects that setting — this implementation's previous whole-document
/// `serde_json::from_str(...).unwrap_or_default()` let ONE wrong-typed
/// field reset all 37 settings, a bigger blast radius than the specified behaviour.
/// serde's container `#[serde(default)]` cannot express per-field
/// fallback, so each top-level key is validated IN ISOLATION: a
/// single-key probe `{"K": v}` must deserialize as `Settings` for the
/// pair to survive into the final parse; a failing field is dropped and
/// `#[serde(default)]` supplies that field's default on the final pass.
/// Fields are independent (no cross-field validation in `Settings`), so
/// per-key probing is exact. Unknown keys pass the probe (serde ignores
/// them) and are ignored by the final parse as before. A non-object
/// top level still yields pure defaults, matching the old corrupt-file
/// fallback.
/// The clamped `UiScalePercent` a stored JSON number denotes:
/// truncate toward zero, then clamp to 50..=300, judged by
/// exact decimal value — `as_f64` yields nothing for a
/// magnitude that overflows `f64` (`1e999`), which dropped
/// the field to the 100 default instead of clamping to 300
/// like `10000` does. `None` for a non-number.
fn ui_scale_percent_number(value: &serde_json::Value) -> Option<i64> {
    let spelling = value.as_number()?.to_string();
    let Some((negative, digits, exponent)) = normalized_decimal(&spelling) else {
        // The exponent literal overflows `i64` arithmetic: a
        // zero mantissa is still zero, anything else is a
        // magnitude beyond either bound, clamped by sign.
        let (mantissa, _) = spelling.split_once(['e', 'E'])?;
        if !mantissa.bytes().any(|b| (b'1'..=b'9').contains(&b)) {
            return Some(50);
        }
        return Some(if spelling.starts_with('-') { 50 } else { 300 });
    };
    if digits.is_empty() {
        return Some(50);
    }
    // Integer digits of the truncated magnitude: the value is
    // `digits * 10^exponent` with no trailing zeros in
    // `digits`, so this count decides the clamp without ever
    // materializing the number.
    let integer_digits = digits.len() as i64 + exponent;
    if negative || integer_digits <= 0 {
        return Some(50);
    }
    if integer_digits > 3 {
        return Some(300);
    }
    let magnitude: i64 = if exponent >= 0 {
        format!("{digits}{}", "0".repeat(exponent as usize))
            .parse()
            .ok()?
    } else {
        digits[..integer_digits as usize].parse().ok()?
    };
    Some(magnitude.clamp(50, 300))
}

fn parse_settings_lenient(text: &str) -> Settings {
    let Some(serde_json::Value::Object(map)) = parse_store_value(text) else {
        return Settings::default();
    };
    // Field kinds for the numeric-spelling coercion below, taken
    // from the serialized defaults so a future field is covered
    // automatically. The `Window*` geometry keys are absent there
    // (unset sentinel omitted) and are integers.
    let defaults = settings_to_json_map(&Settings::default()).unwrap_or_default();
    let mut clean = serde_json::Map::with_capacity(map.len());
    // Case-variant spellings of known keys load as that setting
    // (see `canonical_settings_key`), but an exact canonical key
    // in the same document is authoritative — the variant is a
    // shadowed duplicate then, even when the exact value is
    // wrong-typed and falls back to the default. Among variants
    // of one key the last spelling wins, like duplicate keys.
    let exact_keys: std::collections::HashSet<String> = map
        .keys()
        .filter(|key| canonical_settings_key(key) == Some(key.as_str()))
        .cloned()
        .collect();
    let mut variants: Vec<(String, serde_json::Value)> = Vec::new();
    let mut entries: Vec<(String, serde_json::Value)> = Vec::with_capacity(map.len());
    // Recognized padded spellings load as the canonical key,
    // like case-variants; ambiguous ones stay foreign (the
    // probe below ignores them, the save merge preserves
    // them verbatim).
    let padded = unambiguous_padded_keys(map.keys().map(String::as_str), canonical_settings_keys());
    for (key, value) in map {
        if let Some(canonical) = padded.get(&key) {
            variants.push((canonical.clone(), value));
            continue;
        }
        match canonical_settings_key(&key) {
            Some(canonical) if canonical != key => {
                variants.push((canonical.to_string(), value));
            }
            _ => entries.push((key, value)),
        }
    }
    for (canonical, value) in variants {
        if !exact_keys.contains(&canonical) {
            entries.push((canonical, value));
        }
    }
    for (key, value) in entries {
        // `UiScalePercent` is this implementation's own accessibility
        // setting, hand-edited in the store: any JSON number is a
        // percent the user meant, so clamp/truncate it into
        // 50..=300 here instead of letting the i32 probe below drop
        // `150.0` / `3000000000` to the 100 default while an
        // in-i32 `10000` clamps to 300; a decimal-string spelling
        // (`"150"`) is the same percent. A magnitude that
        // overflows `f64` (`1e999`) clamps to the same bound by
        // sign instead of dropping to the default. Wrong types
        // (bool/null, a non-decimal string) still drop to the
        // default like every other field.
        let value = if key == "UiScalePercent" {
            let numeric = ui_scale_percent_number(&value).or_else(|| {
                value
                    .as_str()
                    .filter(|text| decimal_string_parts(text).is_some())
                    .and_then(|text| text.trim().parse::<f64>().ok())
                    .map(|n| n.trunc().clamp(50.0, 300.0) as i64)
            });
            match numeric {
                Some(n) => serde_json::json!(n),
                None => value,
            }
        } else {
            coerce_stored_spelling(&key, value, &defaults)
        };
        let mut probe = serde_json::Map::new();
        probe.insert(key.clone(), value.clone());
        if serde_json::from_value::<Settings>(serde_json::Value::Object(probe)).is_ok() {
            clean.insert(key, value);
        }
    }
    serde_json::from_value(serde_json::Value::Object(clean)).unwrap_or_default()
}

/// Shared `WindowTop`/`WindowLeft` stored-value normalization for BOTH
/// persistence paths (JSON via [`normalize_stored_window_origin`], HKCU
/// via `import_windows_registry_settings` — audit w4 §4.8). `None` = key
/// absent -> the `-1` "never stored" sentinel that triggers the centred
/// screen-relative default at apply time; `Some(-1)` = a stored -1,
/// which is NOT unset — the specified `WindowTop`/`WindowLeft` getters clamp
/// any stored `<0` to 0 — so it normalizes to
/// 0. Other values pass through verbatim.
fn stored_window_origin(value: Option<i32>) -> i32 {
    match value {
        Some(-1) => 0,
        Some(v) => v,
        None => -1,
    }
}

/// audit/runtime-settings.md F1: `-1` is this implementation's "never stored"
/// sentinel for `WindowTop`/`WindowLeft` (the specified registry `GetValue`
/// defaults are screen-relative and computed at apply time), but serde's
/// container `default` cannot distinguish a MISSING key from a stored
/// `-1`. The `Settings.WindowTop`/`WindowLeft` getters clamp ANY
/// stored `<0` — and anything above `WorkingArea - 50` — to `0`
///, so a stored `-1` must clamp to 0 as well,
/// not centre. When the raw JSON shows the key present with value
/// `-1`, rewrite it to `0` — the exact value the specified getter yields — so
/// the apply-time `csharp_window_origin` (ui/main.rs) takes the same
/// branch as any other stored value. Other negatives pass through raw
/// and clamp downstream identically.
fn normalize_stored_window_origin(text: &str, settings: &mut Settings) {
    let Some(serde_json::Value::Object(map)) = parse_store_value(text) else {
        return;
    };
    for (key, slot) in [
        ("WindowTop", &mut settings.window_top),
        ("WindowLeft", &mut settings.window_left),
    ] {
        // Only a stored -1 is rewritten; every other value (including
        // other negatives and absent keys) keeps what the lenient parse
        // produced — identical to [`stored_window_origin`] on the
        // registry path. The `-1.0` float and `"-1"` string
        // spellings count as stored -1 too (the lenient parse
        // coerces both to the integer).
        // Exact spelling wins; a case-variant spelling counts too
        // (load recognized it as this key).
        let padded =
            unambiguous_padded_keys(map.keys().map(String::as_str), canonical_settings_keys());
        let stored = map.get(key).or_else(|| {
            map.iter()
                .find(|(k, _)| {
                    canonical_settings_key(k) == Some(key)
                        || padded.get(k.as_str()).is_some_and(|c| c == key)
                })
                .map(|(_, v)| v)
        });
        if stored.is_some_and(|value| {
            value.as_f64() == Some(-1.0) || value.as_str().and_then(decimal_string_i64) == Some(-1)
        }) {
            *slot = stored_window_origin(Some(-1));
        }
    }
}

/// Write `settings` as JSON to the platform path, creating the config
/// directory. Returns the I/O error instead of swallowing it like the specified
/// `Save` does, so callers can log failures.
pub fn save_settings(settings: &Settings) -> io::Result<()> {
    match settings_path() {
        Some(path) => save_settings_to(&path, settings),
        None => Err(io::Error::new(
            io::ErrorKind::NotFound,
            "no platform config directory",
        )),
    }
}

/// Resolve a symlink chain to the path a plain truncating write
/// would land on: relative targets resolve against the link's
/// directory, and a dangling final link resolves to its (not yet
/// existing) target so the write creates it instead of replacing
/// the link. `canonicalize` cannot do this — it fails on dangling
/// links. A chain still linking after 40 hops is a loop and errors
/// like the `ELOOP` a plain write would raise, instead of silently
/// replacing one of the loop's links.
pub fn resolve_symlink_target(path: &Path) -> io::Result<PathBuf> {
    let mut effective = path.to_path_buf();
    for _ in 0..40 {
        match fs::symlink_metadata(&effective) {
            Ok(md) if md.file_type().is_symlink() => {
                let target = fs::read_link(&effective)?;
                effective = if target.is_absolute() {
                    target
                } else {
                    effective
                        .parent()
                        .map(|p| p.join(&target))
                        .unwrap_or(target)
                };
            }
            _ => return Ok(effective),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("too many levels of symbolic links: {}", path.display()),
    ))
}

/// The fully-resolved path a write through `path` lands on when
/// a symlinked PARENT directory (or a `..` detour in the final
/// link's target) makes it differ from the symlink-resolved
/// target spelling — `linkdir/out.exe` where `linkdir` points
/// elsewhere lands on `realdir/out.exe`, a file no prompt naming
/// only `linkdir/out.exe` (or only a final link's target under
/// `linkdir`) ever named. `None` when the landing path is the
/// target spelling itself (the common case: no parent symlink),
/// when the final link chain does not resolve (a loop — the
/// writer's own guard reports it), or when the deepest existing
/// ancestor cannot be canonicalized. A not-yet-existing target
/// (dangling final link, missing parent chain) resolves through
/// its deepest existing ancestor, so the created file is named
/// where it will actually appear.
pub fn resolved_landing_path(path: &Path) -> Option<PathBuf> {
    let target = resolve_symlink_target(path).ok()?;
    let absolute = std::path::absolute(&target).unwrap_or_else(|_| target.clone());
    let mut ancestor = absolute.as_path();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if ancestor.exists() {
            break;
        }
        match ancestor.file_name() {
            Some(name) => {
                tail.push(name.to_os_string());
                ancestor = ancestor.parent()?;
            }
            None => break,
        }
    }
    let mut landing = ancestor.canonicalize().ok()?;
    // Windows `canonicalize` returns the verbatim `\\?\` form;
    // strip it (and map `\\?\UNC\` back to `\\`) so the prompt
    // names the path the user recognises and the comparison
    // below is not defeated by the prefix alone.
    #[cfg(windows)]
    {
        let spelled = landing.to_string_lossy();
        if let Some(rest) = spelled.strip_prefix(r"\\?\UNC\") {
            landing = PathBuf::from(format!(r"\\{rest}"));
        } else if let Some(rest) = spelled.strip_prefix(r"\\?\") {
            landing = PathBuf::from(rest);
        }
    }
    for component in tail.iter().rev() {
        landing.push(component);
    }
    let same = if cfg!(windows) {
        landing
            .to_string_lossy()
            .eq_ignore_ascii_case(&absolute.to_string_lossy())
    } else {
        landing == absolute
    };
    (!same).then_some(landing)
}

/// How old an atomic-write tmp file must be before the startup
/// sweep treats it as orphaned. A live writer holds its tmp for
/// milliseconds (write + sync + rename); an hour is far beyond any
/// real save, so a tmp older than that belongs to a process that
/// died between creation and rename.
const ORPHAN_TMP_MIN_AGE_NANOS: u128 = 3_600_000_000_000;

/// Most directory entries the orphan-tmp sweep will collect and
/// scan. The sweep runs synchronously at startup (config dir)
/// and before saves/compiles in arbitrary user directories, so
/// collecting every entry of a stuffed directory first — as it
/// once did — let that directory stall the caller and grow
/// memory without bound before a single candidate was even
/// examined. Past this many entries the sweep is skipped whole:
/// the verdict does not depend on `read_dir` order, and nothing
/// is deleted on a partial view (a symlink past the cap could
/// name a candidate before it, and that candidate is live
/// content under the link). The cost is only litter — orphans
/// in an over-cap directory stay until it shrinks — never data
/// loss, and ordinary config/save directories sit far below it.
const MAX_ORPHAN_SWEEP_ENTRIES: usize = 4096;

/// Whether a process with `pid` currently exists. Conservative:
/// anything short of a definite "no such process" counts as alive,
/// so the orphan sweep below never deletes a file whose writer
/// might still be running (a reused pid merely delays the sweep
/// until that process exits — litter, never data loss). `pid == 0`
/// is never a writer this app spawned a tmp for.
fn pid_is_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        // A pid above i32::MAX cannot be probed: cast to pid_t it
        // would go negative, and kill(2) reads negative pids as
        // process groups. Real pids never reach there, so treat
        // the stamp as unprovable and keep the file.
        if pid > i32::MAX as u32 {
            return true;
        }
        // SAFETY: kill(pid, 0) sends no signal; it only probes
        // existence/permission.
        if unsafe { libc::kill(pid as libc::pid_t, 0) } == 0 {
            return true;
        }
        // EPERM: exists but owned by another user. ESRCH: gone.
        // Anything else is not proof of death.
        io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
    }
    #[cfg(windows)]
    {
        // kernel32, declared like GetDiskFreeSpaceExW below (the
        // windows crate feature is not enabled in this crate).
        extern "system" {
            fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut std::ffi::c_void;
            fn GetExitCodeProcess(handle: *mut std::ffi::c_void, exit_code: *mut u32) -> i32;
            fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
            fn GetLastError() -> u32;
        }
        const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
        const STILL_ACTIVE: u32 = 259;
        const ERROR_INVALID_PARAMETER: u32 = 87;
        // SAFETY: plain kernel32 calls; the handle, when non-null,
        // is closed on every path below.
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                // INVALID_PARAMETER is the documented "no such
                // pid"; ACCESS_DENIED and friends mean it exists.
                return GetLastError() != ERROR_INVALID_PARAMETER;
            }
            let mut exit_code = STILL_ACTIVE;
            let queried = GetExitCodeProcess(handle, &mut exit_code) != 0;
            CloseHandle(handle);
            // A failed query is not proof of death either.
            !queried || exit_code == STILL_ACTIVE
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        // No probe available: keep the file rather than guess.
        true
    }
}

/// Base of the short staging name an atomic writer falls back to
/// when the destination name itself leaves no room for the usual
/// `<name>.tmp.<pid>.<counter>.<nanos>` sibling under the
/// filesystem's component-length limit (a near-255-byte macro
/// name): `.omr-save.<hash>.tmp.<pid>.<counter>.<nanos>`, where
/// `<hash>` is a stable hash of the destination file name. The
/// hash keeps the orphan sweep's per-destination match working
/// for this shape — the sweep recomputes it from the destination
/// being written again — without embedding the long name itself.
/// It is an identifier for sweep matching only, not a proof of
/// ownership: the sweep's age/mtime/dead-pid conditions still
/// decide, exactly as for the long shape.
const SHORT_STAGING_PREFIX: &str = ".omr-save.";

/// Base of the legacy short staging name the guarded UI save
/// minted before the base carried the destination hash: the
/// plain `.omr-save.tmp.<pid>.<counter>.<nanos>` sibling, which
/// names no destination. No writer mints it any more, but a
/// crash orphan in that shape still sits in some user
/// directory, and the per-destination sweep is the only trigger
/// that ever scans such a directory — so the sweep recognises
/// the legacy base too (under the same dead-pid/age/mtime
/// guards), instead of leaving the orphan there forever.
const LEGACY_SHORT_STAGING_BASE: &str = ".omr-save";

/// FNV-1a 64-bit: tiny, stable across processes and releases
/// (unlike the std hasher, whose output is not), which the sweep
/// needs to recognise a short staging orphan a previous process
/// left behind.
fn staging_name_hash(name: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in name {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// The short staging base for a destination PATH: the same
/// `.omr-save.<hash>` base [`create_atomic_tmp`] mints, exposed
/// so a writer outside this crate staging beside a near-limit
/// destination (the guarded UI save) mints exactly the base the
/// per-destination orphan sweep recomputes, instead of a
/// look-alike the sweep cannot attribute to that destination.
pub fn short_staging_base_for(path: &Path) -> String {
    match path.file_name() {
        Some(name) => short_staging_base_for_name(name),
        None => format!(
            "{SHORT_STAGING_PREFIX}{:016x}",
            staging_name_hash(&[])
        ),
    }
}

/// Bytes identifying a destination file name for the short
/// staging hash: the UTF-8 bytes when the name is UTF-8 (so a
/// name minted before this hash covered non-UTF-8 names keeps
/// the same base), else the platform encoding — raw bytes on
/// Unix, UTF-16LE on Windows — so two distinct non-UTF-8 names
/// never share a base through a lossy conversion.
fn os_str_hash_bytes(name: &OsStr) -> Vec<u8> {
    if let Some(name) = name.to_str() {
        return name.as_bytes().to_vec();
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        name.as_bytes().to_vec()
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        name.encode_wide().flat_map(u16::to_le_bytes).collect()
    }
    #[cfg(not(any(unix, windows)))]
    {
        name.to_string_lossy().into_owned().into_bytes()
    }
}

/// The short staging base for a destination file name in its
/// native encoding, UTF-8 or not.
fn short_staging_base_for_name(name: &OsStr) -> String {
    format!(
        "{SHORT_STAGING_PREFIX}{:016x}",
        staging_name_hash(&os_str_hash_bytes(name))
    )
}

/// A file name as comparable units for the orphan sweep: raw
/// bytes on Unix, UTF-16 code units on Windows, Unicode scalar
/// values elsewhere. The staging suffix the sweep parses
/// (`.tmp.`/`.snap.` plus ASCII pid/counter/nanos) is plain
/// ASCII in every encoding, and the destination part is only
/// ever compared for equality, so units let a non-UTF-8
/// destination name match its own orphans exactly — never
/// through a lossy conversion, which could attribute another
/// file's orphan to it. `None` only where the platform encoding
/// is neither bytes nor wide units and the name is not UTF-8;
/// such a name matches nothing (the ASCII legacy/short staging
/// shapes still parse and can be reclaimed).
fn name_units(name: &OsStr) -> Option<Vec<u32>> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Some(name.as_bytes().iter().map(|b| u32::from(*b)).collect())
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        Some(name.encode_wide().map(u32::from).collect())
    }
    #[cfg(not(any(unix, windows)))]
    {
        name.to_str()
            .map(|name| name.chars().map(u32::from).collect())
    }
}

/// Parse an ASCII decimal stamp from sweep name units, with the
/// same acceptance as `str::parse` for the integer types the
/// sweep used before (optional leading `+`, leading zeros,
/// overflow rejected).
fn parse_stamp_units<T>(units: &[u32]) -> Option<T>
where
    T: TryFrom<u128>,
{
    let digits = match units.split_first() {
        Some((&first, rest)) if first == u32::from(b'+') => rest,
        _ => units,
    };
    if digits.is_empty() {
        return None;
    }
    let mut value: u128 = 0;
    for &unit in digits {
        let digit = u8::try_from(unit).ok()?;
        if !digit.is_ascii_digit() {
            return None;
        }
        value = value
            .checked_mul(10)?
            .checked_add(u128::from(digit - b'0'))?;
    }
    T::try_from(value).ok()
}

/// One counter for every atomic tmp/snap sibling this process
/// creates, so two writers in the same process (including the
/// short staging shape, where different destinations share the
/// fixed prefix) can never mint the same sibling name; the pid
/// separates processes and the nanos stamp dates the orphan for
/// the sweep.
static ATOMIC_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Create the tmp/snap sibling for an atomic write to `dest`
/// (`kind` is `"tmp"` for new content awaiting rename, `"snap"`
/// for the old-content rollback snapshot) through `open`, which
/// must create exclusively (`create_new`) so a name collision
/// errors instead of clobbering another writer's sibling.
///
/// The sibling normally extends the destination name
/// (`<name>.tmp.<pid>.<counter>.<nanos>`). When that creation is
/// refused as an invalid file name — the destination name is
/// legal but leaves no room for the suffix under the component
/// limit, so staging beside it under its own name can never
/// succeed and the file could not be saved at all — retry once
/// under the short staging name (see [`SHORT_STAGING_PREFIX`])
/// in the same directory: same exclusive creation, same rename
/// commit, only the sibling's name differs. If the short name is
/// then refused for permission (a read-only directory, which the
/// name-length error masked), that error is what the caller
/// sees, so its read-only-directory in-place fallback still
/// applies. Every other failure is returned as-is, without a
/// retry that could mask it.
fn create_atomic_tmp(
    dest: &Path,
    kind: &str,
    open: &mut dyn FnMut(&Path) -> io::Result<fs::File>,
) -> io::Result<(PathBuf, fs::File)> {
    let suffix = format!(
        ".{kind}.{}.{:x}.{}",
        std::process::id(),
        ATOMIC_TMP_COUNTER.fetch_add(1, Ordering::Relaxed),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let mut tmp = dest.as_os_str().to_os_string();
    tmp.push(&suffix);
    let tmp = PathBuf::from(tmp);
    match open(&tmp) {
        Ok(file) => Ok((tmp, file)),
        Err(e) if e.kind() == io::ErrorKind::InvalidFilename => {
            let short = dest
                .parent()
                .unwrap_or_else(|| Path::new(""))
                .join(format!("{}{suffix}", short_staging_base_for(dest)));
            let file = open(&short)?;
            Ok((short, file))
        }
        Err(e) => Err(e),
    }
}

/// Remove orphaned atomic-write tmp files from `dir`: names matching
/// the exact `<name>.tmp.<pid>.<counter-hex>.<nanos>` scheme the
/// atomic writers create (and the `<name>.snap.…` scheme the
/// streamed in-place rollback snapshot uses — see
/// [`stream_in_place_backup`] — including the short staging
/// variant of both for near-limit destination names, see
/// [`SHORT_STAGING_PREFIX`]), stamped more than
/// [`ORPHAN_TMP_MIN_AGE_NANOS`] before `now_nanos`, not created by
/// this process, whose writer pid no longer exists, and not
/// modified within the same window. The mtime condition matters
/// for the streaming writers (COPY FILE, compile): a copy that
/// legitimately runs for over an hour carries an old name stamp
/// but a fresh mtime, and must not be swept from under its writer.
/// The pid condition covers the writer whose tmp mtime goes stale
/// while it is still alive: a streamed snapshot is fully written
/// (mtime frozen) before the in-place overwrite it protects even
/// starts, and that overwrite — a huge COPY FILE from a slow
/// source — can legitimately run past the age threshold; stamp +
/// mtime alone would delete the live rollback snapshot mid-copy.
/// Anything else — fresh tmp files a concurrent writer may still
/// rename, this process's own, unrelated user files that merely
/// contain `.tmp.` — is left alone. Best-effort: unreadable
/// entries and failed removals are skipped, and a directory
/// with more than [`MAX_ORPHAN_SWEEP_ENTRIES`] entries is
/// skipped whole rather than collected and scanned without
/// bound on this synchronous startup/save path. Returns how
/// many files were removed.
///
/// Note what the sweep deliberately does NOT do: restore a `.snap`
/// orphan over its destination. The suffix proves the orphan holds
/// the destination's OLD content, but nothing in the name, stamp or
/// mtimes proves the destination's current state — it may be torn
/// by the crashed write, may hold that write's completed new
/// content (crash after the final sync, before the snapshot was
/// removed), or may hold a later edit by the user or another app.
/// Restoring would roll back the latter two. Safe auto-restore
/// needs a durable journal (old/new lengths + hashes recorded
/// before the destination is touched) plus a way to tell a torn
/// splice from a later edit, or a user decision; until then the
/// snapshot is a manual-salvage copy whose window closes when this
/// sweep reclaims it. Orphans in arbitrary user directories whose
/// destination is never written again are likewise undiscoverable
/// without scanning directories this app has no business scanning;
/// the triggers are the config dir at startup and the destination
/// being written again (reading it must not sweep: that is exactly
/// when a torn destination's salvage copy matters most).
pub fn sweep_orphan_tmp_files(dir: &Path, now_nanos: u128) -> usize {
    sweep_orphan_tmp_files_filtered(dir, None, now_nanos, &pid_is_alive)
}

/// [`sweep_orphan_tmp_files`] narrowed to orphans of one destination
/// file: only `<file-name>.tmp.<pid>.<counter-hex>.<nanos>` (and
/// `.snap.…`) siblings of `path` are candidates, plus the short
/// staging variant carrying this destination's name hash (see
/// [`SHORT_STAGING_PREFIX`]) — a near-limit destination's orphans
/// are still recognisably its own, and another destination's
/// short staging orphan (different hash) is left alone. The
/// legacy plain `.omr-save.tmp.…` base (see
/// [`LEGACY_SHORT_STAGING_BASE`]) is recognised too: it names no
/// destination, but it is unambiguously this app's staging shape
/// and no other sweep ever scans the directory. This is
/// the form safe to run in arbitrary user directories (macro save, COPY FILE
/// destination, compile output), where sweeping every stale
/// tmp-shaped name would reach files this save has no business
/// touching; orphans of the very file being written again are
/// unambiguously this app's.
pub fn sweep_orphan_tmp_files_for(path: &Path, now_nanos: u128) -> usize {
    // The base stays an `OsStr`: a destination whose name is not
    // UTF-8 still has orphans to reclaim (its own long/short
    // staging shapes and the legacy plain shape), and gating on
    // `to_str()` here leaked every one of them forever.
    let (Some(dir), Some(base)) = (path.parent(), path.file_name()) else {
        return 0;
    };
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    sweep_orphan_tmp_files_filtered(dir, Some(base), now_nanos, &pid_is_alive)
}

/// [`sweep_orphan_tmp_files_filtered`] with the writer-liveness
/// probe injected, so tests do not depend on which pids happen to
/// exist on the test machine.
fn sweep_orphan_tmp_files_filtered(
    dir: &Path,
    only_base: Option<&OsStr>,
    now_nanos: u128,
    pid_alive: &dyn Fn(u32) -> bool,
) -> usize {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    // Bounded collection (see [`MAX_ORPHAN_SWEEP_ENTRIES`]):
    // count raw iterator items, errors included, and stop one
    // past the cap instead of draining a stuffed directory, so
    // neither the retained entries nor the scan itself can grow
    // without bound. Over the cap the sweep is skipped whole.
    let mut collected = Vec::new();
    for (seen, entry) in entries.enumerate() {
        if seen >= MAX_ORPHAN_SWEEP_ENTRIES {
            return 0;
        }
        if let Ok(entry) = entry {
            collected.push(entry);
        }
    }
    let entries = collected;
    // A tmp-shaped file a symlink in this directory names as
    // its target is live content under that link (a store
    // symlinked onto a tmp-shaped name), not a crash orphan:
    // deleting it would destroy the only copy out from under
    // the link. Keeping it costs only litter.
    let symlink_targets: std::collections::HashSet<PathBuf> = entries
        .iter()
        .filter(|entry| entry.file_type().is_ok_and(|t| t.is_symlink()))
        .filter_map(|entry| resolve_symlink_target(&entry.path()).ok())
        .map(|target| snapshot_key(&target))
        .collect();
    let own_pid = std::process::id();
    // The short staging base this destination's orphans carry
    // when its name left no room for the long sibling shape,
    // and the destination name itself in sweep units (see
    // [`name_units`]) so a non-UTF-8 destination matches its
    // own long-shape orphans exactly. `only_units` is
    // `Some(None)` for a name the platform encoding cannot
    // represent as units: it then matches no long shape, while
    // the ASCII short/legacy shapes below still can.
    let only_short = only_base.map(short_staging_base_for_name);
    let only_units = only_base.map(name_units);
    let ascii_units = |text: &str| -> Vec<u32> { text.bytes().map(u32::from).collect() };
    let legacy_units = ascii_units(LEGACY_SHORT_STAGING_BASE);
    let only_short_units = only_short.as_deref().map(ascii_units);
    let dot = u32::from(b'.');
    let mut removed = 0;
    for entry in &entries {
        let name = entry.file_name();
        let Some(name) = name_units(&name) else {
            continue;
        };
        // Split from the right:
        // <base>.tmp.<pid>.<counter>.<nanos> (new content awaiting
        // rename) or <base>.snap.<pid>.<counter>.<nanos> (old
        // content snapshotted before an in-place overwrite).
        // The last three dots separate the stamps; everything
        // before them is the base, dots and non-UTF-8 units in
        // the destination name included.
        let mut dots = name
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, unit)| **unit == dot)
            .map(|(index, _)| index);
        let (Some(nanos_dot), Some(counter_dot), Some(pid_dot)) =
            (dots.next(), dots.next(), dots.next())
        else {
            continue;
        };
        let base = &name[..pid_dot];
        let pid = &name[pid_dot + 1..counter_dot];
        let counter = &name[counter_dot + 1..nanos_dot];
        let nanos = &name[nanos_dot + 1..];
        let strip_ascii_suffix = |suffix: &str| -> Option<&[u32]> {
            let suffix = ascii_units(suffix);
            base.strip_suffix(suffix.as_slice())
        };
        let (dest, is_tmp) = match strip_ascii_suffix(".tmp") {
            Some(dest) => (dest, true),
            None => match strip_ascii_suffix(".snap") {
                Some(dest) => (dest, false),
                None => continue,
            },
        };
        if dest.is_empty() {
            continue;
        }
        if only_base.is_some() {
            // The legacy plain short staging base names no
            // destination (see [`LEGACY_SHORT_STAGING_BASE`]);
            // only its `.tmp` shape was ever minted, and the
            // dead-pid/age/mtime guards below still decide.
            let legacy = is_tmp && dest == legacy_units.as_slice();
            let own_long = only_units
                .as_ref()
                .is_some_and(|units| units.as_deref() == Some(dest));
            let own_short = only_short_units.as_deref() == Some(dest);
            if !own_long && !own_short && !legacy {
                continue;
            }
        }
        let (Some(pid), Some(nanos)) = (
            parse_stamp_units::<u32>(pid),
            parse_stamp_units::<u128>(nanos),
        ) else {
            continue;
        };
        if counter.is_empty()
            || !counter
                .iter()
                .all(|unit| u8::try_from(*unit).is_ok_and(|b| b.is_ascii_hexdigit()))
        {
            continue;
        }
        // pid 0 is never a writer; a live pid may still be writing
        // (see the sweep doc comment — a streamed snapshot's mtime
        // freezes before the overwrite it protects starts).
        if pid == 0
            || pid == own_pid
            || pid_alive(pid)
            || now_nanos.saturating_sub(nanos) <= ORPHAN_TMP_MIN_AGE_NANOS
        {
            continue;
        }
        if !entry.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        if symlink_targets.contains(&snapshot_key(&entry.path())) {
            continue;
        }
        // A writer still streaming into its tmp keeps the mtime
        // fresh however old the name stamp is; an unreadable or
        // future mtime is not proof of orphanhood either.
        let mtime_stale = entry
            .metadata()
            .and_then(|md| md.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .is_some_and(|d| {
                now_nanos.saturating_sub(d.as_nanos()) > ORPHAN_TMP_MIN_AGE_NANOS
                    && d.as_nanos() <= now_nanos
            });
        if mtime_stale && fs::remove_file(entry.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Opportunistic same-target orphan sweep before an atomic write to
/// `path`, at most once per destination per process: a crash orphan
/// predates this process, so the first write to that file is the
/// one that can clean it up, and a macro COPY FILE loop or repeated
/// saves must not rescan a large user directory every time. Our own
/// failures remove their tmp inline, so nothing new orphans within
/// the process lifetime short of a kill.
fn sweep_orphan_tmp_for_once(path: &Path) {
    static SWEPT: Mutex<Option<std::collections::HashSet<PathBuf>>> = Mutex::new(None);
    {
        let mut swept = SWEPT.lock().unwrap_or_else(|e| e.into_inner());
        let swept = swept.get_or_insert_with(Default::default);
        if !swept.insert(path.to_path_buf()) {
            return;
        }
    }
    let now_nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    sweep_orphan_tmp_files_for(path, now_nanos);
}

/// Run the orphan-tmp sweep over the config dir once per process.
/// Called from the store loaders, which every entry point (recorder,
/// launcher, runner, CLI) reaches at startup; the `Once` keeps
/// repeated loads from rescanning the directory.
fn sweep_config_dir_orphans_once() {
    static SWEPT: std::sync::Once = std::sync::Once::new();
    SWEPT.call_once(|| {
        if let Some(dir) = config_dir() {
            let now_nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            sweep_orphan_tmp_files(&dir, now_nanos);
        }
    });
}

/// Whether a rename-denied [`atomic_replace`] may rewrite `path`
/// in place: it must be an existing regular file (never a symlink,
/// whose target an in-place write would clobber, and on unix
/// never a hard link, whose other names an in-place write would
/// rewrite where the rename would have swapped only this name)
/// and writable.
/// The caller tightens its mode to the replacement's before writing
/// (unix), so credential bytes never land in a group/world-readable
/// store the rename would have replaced owner-only.
fn rename_denied_in_place_ok(path: &Path) -> bool {
    let Ok(md) = fs::symlink_metadata(path) else {
        return false;
    };
    if !md.file_type().is_file() || md.permissions().readonly() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        md.nlink() == 1
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Free bytes available to this process on the filesystem holding
/// `path` (its parent directory), or `None` when the platform query
/// fails — callers treat unknown as "proceed", preserving the old
/// behaviour rather than failing saves on a stat error.
fn available_space(path: &Path) -> Option<u64> {
    let dir = match path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d,
        _ => Path::new("."),
    };
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let c_dir = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
        // SAFETY: statvfs writes into the zeroed struct; c_dir is a
        // valid NUL-terminated path for the call's duration.
        unsafe {
            let mut vfs: libc::statvfs = std::mem::zeroed();
            if libc::statvfs(c_dir.as_ptr(), &mut vfs) != 0 {
                return None;
            }
            Some((vfs.f_bavail as u64).saturating_mul(vfs.f_frsize as u64))
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        // kernel32 GetDiskFreeSpaceExW; the windows crate feature
        // for it is not enabled in this crate, so declare it like
        // the macOS ACL calls below.
        extern "system" {
            fn GetDiskFreeSpaceExW(
                directory: *const u16,
                free_available: *mut u64,
                total: *mut u64,
                total_free: *mut u64,
            ) -> i32;
        }
        let wide: Vec<u16> = dir.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut free_available: u64 = 0;
        // SAFETY: wide is NUL-terminated; the out-pointers are valid
        // for the call, the two we do not need are null.
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &mut free_available,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        (ok != 0).then_some(free_available)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = dir;
        None
    }
}

/// Refuse an in-place (truncating) fallback write BEFORE it destroys
/// the existing file when the filesystem plainly cannot hold the
/// growth: overwriting `old_len` bytes with `new_len` needs roughly
/// `new_len - old_len` additional free bytes, and discovering
/// ENOSPC halfway through leaves a torn file where the intact
/// original was. Unknown free space or unknown new length proceeds
/// (best-effort guard, not a reservation — another writer can still
/// fill the disk between the check and the write).
fn check_space_for_in_place(
    available: Option<u64>,
    old_len: u64,
    new_len: Option<u64>,
) -> io::Result<()> {
    let (Some(available), Some(new_len)) = (available, new_len) else {
        return Ok(());
    };
    if new_len.saturating_sub(old_len) > available {
        return Err(io::Error::new(
            io::ErrorKind::StorageFull,
            "not enough free space to rewrite the file in place; the existing file was left unchanged",
        ));
    }
    Ok(())
}

/// [`check_space_for_in_place`] against the live filesystem.
fn ensure_space_for_in_place(path: &Path, old_len: u64, new_len: Option<u64>) -> io::Result<()> {
    check_space_for_in_place(available_space(path), old_len, new_len)
}

/// Largest existing file the in-place writers snapshot into memory
/// for error rollback (see [`write_bytes_in_place`]). Settings,
/// macros and the other stores are far below this. A destination
/// above it (a large COPY FILE target) streams its snapshot to a
/// `.snap` sibling file instead when the directory allows creating one
/// and the free space covers snapshot plus growth; only when that
/// is impossible too (read-only directory, rename denied at create
/// time, near-full disk) does it rely on the space preflight plus
/// the growth-first write order alone.
const IN_PLACE_BACKUP_CAP: u64 = 32 * 1024 * 1024;

/// Snapshot of a destination's old content, held while an in-place
/// overwrite runs so a mid-write failure can roll back. The file
/// variant's sibling is removed on drop — after a successful
/// overwrite and after a rollback alike — and its name follows a
/// `.snap.<pid>.<counter>.<nanos>` scheme distinct from the atomic
/// writers' `.tmp.…` new-content siblings, so a crash-stranded
/// orphan is identifiable as the OLD content (manual salvage, and
/// a prerequisite for any future journal-based auto-restore; see
/// [`sweep_orphan_tmp_files`] for why restoring it automatically
/// is not safe today) while still being reclaimed by the orphan
/// sweep. Snapshots stranded by older builds used the `.tmp.…`
/// scheme and are indistinguishable from partial new content —
/// another reason no loader may guess-restore an orphan.
enum InPlaceBackup {
    Memory(Vec<u8>),
    File { tmp: PathBuf, file: fs::File },
}

impl Drop for InPlaceBackup {
    fn drop(&mut self) {
        if let InPlaceBackup::File { tmp, .. } = self {
            // Sync the directory after removal so a power loss does
            // not resurrect a snapshot of superseded (possibly
            // credential) content as an orphan.
            if fs::remove_file(&*tmp).is_ok() {
                sync_parent_dir(tmp);
            }
        }
    }
}

/// Best-effort snapshot of the current content of `path` for
/// rollback: in memory up to `cap`, streamed to a `.snap` sibling file
/// above it. `None` when the file is empty, unreadable (a
/// write-only destination must still be writable in place, as a
/// truncating writer would), changed size while being read (the
/// snapshot would not be a faithful copy of either version), or —
/// for the streamed form — the directory refuses the `.snap` sibling
/// or the known free space cannot hold the snapshot on top of the
/// `growth` bytes the overwrite itself still needs. Taking the
/// snapshot never touches the destination, so every failure here
/// just degrades to the no-snapshot behaviour.
fn take_in_place_backup(path: &Path, old_len: u64, growth: u64, cap: u64) -> Option<InPlaceBackup> {
    if old_len == 0 {
        return None;
    }
    if old_len <= cap {
        if let Some(bytes) = read_in_place_backup(path, old_len) {
            return Some(InPlaceBackup::Memory(bytes));
        }
    }
    stream_in_place_backup(path, old_len, growth)
}

/// Open `path` as an in-place snapshot source: only a regular
/// file qualifies. The destination can be replaced between the
/// stat that produced `old_len` and the snapshot (a sync tool, a
/// stray cleanup), and opening the replacement blindly would
/// block forever on a swapped-in FIFO/device (or a symlink to
/// one). On unix the open is non-blocking so even a swap landing
/// between any metadata check and the open cannot park it; the
/// opened fd is then judged regular before any byte is read.
/// A symlink to a regular file still qualifies, as before —
/// the in-place writers write through it. Anything else is
/// `None`, degrading to the no-snapshot behaviour.
fn open_in_place_backup_source(path: &Path) -> Option<fs::File> {
    open_regular_file(path, false).ok()
}

/// Open `path` (for reading, or for in-place writing) only if it
/// is a regular file. The path can be replaced between any stat
/// that judged it and this open (a sync tool, a stray cleanup),
/// and opening the replacement blindly would block forever on a
/// swapped-in FIFO (or a symlink to one) \u2014 a COPY FILE source
/// parked the playback worker in `open`, beyond the stop flag's
/// reach, and a device like `/dev/zero` streamed without end.
/// On unix the open is non-blocking so even a swap landing
/// between a metadata check and the open cannot park it; the
/// opened fd is then judged regular before any byte moves. A
/// symlink to a regular file still qualifies, as before \u2014 the
/// in-place writers write through it. `O_NONBLOCK` has no effect
/// on regular-file IO, so the returned handle behaves normally.
fn open_regular_file(path: &Path, write: bool) -> io::Result<fs::File> {
    let mut opts = fs::OpenOptions::new();
    if write {
        opts.write(true);
    } else {
        opts.read(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NONBLOCK);
    }
    let file = match opts.open(path) {
        Ok(file) => file,
        Err(e) => {
            // A FIFO opened for writing fails ENXIO before the fd
            // judge below can run; report the same refusal as a
            // non-regular fd instead of the raw OS error.
            if fs::metadata(path).is_ok_and(|md| !md.is_file()) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("{} is not a regular file", path.display()),
                ));
            }
            return Err(e);
        }
    };
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a regular file", path.display()),
        ));
    }
    Ok(file)
}

fn read_in_place_backup(path: &Path, old_len: u64) -> Option<Vec<u8>> {
    let file = open_in_place_backup_source(path)?;
    // Bounded to one byte past the statted length: a destination
    // grown (or still growing) since the stat must not be loaded
    // whole just to be discarded for a length mismatch. The
    // extra byte is what distinguishes "exactly `old_len`" from
    // "`old_len` plus a tail"; a shrunk file reads short. Either
    // mismatch is not a faithful copy, so no snapshot.
    let mut buf = Vec::new();
    buf.try_reserve_exact(usize::try_from(old_len).ok()?).ok()?;
    file.take(old_len.saturating_add(1))
        .read_to_end(&mut buf)
        .ok()?;
    (buf.len() as u64 == old_len).then_some(buf)
}

/// [`take_in_place_backup`]'s streamed form for destinations above
/// the memory cap. The `.snap` sibling (see [`InPlaceBackup`]) is
/// created exclusively with the destination's own mode (unix) so
/// the snapshot never exposes the old content more widely than the
/// destination itself does — the JSON-store callers have already
/// tightened that to owner-only.
fn stream_in_place_backup(path: &Path, old_len: u64, growth: u64) -> Option<InPlaceBackup> {
    // Same swapped-in FIFO/device guard as the in-memory form:
    // this fallback re-opens the path, so it must not block on
    // (or stream from) a non-regular replacement either.
    let mut source = open_in_place_backup_source(path)?;
    if source.metadata().map(|md| md.len()).ok()? != old_len {
        return None;
    }
    // The snapshot must not eat the space the growth tail needs:
    // filling the disk with the backup would manufacture exactly
    // the mid-write ENOSPC the rollback exists for.
    if let Some(available) = available_space(path) {
        if available < old_len.saturating_add(growth) {
            return None;
        }
    }
    // A near-limit destination name stages the snapshot under the
    // short name instead of losing the rollback copy entirely
    // (see [`create_atomic_tmp`]).
    let (tmp, mut file) = create_atomic_tmp(path, "snap", &mut |tmp| {
        let mut opts = fs::OpenOptions::new();
        opts.write(true).read(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            let mode = fs::metadata(path)
                .map(|md| md.permissions().mode() & 0o7777)
                .unwrap_or(0o600);
            opts.mode(mode);
        }
        opts.open(tmp)
    })
    .ok()?;
    let copied = io::copy(&mut Read::by_ref(&mut source).take(old_len), &mut file).ok();
    let faithful =
        copied == Some(old_len) && source.metadata().map(|md| md.len()).ok() == Some(old_len);
    if !faithful {
        drop(file);
        let _ = fs::remove_file(&tmp);
        return None;
    }
    // Durable before the destination is touched, so the snapshot
    // survives the crash-mid-write case as a salvage copy; a sync
    // failure still leaves it usable for in-process rollback.
    let _ = file.sync_all();
    sync_parent_dir(&tmp);
    Some(InPlaceBackup::File { tmp, file })
}

/// Undo a failed in-place overwrite as far as possible: rewrite the
/// snapshot (when one was taken) and restore the original length.
/// With no snapshot this only truncates growth back off, which is
/// enough when the failure happened while writing the growth tail
/// and the old prefix was never touched. Best-effort throughout —
/// the caller returns the original error either way.
fn rollback_in_place(file: &mut fs::File, backup: Option<&mut InPlaceBackup>, old_len: u64) {
    let had_backup = backup.is_some();
    if let Some(backup) = backup {
        let _ = file.seek(SeekFrom::Start(0));
        match backup {
            InPlaceBackup::Memory(bytes) => {
                let _ = file.write_all(bytes);
            }
            InPlaceBackup::File { file: snapshot, .. } => {
                let _ = snapshot.seek(SeekFrom::Start(0));
                let _ = io::copy(&mut Read::by_ref(snapshot).take(old_len), file);
            }
        }
    }
    let current_len = file.metadata().map(|md| md.len()).unwrap_or(old_len);
    if had_backup || current_len > old_len {
        let _ = file.set_len(old_len);
    }
    let _ = file.sync_all();
}

/// Overwrite `path` in place with `bytes` without truncating first.
/// Truncate-then-write (the old `fs::write` fallback) frees the old
/// blocks and reallocates, so ENOSPC could strike even when the
/// new content is smaller; overwriting reuses the existing
/// allocation, and the space preflight covers the growth case.
/// Permissions/inode/xattrs are preserved by construction.
///
/// The preflight is only a check, not a reservation: another writer
/// can fill the disk (or a quota, or copy-on-write/sparse-hole
/// allocation) between it and the write, so a mid-write ENOSPC used
/// to leave a torn mix of new prefix and old tail where the intact
/// original was. Two cheap guards narrow that window:
///
/// - growth is written FIRST, past the old end, and synced before
///   the old prefix is touched — if the new blocks cannot be had,
///   the write fails with the old content still whole and the
///   partial tail is truncated back off;
/// - the old content is snapshotted first (in memory up to
///   [`IN_PLACE_BACKUP_CAP`], streamed to a `.snap` sibling file above
///   it when the directory and free space allow), and any later
///   failure rewrites it before returning the error. The restore
///   writes within the allocation the file already holds, so it
///   can succeed on the full disk that defeated the growth.
///
/// Durability of a reported success: the growth tail, the prefix
/// overwrite and the final length are each `sync_all`-ed before
/// `Ok` returns, so a power loss after success cannot resurrect
/// the old content or an empty file. The parent directory is not
/// synced — the directory entry and inode never change here, so
/// there is no entry to make durable (unlike the rename path).
///
/// Residual, documented tradeoff: a crash or power loss mid-write
/// (no chance to roll back; a streamed `.snap` snapshot may survive
/// as a manual-salvage copy until the orphan sweep, but nothing
/// restores it automatically — see [`sweep_orphan_tmp_files`] for
/// why that cannot be done safely from the orphan alone), a
/// destination no snapshot could be taken of (unreadable, or above
/// the memory cap in a read-only
/// directory / without room for the snapshot), and a rollback that
/// itself fails can still leave the file torn — only the
/// tmp+rename path, unavailable exactly in the read-only-directory
/// / rename-denied / hard-link cases that land here, is
/// crash-atomic.
fn write_bytes_in_place(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_bytes_in_place_with(path, bytes, &mut |file, chunk| file.write_all(chunk))
}

/// [`write_bytes_in_place`] with the chunk writer injected, so
/// tests can fail a write halfway (ENOSPC mid-overwrite) without a
/// full disk.
fn write_bytes_in_place_with(
    path: &Path,
    bytes: &[u8],
    write_chunk: &mut dyn FnMut(&mut fs::File, &[u8]) -> io::Result<()>,
) -> io::Result<()> {
    write_bytes_in_place_with_cap(path, bytes, write_chunk, IN_PLACE_BACKUP_CAP)
}

/// [`write_bytes_in_place_with`] with the in-memory snapshot cap
/// injected, so tests can force the streamed-snapshot path without
/// a 32 MiB fixture.
fn write_bytes_in_place_with_cap(
    path: &Path,
    bytes: &[u8],
    write_chunk: &mut dyn FnMut(&mut fs::File, &[u8]) -> io::Result<()>,
    backup_cap: u64,
) -> io::Result<()> {
    let old_len = fs::metadata(path).map(|md| md.len()).unwrap_or(0);
    ensure_space_for_in_place(path, old_len, Some(bytes.len() as u64))?;
    let mut file = open_regular_file(path, true)?;
    let old_len = file.metadata().map(|md| md.len()).unwrap_or(old_len);
    let new_len = bytes.len() as u64;
    let mut backup =
        take_in_place_backup(path, old_len, new_len.saturating_sub(old_len), backup_cap);
    let prefix = if new_len > old_len {
        // Growth tail first (see the doc comment): on failure the
        // old prefix is untouched, so truncating the partial tail
        // restores the file exactly — no snapshot needed.
        let tail = &bytes[old_len as usize..];
        let grown = file
            .seek(SeekFrom::Start(old_len))
            .and_then(|_| write_chunk(&mut file, tail))
            .and_then(|()| file.sync_all());
        if let Err(e) = grown {
            rollback_in_place(&mut file, None, old_len);
            return Err(e);
        }
        &bytes[..old_len as usize]
    } else {
        bytes
    };
    // Sync before the final set_len so a shrink's freed tail is
    // still there to roll back onto if the write itself fails.
    let written = file
        .seek(SeekFrom::Start(0))
        .and_then(|_| write_chunk(&mut file, prefix))
        .and_then(|()| file.sync_all())
        .and_then(|()| file.set_len(new_len))
        .and_then(|()| file.sync_all());
    if let Err(e) = written {
        rollback_in_place(&mut file, backup.as_mut(), old_len);
        return Err(e);
    }
    Ok(())
}

/// Copy the `[start, end)` region of `source` onto the same offsets
/// of `file`, returning the bytes actually copied (fewer when the
/// source shrank after its length was measured).
#[cfg(test)]
fn copy_file_region(
    source: &mut fs::File,
    file: &mut fs::File,
    start: u64,
    end: u64,
) -> io::Result<u64> {
    source.seek(SeekFrom::Start(start))?;
    file.seek(SeekFrom::Start(start))?;
    io::copy(&mut Read::by_ref(source).take(end - start), file)
}

/// Stream `source` into `file` in bounded chunks, polling
/// `is_stopped` between chunks: a multi-GB COPY FILE (or one on a
/// slow network mount) used to run to completion — overwriting the
/// destination — long after the user pressed stop, because a
/// single `io::copy` never re-checks anything. On stop, sets
/// `aborted` and fails with `Interrupted`, so the caller's normal
/// failure path (tmp removal / snapshot rollback) leaves the old
/// destination intact and the copy is never reported as done. A
/// single chunk's read/write can still block on a hung mount;
/// that is the filesystem's bound, not ours to invent.
fn copy_stream_stoppable(
    source: &mut impl Read,
    file: &mut impl Write,
    is_stopped: &dyn Fn() -> bool,
    aborted: &AtomicBool,
) -> io::Result<u64> {
    let mut buf = vec![0u8; 256 * 1024];
    let mut total = 0u64;
    loop {
        if is_stopped() {
            aborted.store(true, Ordering::SeqCst);
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "copy aborted: playback stopped",
            ));
        }
        let n = source.read(&mut buf)?;
        if n == 0 {
            return Ok(total);
        }
        file.write_all(&buf[..n])?;
        total += n as u64;
    }
}

/// Region copy polling the playback stop flag between chunks —
/// see [`copy_stream_stoppable`].
fn copy_file_region_stoppable(
    source: &mut fs::File,
    file: &mut fs::File,
    start: u64,
    end: u64,
    is_stopped: &dyn Fn() -> bool,
    aborted: &AtomicBool,
) -> io::Result<u64> {
    source.seek(SeekFrom::Start(start))?;
    file.seek(SeekFrom::Start(start))?;
    copy_stream_stoppable(
        &mut Read::by_ref(source).take(end - start),
        file,
        is_stopped,
        aborted,
    )
}

/// [`write_bytes_in_place`] streaming from `from` (COPY FILE's
/// in-place fallback), with the same growth-first order and
/// snapshot rollback: a source that dies mid-copy or an ENOSPC the
/// preflight could not foresee restores the old destination instead
/// of leaving a torn prefix. Unlike `fs::copy` this does NOT stamp
/// the source's permissions onto the destination — a private 0600
/// destination must not widen to the source's 0644 just because the
/// tmp+rename path was unavailable.
#[cfg(test)]
fn copy_in_place(from: &Path, to: &Path, new_len: Option<u64>) -> io::Result<()> {
    copy_in_place_with(from, to, new_len, &mut copy_file_region)
}

/// In-place copy polling the playback stop flag between
/// chunks; a stop aborts through the same snapshot rollback as a
/// mid-copy IO failure, so the old destination is restored whole
/// instead of left as a torn prefix the macro then runs against.
fn copy_in_place_stoppable(
    from: &Path,
    to: &Path,
    new_len: Option<u64>,
    is_stopped: &dyn Fn() -> bool,
    aborted: &AtomicBool,
) -> io::Result<()> {
    copy_in_place_with_cap_stoppable(
        from,
        to,
        new_len,
        &mut |source, file, start, end| {
            copy_file_region_stoppable(source, file, start, end, is_stopped, aborted)
        },
        IN_PLACE_BACKUP_CAP,
        Some((is_stopped, aborted)),
    )
}

/// [`copy_in_place`] with the region copier injected, so tests can
/// fail a copy halfway (ENOSPC / dying source) without a full disk.
#[cfg(test)]
fn copy_in_place_with(
    from: &Path,
    to: &Path,
    new_len: Option<u64>,
    copy_region: &mut dyn FnMut(&mut fs::File, &mut fs::File, u64, u64) -> io::Result<u64>,
) -> io::Result<()> {
    copy_in_place_with_cap(from, to, new_len, copy_region, IN_PLACE_BACKUP_CAP)
}

/// [`copy_in_place_with`] with the in-memory snapshot cap injected,
/// like [`write_bytes_in_place_with_cap`].
#[cfg(test)]
fn copy_in_place_with_cap(
    from: &Path,
    to: &Path,
    new_len: Option<u64>,
    copy_region: &mut dyn FnMut(&mut fs::File, &mut fs::File, u64, u64) -> io::Result<u64>,
    backup_cap: u64,
) -> io::Result<()> {
    copy_in_place_with_cap_stoppable(from, to, new_len, copy_region, backup_cap, None)
}

/// [`copy_in_place_with_cap`] with the playback stop flag for the
/// streaming branches that bypass `copy_region` (unknown-length
/// source, source that grew after measuring).
fn copy_in_place_with_cap_stoppable(
    from: &Path,
    to: &Path,
    new_len: Option<u64>,
    copy_region: &mut dyn FnMut(&mut fs::File, &mut fs::File, u64, u64) -> io::Result<u64>,
    backup_cap: u64,
    stop: Option<(&dyn Fn() -> bool, &AtomicBool)>,
) -> io::Result<()> {
    // Open the source before touching the destination: a missing or
    // unreadable source must leave the destination whole.
    let mut source = open_regular_file(from, false)?;
    let source_len = source
        .metadata()
        .ok()
        .filter(|md| md.is_file())
        .map(|md| md.len())
        .or(new_len);
    let old_len = fs::metadata(to).map(|md| md.len()).unwrap_or(0);
    ensure_space_for_in_place(to, old_len, source_len)?;
    let mut file = open_regular_file(to, true)?;
    let old_len = file.metadata().map(|md| md.len()).unwrap_or(old_len);
    let growth = source_len
        .map(|len| len.saturating_sub(old_len))
        .unwrap_or(0);
    let mut backup = take_in_place_backup(to, old_len, growth, backup_cap);
    let Some(source_len) = source_len else {
        // Unknown length (non-regular source): plain streaming copy,
        // still snapshot-rolled-back on failure.
        let copied = file
            .seek(SeekFrom::Start(0))
            .and_then(|_| match stop {
                Some((is_stopped, aborted)) => {
                    copy_stream_stoppable(&mut source, &mut file, is_stopped, aborted)
                }
                None => io::copy(&mut source, &mut file),
            })
            .and_then(|copied| file.set_len(copied).map(|()| copied))
            .and_then(|_| file.sync_all());
        if let Err(e) = copied {
            rollback_in_place(&mut file, backup.as_mut(), old_len);
            return Err(e);
        }
        // Final-phase stop (see the known-length branch below).
        if let Some((is_stopped, aborted)) = stop {
            if is_stopped() && (backup.is_some() || old_len == 0) {
                aborted.store(true, Ordering::SeqCst);
                rollback_in_place(&mut file, backup.as_mut(), old_len);
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "copy aborted: playback stopped",
                ));
            }
        }
        return Ok(());
    };
    let prefix_len = old_len.min(source_len);
    // Growth tail first, exactly like write_bytes_in_place.
    let mut tail_copied = 0;
    if source_len > old_len {
        let grown = copy_region(&mut source, &mut file, old_len, source_len)
            .and_then(|copied| file.sync_all().map(|()| copied));
        match grown {
            Ok(copied) => tail_copied = copied,
            Err(e) => {
                rollback_in_place(&mut file, None, old_len);
                return Err(e);
            }
        }
    }
    let written = (|| -> io::Result<()> {
        let prefix_copied = copy_region(&mut source, &mut file, 0, prefix_len)?;
        file.sync_all()?;
        // A source that grew after its length was measured: append
        // the extra, like the streaming io::copy this replaces.
        // Skipped when a region came up short (source shrank) — the
        // measured length no longer describes the source.
        let mut extra_copied = 0;
        if prefix_copied == prefix_len && tail_copied == source_len - prefix_len {
            source.seek(SeekFrom::Start(source_len))?;
            file.seek(SeekFrom::Start(source_len))?;
            extra_copied = match stop {
                Some((is_stopped, aborted)) => {
                    copy_stream_stoppable(&mut source, &mut file, is_stopped, aborted)?
                }
                None => io::copy(&mut source, &mut file)?,
            };
        }
        let total = if prefix_copied < prefix_len {
            prefix_copied
        } else {
            prefix_len + tail_copied + extra_copied
        };
        file.set_len(total)?;
        file.sync_all()
    })();
    if let Err(e) = written {
        rollback_in_place(&mut file, backup.as_mut(), old_len);
        return Err(e);
    }
    // Final-phase stop: the stream polls end at EOF, so a stop
    // landing during the final set_len/sync_all above used to
    // count as a completed copy. The in-place path has no rename
    // commit point, so check once more before reporting success
    // and roll back through the snapshot. Without a snapshot (and
    // a non-empty old file) there is nothing faithful to roll
    // back TO — the new content has fully landed, so that case
    // is already past its commit point and stays a completion,
    // exactly like a stop landing after the rename on the
    // tmp+rename path.
    if let Some((is_stopped, aborted)) = stop {
        if is_stopped() && (backup.is_some() || old_len == 0) {
            aborted.store(true, Ordering::SeqCst);
            rollback_in_place(&mut file, backup.as_mut(), old_len);
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "copy aborted: playback stopped",
            ));
        }
    }
    Ok(())
}

/// Whether an existing file is owned by a user other than this
/// process's effective uid (unix). Such a file must never be
/// rename-replaced from a writable directory: the replacement
/// would be ours (at the JSON stores' owner-only mode, locking the
/// owner out of their own file entirely), and the save would even
/// succeed where the file was not writable by us at all. The
/// store writer below rewrites it in place instead, preserving
/// inode, owner, mode and attributes; a file we cannot write then
/// errors from the in-place open, like a truncating writer. The
/// backup-slot writer ([`atomic_replace`]) refuses it outright —
/// its callers pick a slot of our own instead.
#[cfg(unix)]
fn is_other_owned(md: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: geteuid has no preconditions.
    md.uid() != unsafe { libc::geteuid() }
}

/// Whether two metadata snapshots describe the same directory
/// entry: same kind, and on unix same device/inode/owner. Mode
/// and link count are deliberately not identity — a chmod
/// mid-save changes neither what the entry is nor (for the
/// owner-only stores) what mode the replacement lands with.
fn entry_identity_unchanged(before: &fs::Metadata, now: &fs::Metadata) -> bool {
    if before.file_type() != now.file_type() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        before.dev() == now.dev() && before.ino() == now.ino() && before.uid() == now.uid()
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Refuse to commit over a destination entry that changed
/// after it was judged: replaced, deleted, appearing where
/// none was, or — for a singly-linked regular file — gaining
/// a hard link the rename would strand on the old bytes. The
/// entry-level half of the destination pin; callers whose
/// addressed path differs from the landing entry (a symlinked
/// store, a backup slot) pin that spelling separately (see
/// [`ensure_destination_unchanged`]). Identity is unix
/// dev/ino/owner; off unix presence and kind still apply.
fn ensure_entry_unchanged(path: &Path, existing: &Option<fs::Metadata>) -> io::Result<()> {
    let changed = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "{} changed while saving — save again to overwrite the current file",
                path.display()
            ),
        )
    };
    let current = fs::symlink_metadata(path).ok();
    match (existing, &current) {
        (None, None) => Ok(()),
        (Some(before), Some(now)) if entry_identity_unchanged(before, now) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if before.is_file() && before.nlink() == 1 && now.nlink() > 1 {
                    return Err(changed());
                }
            }
            Ok(())
        }
        _ => Err(changed()),
    }
}

/// Replace `path` itself (never following a symlink AT `path`) with
/// `bytes` via a UNIQUE sibling tmp file + rename — a crash
/// mid-write leaves the previous file intact instead of a torn one.
/// The tmp name is unique per writer (pid + counter + nanos): a
/// fixed `<name>.tmp` sibling lets two concurrent writers
/// interleave tmp content. `create_new` so a (theoretical) tmp-name
/// collision errors rather than silently truncating another
/// writer's tmp file; `mode` (unix) applies at that creation and
/// is re-applied after the attribute copy, so a copied POSIX ACL
/// mask cannot widen the replacement past it.
///
/// An entry owned by another user (unix) is refused outright,
/// whatever its kind: rename-replacing their regular file would
/// destroy it, rename-replacing their symlink or hard link would
/// steal the name (the inode surviving under another link does
/// not make the path ours), and rewriting any of them in place
/// would destroy their content — following a planted `.bak`
/// symlink in place would clobber its target, and rewriting a
/// hard-linked `.bak` in place would rewrite the other link.
/// Callers that must land bytes regardless pick a name of their
/// own first (the backup slots in [`preserve_store_backup_bytes`];
/// [`write_json_atomic`] handles an other-owned store itself and
/// never reaches here with one). Our own symlink/hard link keeps
/// the rename, which replaces the link/name itself and leaves
/// the target / other link untouched. An entry replaced,
/// deleted or appearing while the tmp is staged — or gaining
/// a hard link the rename would strand — refuses at the
/// commit points instead of being clobbered (see
/// [`ensure_entry_unchanged`]).
fn atomic_replace(path: &Path, bytes: &[u8], mode: u32, preserve_attrs: bool) -> io::Result<()> {
    atomic_replace_guarded(path, bytes, mode, preserve_attrs, &|| Ok(()), &mut || {})
}

/// [`atomic_replace`] with a caller guard re-checked at the
/// commit points (before the rename and before the
/// rename-denied in-place fallback) and a mid-write hook
/// injected for tests: the hook runs after the tmp is staged
/// and synced, immediately before the commit verification, so
/// tests can swap the destination in the window a real
/// retarget/replace would use. Production callers pass a no-op
/// hook; the guard is how a caller whose destination identity
/// lives outside this function (the addressed store path, a
/// backup slot's live-store aliasing) pins it across the tmp
/// write.
fn atomic_replace_guarded(
    path: &Path,
    bytes: &[u8],
    mode: u32,
    preserve_attrs: bool,
    guard: &dyn Fn() -> io::Result<()>,
    mid_write_hook: &mut dyn FnMut(),
) -> io::Result<()> {
    atomic_replace_core(
        path,
        bytes,
        mode,
        preserve_attrs,
        guard,
        mid_write_hook,
        &mut |tmp, path| fs::rename(tmp, path),
    )
}

/// [`atomic_replace`] with the final rename injected for tests.
#[cfg(test)]
fn atomic_replace_with_rename(
    path: &Path,
    bytes: &[u8],
    mode: u32,
    preserve_attrs: bool,
    rename_tmp: &mut dyn FnMut(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    atomic_replace_core(
        path,
        bytes,
        mode,
        preserve_attrs,
        &|| Ok(()),
        &mut || {},
        rename_tmp,
    )
}

#[allow(clippy::too_many_arguments)]
fn atomic_replace_core(
    path: &Path,
    bytes: &[u8],
    mode: u32,
    preserve_attrs: bool,
    guard: &dyn Fn() -> io::Result<()>,
    mid_write_hook: &mut dyn FnMut(),
    rename_tmp: &mut dyn FnMut(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    // Pin the destination ENTRY as judged at entry: an entry
    // replaced, deleted or appearing while the tmp is staged —
    // or a hard link added to a singly-linked regular file,
    // which the rename would strand on the old bytes — refuses
    // at the commit points below instead of being clobbered by
    // a rename (or rewritten by the rename-denied fallback)
    // that was only ever judged against its predecessor. The
    // caller guard covers identity this function cannot see
    // (the addressed path's link/landing, a backup slot
    // becoming a live store's landing path).
    let existing_entry = fs::symlink_metadata(path).ok();
    let verify_commit = || -> io::Result<()> {
        guard()?;
        ensure_entry_unchanged(path, &existing_entry)
    };
    // Other-owned entry of any kind: refuse, never rename-replace
    // or rewrite it (see `atomic_replace`). `symlink_metadata` so
    // a symlink at `path` is judged by the LINK's owner: our own
    // link still takes the rename that replaces the link itself,
    // another user's link is left exactly as it is. This is also
    // the backstop for a backup slot that was ours when selected
    // and another user's by the time we write.
    #[cfg(unix)]
    {
        if let Ok(md) = fs::symlink_metadata(path) {
            if is_other_owned(&md) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "refusing to replace {}: owned by another user",
                        path.display()
                    ),
                ));
            }
        }
    }
    sweep_orphan_tmp_for_once(path);
    // A near-limit destination name stages under the short name
    // instead of failing the save (see [`create_atomic_tmp`]).
    let (tmp, mut file) = create_atomic_tmp(path, "tmp", &mut |tmp| {
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(mode);
        }
        #[cfg(not(unix))]
        let _ = mode;
        opts.open(tmp)
    })?;
    // The tmp's real location, pinned now: if a parent link is
    // retargeted mid-write the spelled tmp path resolves into a
    // different directory, so cleanup through the spelling would
    // orphan the staged tmp (and could remove a same-named file
    // elsewhere). Removal goes through the pinned directory,
    // like the macro save.
    let tmp_pinned = tmp
        .parent()
        .and_then(|dir| fs::canonicalize(dir).ok())
        .and_then(|dir| tmp.file_name().map(|name| dir.join(name)));
    let remove_tmp = || {
        let _ = fs::remove_file(tmp_pinned.as_deref().unwrap_or(&tmp));
    };
    if preserve_attrs {
        // Carry xattrs/ACL/ownership of the file being replaced
        // onto the tmp before content lands and before the rename,
        // so there is no window where the store exists without them.
        copy_file_attributes_best_effort(path, &tmp);
    }
    // Re-apply the intended mode after the attribute copy, before
    // content lands: copying a POSIX ACL sets the tmp's group bits
    // to the old file's ACL mask, so a store whose previous file
    // granted a named user read would otherwise land 0640 with
    // that grant effective on the new bytes, defeating the
    // owner-only creation mode (the hard-link and rename-denied
    // branches already tighten the mask to 0 the same way). This
    // also restores any bits umask stripped at creation, so the
    // replacement mode is exact. Best-effort like the attribute
    // copy: on a filesystem that refuses chmod the mode bits are
    // synthetic anyway, and failing the save would lose the
    // content over it. (A macOS ACL grant copied above is not
    // revoked by chmod; that remains a residual there.)
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = fs::set_permissions(&tmp, fs::Permissions::from_mode(mode)) {
            crate::err_line!(
                "warning: could not set mode {mode:o} on replacement for {}: {e}",
                path.display()
            );
        }
    }
    let write_result = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    // Any failure leaves an orphaned tmp file — remove it so repeated
    // failures can't accumulate litter in the config dir.
    if write_result.is_err() {
        remove_tmp();
        write_result?;
    }
    mid_write_hook();
    // Destination entry (or the caller's addressed path / slot
    // aliasing) changed while the tmp was staged: refuse with
    // the tmp removed and both the judged file and its
    // replacement untouched, instead of renaming over a file
    // nobody judged.
    if let Err(e) = verify_commit() {
        remove_tmp();
        return Err(e);
    }
    match rename_tmp(&tmp, path) {
        Ok(()) => {
            sync_parent_dir(path);
            Ok(())
        }
        Err(e)
            if e.kind() == io::ErrorKind::PermissionDenied && rename_denied_in_place_ok(path) =>
        {
            // Rename denied after the tmp landed (directory
            // permission changed mid-save, store locked on Windows)
            // but the existing store is a writable regular file:
            // rewrite it in place rather than failing the save.
            // Symlinks never fall back — an in-place write would
            // clobber the link target (planted `.bak` symlink).
            // Tighten to the replacement mode BEFORE overwriting so
            // a loose pre-existing store does not keep exposing the
            // new bytes. Space preflight first, while the tmp still
            // exists: if the growth cannot fit, fail with the old
            // store intact instead of tearing it on ENOSPC.
            // Same changed-destination refusal as the rename
            // commit: the fallback must not tighten or rewrite a
            // replacement that landed during the rename attempt.
            if let Err(e) = verify_commit() {
                remove_tmp();
                return Err(e);
            }
            let old_len = fs::metadata(path).map(|md| md.len()).unwrap_or(0);
            if let Err(e) = ensure_space_for_in_place(path, old_len, Some(bytes.len() as u64)) {
                remove_tmp();
                return Err(e);
            }
            remove_tmp();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
            }
            #[cfg(not(unix))]
            let _ = mode;
            write_bytes_in_place(path, bytes)
        }
        Err(e) => {
            remove_tmp();
            Err(e)
        }
    }
}

/// Whether [`write_json_atomic`] may overwrite an existing
/// regular file of `len` bytes whose readability was probed
/// (`None` when the size alone decides). Pure decision, split
/// out so the unreadable case is testable without a second uid
/// (and without root, whose reads ignore mode bits): only an
/// empty file, or a readable one within [`MAX_STORE_BYTES`],
/// may be overwritten — anything else holds bytes the load
/// never saw and the preserve step could not move aside.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExistingWriteDecision {
    Allow,
    RefuseUnreadable,
    RefuseOverCap,
}

fn existing_write_decision(len: u64, readable: Option<bool>) -> ExistingWriteDecision {
    if len == 0 {
        ExistingWriteDecision::Allow
    } else if len > MAX_STORE_BYTES {
        ExistingWriteDecision::RefuseOverCap
    } else if readable == Some(false) {
        ExistingWriteDecision::RefuseUnreadable
    } else {
        ExistingWriteDecision::Allow
    }
}

/// One-byte readability probe for [`write_json_atomic`]'s
/// refuse-to-overwrite-unloaded-bytes guard: permission denial
/// surfaces at open, and a read error on the first byte is the
/// same "nobody loaded this" signal. The caller judged the
/// destination regular from metadata moments earlier, but the
/// path can be swapped between that check and this open — a
/// sync tool or stray cleanup replacing it with a FIFO (or a
/// symlink to one) must read as "not readable" promptly, not
/// park the save (and the UI thread driving it) in a blocking
/// open. [`open_regular_file`] opens non-blocking on unix and
/// judges the opened fd regular before any byte is read, like
/// every other store read; `O_NONBLOCK` is inert on the regular
/// file judged above.
fn probe_existing_store_readable(path: &Path) -> bool {
    open_regular_file(path, false).is_ok_and(|mut f| {
        let mut byte = [0u8; 1];
        f.read(&mut byte).is_ok()
    })
}

/// Refuse a save that would overwrite a store original a
/// preserve step needed to back up but could not (see
/// [`UnpreservedStore`]). The preserve is retried first — the
/// user may have freed a backup slot since, or this write may
/// be the first since the failure — and only a still-failing
/// preserve refuses, with the original byte-for-byte intact.
/// A record whose bytes no longer match the file is stale (the
/// file was fixed, replaced or removed underneath us) and is
/// dropped; a file that has become unreadable, over-cap or
/// non-regular since the record is left to
/// [`write_json_atomic`]'s own guards, which refuse it with
/// their message. No record is not proof nothing needs
/// preserving — the record is per-process — so
/// [`write_json_atomic`] follows this with its own on-disk
/// check ([`preserve_existing_store_before_overwrite`]).
/// `Ok(true)` when the retry renamed the original aside (the
/// unreadable/over-cap case), so the writer's destination pin
/// can tell that legitimate disappearance from a mid-save
/// deletion; `Ok(false)` when nothing moved.
fn refuse_unpreserved_overwrite(path: &Path, effective: &Path) -> io::Result<bool> {
    let mut keys = store_identity_keys(path);
    keys.extend(store_identity_keys(effective));
    keys.sort();
    keys.dedup();
    let inode = store_inode(effective).or_else(|| store_inode(path));
    let entry = unpreserved_stores()
        .iter()
        .find(|e| unpreserved_matches(e, &keys, inode))
        .cloned();
    let Some(entry) = entry else {
        return Ok(false);
    };
    let preserved = match &entry.bytes {
        Some(bytes) => match read_store_bytes(effective) {
            Ok(current) if current == *bytes => {
                preserve_store_backup_bytes(&entry.slot_base, bytes, entry.reason, false)
            }
            Ok(_) => {
                // Different content now: the recorded bytes are
                // no longer what this save would destroy.
                clear_unpreserved_matching(&entry.keys, entry.inode);
                return Ok(false);
            }
            Err(_) => {
                if fs::metadata(effective).is_err() {
                    // Gone entirely: nothing left to protect.
                    clear_unpreserved_matching(&entry.keys, entry.inode);
                }
                // Unreadable/over-cap/non-regular now: the
                // writer's own guard refuses it below.
                return Ok(false);
            }
        },
        // Unreadable/over-cap at preserve time: retry the
        // rename-aside (a slot may have freed). It also
        // succeeds trivially when the file has since become
        // missing/empty, and leaves another user's file for
        // the refusal below.
        None => preserve_store_aside(&entry.slot_base, entry.reason, false),
    };
    if preserved {
        return Ok(entry.bytes.is_none());
    }
    // The failed retry re-recorded the failure; report its
    // freshest kind/detail.
    let (error_kind, error_detail) = unpreserved_stores()
        .iter()
        .find(|e| unpreserved_matches(e, &keys, inode))
        .map(|e| (e.error_kind, e.error_detail.clone()))
        .unwrap_or((entry.error_kind, entry.error_detail.clone()));
    Err(io::Error::new(
        error_kind,
        format!(
            "refusing to overwrite {}: the existing file {} and could not be \
             preserved to a backup slot ({error_detail}); it was left unchanged — \
             free or remove one of the backup slots ({} … {}) and save again",
            effective.display(),
            entry.reason,
            bak_candidate(&entry.slot_base, 0).display(),
            bak_candidate(&entry.slot_base, MAX_BAK_SLOTS - 1).display(),
        ),
    ))
}

/// The store shape a payload being written implies, when it
/// implies one: every JSON store save writes a top-level object
/// or array document, so the payload itself tells the writer
/// which shape the file on disk must have to be loadable. An
/// opaque payload (a portal restore token, a `"W,H"` size)
/// implies nothing — its predecessor is the same kind of opaque
/// bytes, legitimately replaced wholesale, and guessing a shape
/// for it would `.bak`-preserve (and, with slots blocked,
/// refuse) every routine rotation.
fn payload_store_shape(json: &str) -> Option<StoreShape> {
    match serde_json::from_str::<serde_json::Value>(json) {
        Ok(serde_json::Value::Object(_)) => Some(StoreShape::Object),
        Ok(serde_json::Value::Array(_)) => Some(StoreShape::Array),
        _ => None,
    }
}

/// A Recent save's shared canonicalisation deadline, threaded
/// into the writer so its preserve re-check judges the recent
/// store under the SAME deadline as the caller's preserve step
/// instead of opening a fresh budget — a fresh one re-probes
/// the next dead spelling behind the one the record just
/// registered as timed out, spending a second 500ms on one
/// file open (the shared-deadline record exists to cap exactly
/// that). A direct `write_json_atomic` to `recent.json` with no
/// context keeps the fresh budget: it is a standalone save, and
/// one budget is its bound.
struct RecentLossyContext<'a> {
    deadline: Instant,
    registry: &'a RecentCanonicalizeRegistry,
    canonicalize: &'a RecentCanonicalizer,
}

/// What the calling save knows about which store it is writing,
/// threaded into the writer's preserve re-check. `Recent`
/// carries the shared canonicalisation deadline above.
/// `Settings` and `License` are the store identity itself: a
/// merged license payload (the `Email`/`Code` pair plus every foreign key
/// verbatim) whose foreign keys happen to spell several
/// settings keys is byte-for-byte indistinguishable from a
/// settings payload preserving the pair as foreign keys, so
/// neither the payload nor a renamed path can settle which
/// predicate judges the race window between the merge read
/// and the write — only the caller can. Judging it as
/// settings both refused healthy register/clear saves whose
/// settings-spelled foreign values were settings-garbage
/// (nothing would be lost; they ride along verbatim) and
/// waved through a foreign edit landed in the race window
/// (the settings predicate sees nothing lossy in an added
/// foreign key, a case-variant credential spelling, or a
/// wrong-typed credential the payload does not carry).
enum WriterStoreContext<'a> {
    Recent(&'a RecentLossyContext<'a>),
    Settings,
    License,
}

/// Whether the valid-shaped document `text` is lossy for a
/// store whose lossy predicate lives in this module,
/// identified by its canonical file name (the addressed path
/// first, then the resolved target — a `settings.json` symlink
/// to a dotfiles target is still the settings store). That
/// covers this module's own stores plus the sibling stores
/// whose predicates moved here (the ui launcher-settings and
/// launcher hotkey stores, the app scheduler store) precisely
/// so a direct write that never ran the caller's preserve
/// step is judged the same as the canonical engine stores.
/// A document is never judged by a DIFFERENT store's predicate
/// on content alone: a document that is lossy for one store
/// (a foreign key in `license.json`) is preserved verbatim by
/// another's merge, and misjudging it would refuse healthy
/// saves whenever the backup slots happen to be blocked.
/// Corrupt, wrong-shaped and duplicate-key originals are
/// caught by [`preserve_existing_store_before_overwrite`]
/// itself, which needs no store identity.
///
/// A renamed store (a custom `save_*_to` path written
/// directly, a hard-link alias, a generic symlink target)
/// defeats the name, so when no canonical name matches, the
/// PAYLOAD being written may still identify the save — but
/// only where its signature belongs to exactly one store
/// among this writer's callers: an `AutoStart: bool` document
/// (the launcher-settings save, foreign keys preserved
/// alongside), an `{Email, Code}` string pair (plus any
/// foreign keys the license save preserved verbatim) that is
/// not also a settings document, a
/// `{Hotkeys, StartLauncherMinimized}` document (the launcher
/// save, foreign keys preserved alongside), an array carrying
/// a scheduled-macro entry (the
/// other array stores never carry scheduled-macro keys), and a settings
/// document carrying several known settings keys
/// (the real save writes the whole merged document; no other
/// caller's payload carries even one settings key). Anything
/// ambiguous is not guessed: an array-of-strings payload is
/// as much the scheduler's probe-rotation sidecar as the
/// recent list, so a renamed recent store keeps relying on
/// [`save_recent_files_to`]'s preserve step, and a generic or
/// opaque payload implies no store at all (see
/// [`payload_store_shape`]).
///
/// A caller-identified save ([`WriterStoreContext::License`]
/// from [`save_license_to`], [`WriterStoreContext::Settings`]
/// from [`save_settings_to`]) outranks both the file name and
/// the payload signature: the caller knows which store the
/// document is even at a renamed path, and its foreign keys —
/// settings-spelled or not — are judged by that store's
/// predicate alone, never by another store's. The one payload
/// signature that stays ambiguous without caller identity —
/// the credential pair plus several settings keys — is judged
/// payload-aware under both stores instead of guessed (see
/// [`payload_signature_document_is_lossy`]).
fn known_store_document_is_lossy(
    path: &Path,
    effective: &Path,
    payload: &str,
    text: &str,
    store: Option<WriterStoreContext<'_>>,
) -> bool {
    let recent = match store {
        Some(WriterStoreContext::License) => {
            return license_payload_would_lose(payload, text);
        }
        Some(WriterStoreContext::Settings) => {
            return settings_document_is_lossy(text);
        }
        Some(WriterStoreContext::Recent(ctx)) => Some(ctx),
        None => None,
    };
    for candidate in [path, effective] {
        let Some(name) = candidate.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        // Case-insensitive: the canonical names are matched on
        // case-insensitive filesystems too, where `Settings.json`
        // IS the settings store.
        if name.eq_ignore_ascii_case(SETTINGS_FILE) {
            return settings_document_is_lossy(text);
        }
        if name.eq_ignore_ascii_case(RECENT_FILE) {
            return match recent {
                Some(ctx) => recent_document_is_lossy_within(
                    text,
                    ctx.deadline,
                    ctx.registry,
                    ctx.canonicalize,
                ),
                None => recent_document_is_lossy(text),
            };
        }
        if name.eq_ignore_ascii_case(LICENSE_FILE) {
            return license_payload_would_lose(payload, text);
        }
        if name.eq_ignore_ascii_case(LAUNCHER_SETTINGS_FILE) {
            return launcher_settings_document_is_lossy(text);
        }
        if name.eq_ignore_ascii_case(LAUNCHER_FILE) {
            return launcher_document_is_lossy(text);
        }
        if name.eq_ignore_ascii_case(SCHEDULED_FILE) {
            return scheduled_document_is_lossy(text);
        }
    }
    payload_signature_document_is_lossy(payload, text)
}

/// The renamed-store half of [`known_store_document_is_lossy`]:
/// judge `text` by the one store whose save produces exactly
/// this payload signature. `false` for every other payload —
/// in particular string arrays (recent vs probe-rotation
/// ambiguity), an empty array (every array store writes one),
/// and generic objects.
fn payload_signature_document_is_lossy(payload: &str, text: &str) -> bool {
    // A scheduler save is the only payload among this
    // writer's callers carrying scheduled-macro entry objects
    // (recent entries are strings or platform-tagged unit
    // arrays, probe-rotation writes strings), and a real entry always
    // carries `File` + `Frequency` among its eight keys — one
    // such element identifies the save even when a verbatim
    // unparsed entry rides along in the same payload.
    if let Ok(serde_json::Value::Array(entries)) =
        serde_json::from_str::<serde_json::Value>(payload)
    {
        const SCHEDULED_KEYS: [&str; 8] = [
            "File",
            "Time",
            "Frequency",
            "DayOfWeek",
            "DayOfMonth",
            "IntervalHours",
            "IntervalMinutes",
            "FirstRun",
        ];
        let is_scheduler_save = entries.iter().any(|entry| {
            entry.as_object().is_some_and(|fields| {
                fields.contains_key("File")
                    && fields.contains_key("Frequency")
                    && fields
                        .keys()
                        .filter(|key| SCHEDULED_KEYS.contains(&key.as_str()))
                        .count()
                        >= 4
            })
        });
        return is_scheduler_save && scheduled_document_is_lossy(text);
    }
    let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(payload)
    else {
        return false;
    };
    // The launcher save always writes these two keys (plus any
    // foreign keys preserved verbatim, top-level and per-entry);
    // no other caller's payload carries either key.
    if map
        .get("StartLauncherMinimized")
        .is_some_and(|v| v.is_boolean())
        && map.get("Hotkeys").is_some_and(|v| {
            v.as_array()
                .is_some_and(|entries| entries.iter().all(|entry| entry.is_object()))
        })
    {
        return launcher_document_is_lossy(text);
    }
    // Likewise the launcher-settings save always writes
    // `AutoStart` (plus preserved foreign keys); no other
    // caller's payload carries it.
    if map.get("AutoStart").is_some_and(|v| v.is_boolean()) {
        return launcher_settings_document_is_lossy(text);
    }
    // A settings save writes the whole merged document (every
    // known key, foreign keys preserved), so several known
    // keys in one payload is a signature no other caller
    // produces; a partial one- or two-key object stays
    // unguessed.
    let settings_keys = map
        .keys()
        .filter(|key| canonical_settings_key(key) == Some(key.as_str()))
        .count();
    // The license save writes the `Email`/`Code` string pair
    // plus every foreign key already on disk, verbatim — so
    // the pair identifies it unless the payload also carries
    // several known settings keys. That payload is genuinely
    // ambiguous from the bytes alone: a merged license payload
    // whose foreign keys spell settings keys, or a settings
    // payload preserving the pair as foreign keys. The
    // canonical saves settle it by caller identity
    // (`WriterStoreContext::License` / `::Settings`) before
    // this signature is consulted; a direct identity-less
    // write is not guessed either way but judged payload-aware
    // under BOTH stores: content carried verbatim is lost
    // under neither reading (settings-garbage foreign values
    // ride along, so no false refusal), and content the
    // payload would destroy under either reading — a foreign
    // edit landed after the merge read, a case-variant or
    // wrong-typed credential, settings garbage healed away —
    // is preserved-or-refused instead of waved through. The
    // cost lands only on the direct write: a changed known
    // key is a legitimate settings overwrite but a destroyed
    // foreign value under the license reading, so it earns a
    // backup (and a refusal only when every slot is blocked);
    // the identified settings save never pays it.
    let credential_pair = map.get("Email").is_some_and(|v| v.is_string())
        && map.get("Code").is_some_and(|v| v.is_string());
    if credential_pair && settings_keys >= 4 {
        return license_payload_would_lose(payload, text)
            || settings_payload_would_lose(payload, text);
    }
    if credential_pair {
        return license_payload_would_lose(payload, text);
    }
    settings_keys >= 4 && settings_document_is_lossy(text)
}

/// The writer's own preserve check, run on the bytes actually
/// on disk before any overwrite — not only when this process
/// recorded a failed preserve. The registry is per-process: a
/// store whose preserve failed in ANOTHER process (every backup
/// slot blocked there), a direct writer call that never ran a
/// preserve step, or a file turned corrupt/lossy between the
/// caller's preserve step and this write would otherwise be
/// overwritten with the original bytes lost. So, when the
/// payload implies a store shape (see [`payload_store_shape`])
/// and the existing file is readable, judge it exactly as the
/// preserve step would — corrupt or wrong-shaped, lossy for a
/// store whose predicate lives here (by canonical name, or by
/// an unambiguous payload signature when renamed), or
/// carrying a shadowed duplicate key — and `.bak`-preserve it
/// under the same slot discipline,
/// refusing with the standard slot-naming error when no slot
/// can take the copy. A valid store needs no preserve and saves
/// even with every slot blocked; an identical backup already in
/// a slot of our own (the caller's preserve step just landed
/// it) is left alone, so the normal preserve-first flow neither
/// churns nor double-logs. Missing, empty, non-regular,
/// unreadable and over-cap files are left to
/// [`write_json_atomic`]'s own guards, which already refuse the
/// ones holding unloaded bytes (the preserve-first flow renames
/// our own unreadable/over-cap file aside before this writer
/// runs, so it sees a missing path and proceeds fresh).
fn preserve_existing_store_before_overwrite(
    path: &Path,
    effective: &Path,
    json: &str,
    store: Option<WriterStoreContext<'_>>,
) -> io::Result<()> {
    let Some(shape) = payload_store_shape(json) else {
        return Ok(());
    };
    let Ok(bytes) = read_store_bytes(effective) else {
        return Ok(());
    };
    if bytes.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(());
    }
    let text = crate::mcr::decode_csharp_bytes(&bytes);
    let loadable = matches!(
        (serde_json::from_str::<serde_json::Value>(&text), shape),
        (Ok(serde_json::Value::Object(_)), StoreShape::Object)
            | (Ok(serde_json::Value::Array(_)), StoreShape::Array)
    );
    let reason = if !loadable {
        "is corrupt and could not be loaded"
    } else if known_store_document_is_lossy(path, effective, json, &text, store) {
        "contains entries that could not be loaded"
    } else if store_text_has_duplicate_keys(&text) {
        "contains duplicate keys that could not all be loaded"
    } else {
        return Ok(());
    };
    // Backup slots sit beside the addressed path, exactly as
    // the caller's preserve step places them (beside a symlinked
    // store's link, not its target).
    if preserve_store_backup_bytes(path, &bytes, reason, true) {
        return Ok(());
    }
    // The failed preserve recorded itself; the registry path
    // retries it once (a slot may have freed in between) and
    // otherwise produces the standard refusal naming the slots.
    refuse_unpreserved_overwrite(path, effective).map(|_| ())
}

/// Whether a single path component is a reserved Windows device
/// name. The device check is on the stem before the first dot
/// (trailing spaces stripped from it), case-insensitive, so
/// `nul.txt`, `NUL.tar.gz` and `CON .mcr` are the device just as
/// much as `NUL` and `CON` are — writing there reports success
/// for a file that was never created (the null device discards
/// it, the console displays it). The reserved stems are `CON`,
/// `PRN`, `AUX`, `NUL`, `CONIN$`, `CONOUT$`, `COM1`–`COM9` and
/// `LPT1`–`LPT9`, including the superscript-digit spellings
/// `COM¹`–`COM³` and `LPT¹`–`LPT³`. `COM0`/`LPT0` and
/// two-digit ports (`COM10`) are not reserved by the Win32
/// namespace and pass. Byte-wise is exact: the stems are ASCII
/// apart from the superscript digits, whose UTF-8 encoding
/// (`C2 B9`/`B2`/`B3`) is also their WTF-8 encoding in a Windows
/// `OsStr`. Pure and platform-independent so the logic is
/// testable everywhere; only the refusal built on it is
/// Windows-gated (see [`ensure_not_reserved_windows_device_path`]).
pub fn windows_reserved_device_component(bytes: &[u8]) -> bool {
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

/// Why `path` names a reserved Windows device, or `None` when
/// every file-name component is an ordinary file name (see
/// [`windows_reserved_device_component`]). A reserved directory
/// component (`dir/CON/out.mcr`) counts too: no file can exist
/// under it on Windows. The drive prefix (`C:`), the UNC
/// server/share and the device / extended-length namespace
/// prefixes (`\\.\`, `\\?\`, including their `GLOBALROOT`
/// redirector and DosDevices spellings) are not file names and
/// never trip the check — a redirector server named `con` is a
/// server, not the console device. The prefix parse is the
/// shared byte-wise Windows-spelling one
/// (`macro_path::windows_file_name_components`), not a host
/// `Path` component walk, so the verdict is the same on every
/// platform and for non-UTF-8 names.
pub fn windows_reserved_device_path_reason(path: &Path) -> Option<&'static str> {
    crate::macro_path::windows_file_name_components(path.as_os_str().as_encoded_bytes())
        .split(|b| matches!(b, b'\\' | b'/'))
        .any(|component| {
            !component.is_empty()
                && component != b"."
                && component != b".."
                && windows_reserved_device_component(component)
        })
        .then_some("uses a reserved Windows device name (such as CON, NUL or COM1)")
}

/// Refuse a write whose destination names a reserved Windows
/// device (`CON.mcr`, `nul.txt`, `dir/COM1/out.mcr`): on Windows
/// that is not a file in any directory, so the write would land
/// on the device — discarded, displayed, or failed with a
/// misleading error — instead of creating the named file. The
/// atomic writers here apply the wider
/// [`ensure_not_mangled_windows_write_path`] (which includes
/// this check) before touching the disk; this reserved-only
/// form stays for callers that need exactly that distinction.
/// Off Windows these are ordinary file names, preserved
/// verbatim, so the guard is a no-op there.
pub fn ensure_not_reserved_windows_device_path(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    if let Some(reason) = windows_reserved_device_path_reason(path) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} {reason} — choose a different file name", path.display()),
        ));
    }
    #[cfg(not(windows))]
    let _ = path;
    Ok(())
}

/// Why a single path component would not survive the Windows
/// file namespace verbatim, or `None` when it would: a reserved
/// device name (see [`windows_reserved_device_component`]), a
/// `:` (which addresses an alternate data stream of the host
/// file instead of naming a file), or a trailing space or dot
/// (stripped by the Win32 namespace, silently renaming the
/// component). Byte-wise is exact: `:`, space and dot are
/// ASCII, distinct in both UTF-8 and the WTF-8 encoding
/// `OsStr` uses on Windows. Leading/internal spaces, inner
/// dots and unicode are all preserved by Windows and pass.
fn windows_mangled_write_component(bytes: &[u8]) -> Option<&'static str> {
    if bytes.contains(&b':') {
        return Some("contains ':' (an alternate-data-stream separator on Windows)");
    }
    if windows_reserved_device_component(bytes) {
        return Some("uses a reserved Windows device name (such as CON, NUL or COM1)");
    }
    if matches!(bytes.last(), Some(b' ') | Some(b'.')) {
        return Some("ends with a space or dot (stripped by Windows)");
    }
    None
}

/// Why `path` would not survive the Windows file namespace
/// verbatim, or `None` when every file-name component would
/// (see [`windows_mangled_write_component`]). A mangled
/// directory component (`dir /out.mcr`, `dir:name/out.mcr`)
/// counts too: the write lands in the stripped directory or a
/// stream of it, not where spelled. The drive prefix (`C:`),
/// the UNC server/share and the device / extended-length
/// namespace prefixes (`\\.\`, `\\?\`, including their
/// `GLOBALROOT` redirector and DosDevices spellings, whose
/// server/share, `;session` selector and drive colon are
/// prefix, not file names) never trip the check; `.` / `..`
/// stay navigation, while a mangled component after any of
/// those prefixes still flags. The prefix parse is the shared
/// byte-wise Windows-spelling one
/// (`macro_path::windows_file_name_components`), not a host
/// `Path` component walk, so the verdict is the same on every
/// platform and for non-UTF-8 names. Pure and
/// platform-independent so the logic is testable everywhere;
/// only the refusal built on it is Windows-gated (see
/// [`ensure_not_mangled_windows_write_path`]).
pub fn windows_mangled_write_path_reason(path: &Path) -> Option<&'static str> {
    crate::macro_path::windows_file_name_components(path.as_os_str().as_encoded_bytes())
        .split(|b| matches!(b, b'\\' | b'/'))
        .filter(|component| !component.is_empty() && *component != b"." && *component != b"..")
        .find_map(windows_mangled_write_component)
}

/// Refuse a write whose destination Windows would silently
/// mangle: a reserved device name (`CON.mcr`, `nul.txt`), an
/// alternate data stream (`foo:bar.mcr`, `foo.mcr:hidden`), or
/// a trailing space or dot (`foo.mcr `, `foo.mcr.`, a `dir `
/// directory component) — in each case the spelled file is
/// never created, yet the write can report success for bytes
/// that landed on a device, in an invisible stream, or under
/// the stripped name. Every atomic writer here applies this
/// before touching the disk, so a user-named save/copy
/// destination gets the same clear refusal the compile output
/// and the COPY/DELETE FILE targets already had. The
/// fixed-name internal stores cannot trip it on a real Windows
/// path: their file names are constants and an existing
/// directory component there cannot end in a space or dot or
/// contain a colon. Off Windows these are ordinary file
/// names, preserved verbatim, so the guard is a no-op there.
pub fn ensure_not_mangled_windows_write_path(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    if let Some(reason) = windows_mangled_write_path_reason(path) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} {reason} — choose a different file name", path.display()),
        ));
    }
    #[cfg(not(windows))]
    let _ = path;
    Ok(())
}

/// Write `json` to `path` atomically (see [`atomic_replace`]): a
/// crash mid-write leaves the previous store intact instead of a
/// torn JSON file (the specified per-value registry writes were
/// crash-safe per value; the JSON stores need the same guarantee).
/// A symlinked store stays a symlink — the write lands on the
/// resolved target (a dangling link creates its target), like
/// [`write_file_atomic`]: renaming over the link path would
/// silently replace a dotfiles-managed `settings.json` link with a
/// regular file and leave the synced target stale forever.
/// Owner-only on unix: license.json holds Email+Code — the analogue
/// of the specified HKCU per-user ACL, applied uniformly to every
/// JSON store (harmless for settings/recent).
///
/// A hard-linked store (unix `nlink > 1`) is written in place, like
/// [`write_file_atomic`]: the tmp+rename replace swaps the inode, so
/// the other link would keep serving the stale store forever while
/// this path moves on. The mode is tightened to owner-only BEFORE
/// truncating so credential bytes never land in a loose store; if
/// the in-place write cannot proceed (mode cannot be tightened, the
/// file is not writable by us) it falls back to the atomic replace,
/// which at least lands the correct content owner-only.
///
/// An other-owned store (unix owner != euid, a shared config
/// directory) is likewise written in place, hard-linked or not —
/// but WITHOUT tightening and WITHOUT the rename fallback: the
/// rename would swap in a file we own at 0600, locking the owner
/// out of their own store (and succeeding where the store was not
/// writable by us at all), and the mode is the owner's to set, so
/// credential bytes land under exactly the sharing the owner
/// granted. A store we cannot write errors from the in-place open
/// instead of being clobbered. Own stores keep the owner-only
/// rename above. The in-place write is the same snapshot-rollback,
/// growth-first, synced overwrite as the hard-link case (see
/// [`write_bytes_in_place`] for the residual crash window the
/// rename path does not have); callers' `.bak` preservation of a
/// corrupt/lossy store before the save is unaffected. An existing
/// non-regular file (FIFO/device/directory at the store path) is
/// refused rather than renamed over — the rename would silently
/// destroy the node.
///
/// One more refusal, whatever the owner: an existing non-empty
/// file this process cannot read, or one over
/// [`MAX_STORE_BYTES`], is never overwritten. Its load fell back
/// to defaults/empty, so the document about to land was built
/// without ever seeing those bytes; overwriting them would
/// destroy data nobody loaded and nobody backed up. The
/// preserve-before-save callers rename OUR OWN such file aside
/// first (so this guard then sees a missing path and the save
/// proceeds fresh), while another user's is left in place by
/// the preserve step and refused here with a clear error — the
/// owner can make it readable, shrink it, or remove it. A
/// readable file within the cap, and an empty file, save as
/// before.
///
/// The same refusal covers a READABLE original that needs a
/// backup — corrupt, wrong-shaped, lossy or duplicate-key —
/// but could not get one, because every backup slot was
/// blocked or every slot write errored. A preserve step that
/// already failed in this process is recorded (see
/// [`UnpreservedStore`]) and retried here; and because that
/// record is per-process, this writer ALSO judges the bytes on
/// disk itself before overwriting (see
/// [`preserve_existing_store_before_overwrite`]), so a preserve
/// that failed in another process, a direct call that never ran
/// one, or a file damaged after the caller's preserve step is
/// preserved-or-refused the same way instead of being destroyed
/// precisely when no backup exists. Freeing or removing one
/// backup slot and saving again is the recovery; the retry
/// then preserves the original and the save proceeds.
///
/// A destination changed after it was resolved, preserved and
/// judged — final or parent link retargeted, existing file
/// replaced or deleted, a file appearing where none was, a
/// hard link added — is likewise refused at every commit
/// point (rename, both in-place branches, the rename-denied
/// fallback), with both targets untouched, instead of
/// clobbering the old target or the unjudged replacement
/// while reporting success for a path that no longer names
/// the landed document; saving again overwrites the current
/// destination deliberately. The backup copy is pinned the
/// same way: a slot that becomes a live store's landing path
/// or is replaced mid-copy is refused and the next slot is
/// tried.
pub fn write_json_atomic(path: &Path, json: &str) -> io::Result<()> {
    write_json_atomic_within(path, json, None)
}

/// [`write_json_atomic`] with the calling save's store
/// context for the preserve re-check (see
/// [`WriterStoreContext`]): a Recent save's shared
/// canonicalisation deadline, or a save's store identity.
fn write_json_atomic_within(
    path: &Path,
    json: &str,
    store: Option<WriterStoreContext<'_>>,
) -> io::Result<()> {
    write_json_atomic_within_hooked(path, json, store, &mut || {})
}

/// [`write_json_atomic_within`] with a mid-save hook injected
/// for tests: the hook runs at the commit points — after the
/// preserve step and the existing-file guards have judged the
/// destination, immediately before the in-place write, the
/// hard-link mode tightening, or the tmp staging — and again
/// inside [`atomic_replace_guarded`] after the tmp is synced,
/// so tests can retarget/replace the destination in exactly
/// the window between judging and committing. Production
/// passes a no-op.
fn write_json_atomic_within_hooked(
    path: &Path,
    json: &str,
    store: Option<WriterStoreContext<'_>>,
    mid_save_hook: &mut dyn FnMut(),
) -> io::Result<()> {
    // A name Windows would mangle (reserved device, alternate
    // data stream, stripped trailing space/dot) is not a store
    // file there — refuse before the preserve step can aim a
    // `.bak` beside it (that name carries the same stem). The
    // resolved target is checked too: a link spelling can
    // hide it.
    ensure_not_mangled_windows_write_path(path)?;
    let mut effective = resolve_symlink_target(path)?;
    ensure_not_mangled_windows_write_path(&effective)?;
    // Pin the destination as resolved/judged from here on:
    // landing path (parent links resolved) and the existing
    // file's identity, re-verified after the preserve steps
    // and at every commit point below, like the macro save.
    // Without it a link or parent link retargeted, a file
    // replaced/deleted/appearing, or a hard link added between
    // resolving and committing clobbered the old target or the
    // unjudged replacement — or stranded the new hard link on
    // stale bytes — while success was reported for a path that
    // no longer names the landed document.
    let mut landing = resolved_landing_path(path);
    let mut existing = fs::metadata(&effective).ok();
    let moved_aside = refuse_unpreserved_overwrite(path, &effective)?;
    preserve_existing_store_before_overwrite(path, &effective, json, store)?;
    // The one legitimate disappearance: the unpreserved retry
    // renamed an unreadable/over-cap original aside. The entry
    // at `path` moved to the backup slot, so the save proceeds
    // fresh at the now-missing `path` itself — re-pin there.
    // For a symlinked store that also keeps the aside honest:
    // the link moved and its target survives reachable through
    // the backup link, where writing on to the old `effective`
    // would overwrite the very bytes the aside preserved. A
    // path recreated after the aside is not re-pinned; the
    // verification below refuses it as changed.
    if moved_aside && fs::symlink_metadata(path).is_err() {
        effective = path.to_path_buf();
        landing = resolved_landing_path(path);
        existing = None;
    }
    ensure_destination_unchanged(path, &effective, &landing, &existing, true)?;
    if let Some(md) = &existing {
        if !md.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is not a regular file", effective.display()),
            ));
        }
        // Refuse to overwrite unloaded bytes (see the doc
        // comment). The readability probe is one byte: permission
        // denial surfaces at open, and a read error on the first
        // byte is the same "nobody loaded this" signal. Only
        // probed when the size alone does not already refuse.
        let readable = (md.len() > 0 && md.len() <= MAX_STORE_BYTES)
            .then(|| probe_existing_store_readable(&effective));
        match existing_write_decision(md.len(), readable) {
            ExistingWriteDecision::Allow => {}
            ExistingWriteDecision::RefuseUnreadable => {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "refusing to overwrite {}: the existing file could not be read \
                         and was not preserved aside; it was left unchanged",
                        effective.display()
                    ),
                ));
            }
            ExistingWriteDecision::RefuseOverCap => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "refusing to overwrite {}: the existing file is too large to load \
                         ({} bytes, limit {MAX_STORE_BYTES} bytes) and was not preserved \
                         aside; it was left unchanged",
                        effective.display(),
                        md.len()
                    ),
                ));
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            if is_other_owned(md) {
                // In place, no mode tighten, no rename fallback
                // (see the doc comment). Checked before the
                // hard-link branch so an other-owned hard-linked
                // store is not tightened either. Re-verify the
                // pin first: the in-place open follows the
                // spelled path, so a retarget/replace since
                // judging would rewrite a file nobody judged.
                mid_save_hook();
                ensure_destination_unchanged(path, &effective, &landing, &existing, false)?;
                return write_bytes_in_place(&effective, json.as_bytes());
            }
            mid_save_hook();
            if md.nlink() > 1 {
                // Verify before the mode tightening as well as
                // the write: a replacement landing here must be
                // neither tightened to owner-only nor rewritten,
                // and a changed destination must not fall
                // through to the rename either.
                ensure_destination_unchanged(path, &effective, &landing, &existing, false)?;
                if fs::set_permissions(&effective, fs::Permissions::from_mode(0o600)).is_ok() {
                    ensure_destination_unchanged(path, &effective, &landing, &existing, false)?;
                    // Space preflight inside write_bytes_in_place: on
                    // known-insufficient space it errors before touching
                    // the store, and the atomic replace below then fails
                    // cleanly (or lands) with the old store intact.
                    let in_place = write_bytes_in_place(&effective, json.as_bytes());
                    if in_place.is_ok() {
                        return in_place;
                    }
                    // Fall through to the atomic replace: correct
                    // owner-only content beats preserving the link.
                    // Its commit guard re-verifies the pin, so a
                    // destination changed during the failed
                    // in-place attempt refuses there instead.
                }
            }
        }
    }
    // The rename commit (and its rename-denied in-place
    // fallback) re-verifies the addressed path's pin inside
    // `atomic_replace_guarded`, alongside that function's own
    // entry pin on `effective`.
    let commit_guard = || ensure_destination_unchanged(path, &effective, &landing, &existing, true);
    atomic_replace_guarded(
        &effective,
        json.as_bytes(),
        0o600,
        true,
        &commit_guard,
        mid_save_hook,
    )
}

/// Copy the extended attributes, POSIX ACL and ownership of the
/// existing file at `old` onto the replacement tmp file at `tmp`,
/// before the rename lands it. The tmp + rename atomic writers
/// replace the inode, so without this every save silently drops
/// what users and their tools attached to the file: Finder tags and
/// quarantine flags on macOS, `user.*` attributes (tagging/backup
/// tools) and ACLs granting another user access on Linux, and the
/// owner of a group-shared file. A plain truncating write — what
/// these writers replace — preserved all of it by keeping the
/// inode.
///
/// Best-effort throughout: a missing `old` (first save) is a no-op,
/// and an attribute the filesystem or our privileges refuse (Linux
/// `security.*`/`trusted.*` and non-ACL `system.*` names are not
/// even attempted; `chown` to another user needs root) is logged
/// and skipped rather than failing a save whose content is fine.
/// Windows has no equivalent here: NTFS alternate data streams and
/// ACLs are not carried across the replace (known residual).
pub fn copy_file_attributes_best_effort(old: &Path, tmp: &Path) {
    #[cfg(unix)]
    copy_file_attributes_unix(old, tmp);
    #[cfg(not(unix))]
    let _ = (old, tmp);
}

/// The POSIX ACL mask (`rwx` bits) of the access ACL on `path`, or
/// `None` when the file has no access ACL (or the platform has no
/// POSIX ACLs — macOS extended ACLs and Windows NTFS ACLs are not
/// masks and are not reported here).
///
/// Callers that chmod a replacement file after
/// [`copy_file_attributes_best_effort`] carried the ACL over need
/// this: on a file with an ACL, the group permission bits ARE the
/// mask, so a chmod that widens the group bits (compile-to-EXE
/// adding execute where read was granted) silently widens the
/// effective permissions of every named user/group entry the mask
/// was holding back. Capping the chmod's group bits at this mask
/// keeps every entry's effective permissions at or below the
/// original file's.
///
/// Fail-safe: an ACL that exists but cannot be read or parsed
/// reports `Some(0)` (cap everything) rather than `None`, so a
/// read failure can only narrow, never widen.
pub fn posix_acl_access_mask(path: &Path) -> Option<u32> {
    #[cfg(target_os = "linux")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let cpath = CString::new(path.as_os_str().as_bytes()).ok()?;
        let cname = CString::new("system.posix_acl_access").expect("static name");
        match get_xattr_value(&cpath, &cname) {
            Ok(bytes) => parse_posix_acl_mask(&bytes).unwrap_or(Some(0)),
            Err(e)
                if e.raw_os_error() == Some(libc::ENODATA)
                    || e.raw_os_error() == Some(libc::ENOTSUP) =>
            {
                None
            }
            Err(_) => Some(0),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = path;
        None
    }
}

/// Extract the mask entry's permission bits from a
/// `system.posix_acl_access` value (kernel encoding: a little-
/// endian version word, then 8-byte tag/perm/id entries).
/// `Ok(None)` for a well-formed ACL with no mask entry (only the
/// base user/group/other entries, where chmod group bits act on
/// the owning group directly and cannot widen a named entry);
/// `Err` for a malformed value.
#[cfg(target_os = "linux")]
fn parse_posix_acl_mask(bytes: &[u8]) -> Result<Option<u32>, ()> {
    const ACL_MASK: u16 = 0x10;
    // POSIX_ACL_XATTR_VERSION.
    if bytes.len() < 4 || u32::from_le_bytes(bytes[..4].try_into().map_err(|_| ())?) != 2 {
        return Err(());
    }
    let entries = &bytes[4..];
    if entries.len() % 8 != 0 {
        return Err(());
    }
    for entry in entries.chunks_exact(8) {
        let tag = u16::from_le_bytes(entry[..2].try_into().map_err(|_| ())?);
        if tag == ACL_MASK {
            let perm = u16::from_le_bytes(entry[2..4].try_into().map_err(|_| ())?);
            return Ok(Some(u32::from(perm) & 0o7));
        }
    }
    Ok(None)
}

#[cfg(unix)]
fn copy_file_attributes_unix(old: &Path, tmp: &Path) {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let (Ok(old_md), Ok(tmp_md)) = (fs::metadata(old), fs::metadata(tmp)) else {
        return;
    };
    // Ownership first: chown clears setuid/setgid bits and some
    // security attributes, so restore the tmp mode after it and copy
    // xattrs only once ownership has settled.
    if old_md.uid() != tmp_md.uid() || old_md.gid() != tmp_md.gid() {
        let tmp_mode = tmp_md.permissions().mode();
        match chown_path(tmp, old_md.uid(), old_md.gid()) {
            Ok(()) => {
                let _ = fs::set_permissions(tmp, fs::Permissions::from_mode(tmp_mode));
            }
            Err(e) => crate::err_line!(
                "warning: could not preserve owner {}:{} of {} on save: {e}",
                old_md.uid(),
                old_md.gid(),
                old.display()
            ),
        }
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    copy_xattrs(old, tmp);
    #[cfg(target_os = "macos")]
    copy_macos_acl(old, tmp);
}

/// Copy the macOS ACL from `old` to `tmp`. Unlike Linux, where the
/// POSIX ACL rides in the `system.posix_acl_access` xattr copied
/// above, a macOS ACL is not returned by `listxattr` at all, so the
/// xattr pass alone silently dropped every ACL entry (a grant to
/// another user, a deny entry) on each atomic save. Best-effort like
/// the rest: no ACL on `old` is the common case and stays silent.
/// Compile-checked only on this VM — real-macOS verification is
/// still outstanding.
#[cfg(target_os = "macos")]
fn copy_macos_acl(old: &Path, tmp: &Path) {
    use std::ffi::{c_char, c_int, c_void, CString};
    use std::os::unix::ffi::OsStrExt;
    // Darwin <sys/acl.h>: the only ACL type for files. The libc
    // crate does not bind these, so declare them directly.
    const ACL_TYPE_EXTENDED: c_int = 0x0000_0100;
    extern "C" {
        fn acl_get_file(path: *const c_char, acl_type: c_int) -> *mut c_void;
        fn acl_set_file(path: *const c_char, acl_type: c_int, acl: *mut c_void) -> c_int;
        fn acl_free(obj: *mut c_void) -> c_int;
    }
    let (Ok(cold), Ok(ctmp)) = (
        CString::new(old.as_os_str().as_bytes()),
        CString::new(tmp.as_os_str().as_bytes()),
    ) else {
        return;
    };
    let acl = unsafe { acl_get_file(cold.as_ptr(), ACL_TYPE_EXTENDED) };
    if acl.is_null() {
        let err = io::Error::last_os_error();
        // ENOENT is how a file with no ACL reports; anything else is
        // a real read failure worth one warning line.
        if err.raw_os_error() != Some(libc::ENOENT) {
            crate::err_line!(
                "warning: could not read ACL of {} on save: {err}",
                old.display()
            );
        }
        return;
    }
    if unsafe { acl_set_file(ctmp.as_ptr(), ACL_TYPE_EXTENDED, acl) } != 0 {
        crate::err_line!(
            "warning: could not preserve ACL of {} on save: {}",
            old.display(),
            io::Error::last_os_error()
        );
    }
    unsafe { acl_free(acl) };
}

#[cfg(unix)]
fn chown_path(path: &Path, uid: u32, gid: u32) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let cpath = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
    if unsafe { libc::chown(cpath.as_ptr(), uid, gid) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Copy every xattr from `old` to `tmp`, skipping names an
/// unprivileged process cannot set and logging the rest that fail.
/// On Linux the POSIX ACL rides in `system.posix_acl_access`, so it
/// is copied like any other attribute; on macOS this carries Finder
/// tags, quarantine and resource-fork attributes.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn copy_xattrs(old: &Path, tmp: &Path) {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let (Ok(cold), Ok(ctmp)) = (
        CString::new(old.as_os_str().as_bytes()),
        CString::new(tmp.as_os_str().as_bytes()),
    ) else {
        return;
    };
    let names = match list_xattr_names(&cold) {
        Ok(names) => names,
        Err(e) => {
            crate::err_line!(
                "warning: could not read extended attributes of {} on save: {e}",
                old.display()
            );
            // The tmp may carry an access ACL inherited from the
            // directory's default ACL; without the old file's
            // attributes to compare against, keeping it could grant
            // named entries the old file never had (and a later
            // chmod would widen its mask). Strip it: fail narrow.
            #[cfg(target_os = "linux")]
            strip_inherited_posix_acl(&ctmp);
            return;
        }
    };
    #[cfg(target_os = "linux")]
    let mut acl_copied = false;
    let mut failures: Vec<String> = Vec::new();
    for name in names {
        #[cfg(target_os = "linux")]
        if (name.starts_with(b"security.")
            || name.starts_with(b"trusted.")
            || name.starts_with(b"system."))
            && name != b"system.posix_acl_access"
            && name != b"system.posix_acl_default"
        {
            continue;
        }
        // Kernel/SIP-owned macOS attributes: present on many files,
        // never settable by an app, so attempting them would log a
        // spurious preservation warning on every save.
        #[cfg(target_os = "macos")]
        if name == b"com.apple.provenance"
            || name == b"com.apple.macl"
            || name == b"com.apple.rootless"
        {
            continue;
        }
        let Ok(cname) = CString::new(name.clone()) else {
            continue;
        };
        let copied =
            get_xattr_value(&cold, &cname).and_then(|value| set_xattr_value(&ctmp, &cname, &value));
        #[cfg(target_os = "linux")]
        if copied.is_ok() && name == b"system.posix_acl_access" {
            acl_copied = true;
        }
        if let Err(e) = copied {
            failures.push(format!("{} ({e})", String::from_utf8_lossy(&name)));
        }
    }
    // A tmp created in a directory with a default ACL inherits an
    // access ACL from it. When the old file had no ACL of its own
    // (explicitly stripped, or moved in from elsewhere) — or its
    // ACL could not be copied — that inherited ACL must not ride
    // along: its named entries were never granted on the old file,
    // and the chmod that finalises the replacement mode writes the
    // ACL mask, widening their effective permissions (compile-to-EXE
    // adding group execute over a previous 0640 output granted a
    // default-ACL named user `r-x` the old file denied). Removing
    // it leaves exactly the mode bits, like the old file.
    #[cfg(target_os = "linux")]
    if !acl_copied {
        strip_inherited_posix_acl(&ctmp);
    }
    if !failures.is_empty() {
        crate::err_line!(
            "warning: could not preserve extended attribute(s) {} of {} on save",
            failures.join(", "),
            old.display()
        );
    }
}

/// Remove any `system.posix_acl_access` on the replacement tmp
/// (see the callers in [`copy_xattrs`]). No ACL present — the
/// common case outside default-ACL directories — is silent, as is
/// a filesystem without ACL support; anything else warns, since
/// the inherited entries then survive onto the replacement.
#[cfg(target_os = "linux")]
fn strip_inherited_posix_acl(tmp: &std::ffi::CStr) {
    let name = std::ffi::CString::new("system.posix_acl_access").expect("static name");
    // SAFETY: both C strings outlive the call.
    if unsafe { libc::removexattr(tmp.as_ptr(), name.as_ptr()) } != 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::ENODATA)
            && err.raw_os_error() != Some(libc::ENOTSUP)
        {
            crate::err_line!(
                "warning: could not remove inherited POSIX ACL from {} on save: {err}",
                tmp.to_string_lossy()
            );
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn list_xattr_names(path: &std::ffi::CStr) -> io::Result<Vec<Vec<u8>>> {
    // Size-then-fill, retrying if the list grows between the calls.
    for _ in 0..4 {
        #[cfg(target_os = "linux")]
        let size = unsafe { libc::listxattr(path.as_ptr(), std::ptr::null_mut(), 0) };
        #[cfg(target_os = "macos")]
        let size = unsafe { libc::listxattr(path.as_ptr(), std::ptr::null_mut(), 0, 0) };
        if size < 0 {
            return Err(io::Error::last_os_error());
        }
        if size == 0 {
            return Ok(Vec::new());
        }
        let mut buf = vec![0u8; size as usize];
        #[cfg(target_os = "linux")]
        let n = unsafe {
            libc::listxattr(
                path.as_ptr(),
                buf.as_mut_ptr() as *mut libc::c_char,
                buf.len(),
            )
        };
        #[cfg(target_os = "macos")]
        let n = unsafe {
            libc::listxattr(
                path.as_ptr(),
                buf.as_mut_ptr() as *mut libc::c_char,
                buf.len(),
                0,
            )
        };
        if n >= 0 {
            buf.truncate(n as usize);
            return Ok(buf
                .split(|b| *b == 0)
                .filter(|name| !name.is_empty())
                .map(|name| name.to_vec())
                .collect());
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::ERANGE) {
            return Err(err);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "extended attribute list keeps growing",
    ))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn get_xattr_value(path: &std::ffi::CStr, name: &std::ffi::CStr) -> io::Result<Vec<u8>> {
    // Cap the copy so a huge resource fork cannot balloon memory on
    // every save; anything larger is skipped with a warning by the
    // caller.
    const MAX_XATTR_BYTES: usize = 16 * 1024 * 1024;
    for _ in 0..4 {
        #[cfg(target_os = "linux")]
        let size = unsafe { libc::getxattr(path.as_ptr(), name.as_ptr(), std::ptr::null_mut(), 0) };
        #[cfg(target_os = "macos")]
        let size =
            unsafe { libc::getxattr(path.as_ptr(), name.as_ptr(), std::ptr::null_mut(), 0, 0, 0) };
        if size < 0 {
            return Err(io::Error::last_os_error());
        }
        if size as usize > MAX_XATTR_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "extended attribute too large to copy",
            ));
        }
        let mut buf = vec![0u8; size as usize];
        #[cfg(target_os = "linux")]
        let n = unsafe {
            libc::getxattr(
                path.as_ptr(),
                name.as_ptr(),
                buf.as_mut_ptr() as *mut libc::c_void,
                buf.len(),
            )
        };
        #[cfg(target_os = "macos")]
        let n = unsafe {
            libc::getxattr(
                path.as_ptr(),
                name.as_ptr(),
                buf.as_mut_ptr() as *mut libc::c_void,
                buf.len(),
                0,
                0,
            )
        };
        if n >= 0 {
            buf.truncate(n as usize);
            return Ok(buf);
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::ERANGE) {
            return Err(err);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "extended attribute keeps growing",
    ))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn set_xattr_value(path: &std::ffi::CStr, name: &std::ffi::CStr, value: &[u8]) -> io::Result<()> {
    let ptr = if value.is_empty() {
        std::ptr::null()
    } else {
        value.as_ptr() as *const libc::c_void
    };
    #[cfg(target_os = "linux")]
    let rc = unsafe { libc::setxattr(path.as_ptr(), name.as_ptr(), ptr, value.len(), 0) };
    #[cfg(target_os = "macos")]
    let rc = unsafe { libc::setxattr(path.as_ptr(), name.as_ptr(), ptr, value.len(), 0, 0) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Fsync the parent directory so a rename into it is durable: the
/// tmp file's data was synced before the rename, but without a
/// directory sync a power loss can still roll the directory entry
/// back — losing a first-ever file outright or reverting to the
/// previous document, which is exactly the torn-write failure the
/// atomic writers exist to prevent. Best-effort: the rename already
/// landed, so a sync failure must not report the save as failed.
fn sync_parent_dir(path: &Path) {
    #[cfg(unix)]
    {
        let dir = match path.parent() {
            Some(d) if !d.as_os_str().is_empty() => d,
            _ => Path::new("."),
        };
        if let Ok(dir_file) = open_directory(dir) {
            let _ = dir_file.sync_all();
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// Atomic write for USER files (the `.mcr` save path), unlike
/// [`write_json_atomic`] which owns app-private stores: the previous
/// `fs::write` truncated the user's only copy before writing, so a
/// crash or a full disk mid-save destroyed the macro. Same unique-tmp
/// + rename core, but the replace must not change what the user sees:
///
/// - a symlinked path stays a symlink — the write lands on the
///   resolved target (a dangling link creates its target), like
///   `StreamWriter`/`fs::write` following the link;
/// - a destination changed mid-save — final or parent link
///   retargeted, existing file replaced/deleted, a file
///   appearing where none was, a hard link added — is refused
///   with the tmp removed and both targets untouched, instead
///   of clobbering the old target/replacement while reporting
///   success for a path that no longer names the landed bytes
///   (saving again overwrites the current destination);
/// - an existing file's permissions carry over to the replacement
///   (a new file gets the usual `0666 & umask`, with owner
///   read/write restored when an extreme umask stripped it);
/// - a read-only existing file errors `PermissionDenied` instead of
///   being silently replaced through a writable directory — the
///   failure `StreamWriter` would have raised;
/// - a hard-linked file (unix `nlink > 1`) is written in place so the
///   other links keep seeing the same content, accepting the
///   truncate risk only where rename would break link semantics;
///   an other-owned file (unix owner != euid) likewise, so saving
///   into a shared directory never silently replaces another
///   user's file with one we own (or succeeds where the file was
///   not writable by us at all) — the in-place open errors
///   `PermissionDenied` instead;
/// - when the tmp sibling cannot be created for lack of directory
///   permission (read-only directory) but the existing file itself
///   is writable, the write falls back in place — the original
///   `StreamWriter` behaviour — instead of failing the save
///   outright. Other tmp failures (full disk, quota) still error:
///   degrading those to a truncating write would risk the only copy
///   exactly when the disk cannot take the new content. The in-place
///   fallback itself overwrites without truncating first, refuses
///   up front when the free space cannot hold the growth, writes
///   the growth tail before touching the old prefix, and rolls
///   back to a snapshot of the old content on a mid-write failure
///   (see [`write_bytes_in_place`] for the residual crash window),
///   so a full disk leaves the old file intact instead of tearing
///   it on ENOSPC;
/// - an existing non-regular file (FIFO/device/directory) is
///   refused instead of renamed over: the rename would silently
///   destroy the node, where a truncating writer would have
///   written through it (or blocked) and left it in place;
/// - a destination Windows would silently mangle — a reserved
///   device name (`CON.mcr`, `nul.txt`), an alternate data
///   stream (`foo:bar.mcr`), a trailing space or dot stripped
///   to a different name (`foo.mcr `, `foo.mcr.`) — is refused
///   up front on Windows instead of reporting success for a
///   file never created under the spelled name (see
///   [`ensure_not_mangled_windows_write_path`]);
/// - a destination name near the filesystem's component-length
///   limit, which leaves no room for the tmp suffix beside it,
///   stages under a short name in the same directory instead of
///   failing the save (see [`create_atomic_tmp`]) — including
///   the read-only-directory case above, where the name-length
///   error would otherwise mask the permission refusal the
///   in-place fallback keys on.
pub fn write_file_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_file_atomic_with(path, bytes, &mut create_tmp_exclusive)
}

/// Create the atomic-write tmp sibling exclusively with `mode`
/// (unix) from the start — see the mode-window note in
/// [`write_file_atomic_core`].
fn create_tmp_exclusive(tmp: &Path, mode: u32) -> io::Result<fs::File> {
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(mode);
    }
    #[cfg(not(unix))]
    let _ = mode;
    opts.open(tmp)
}

/// True when both paths resolve to the same existing file — via a
/// different spelling, a symlink destination pointing back at the
/// source, or (unix) a hard link. Mirrors the COPY FILE command's
/// guard, repeated in [`copy_file_atomic`] because the hard-link
/// in-place fallback in [`write_file_atomic_core`] would otherwise
/// truncate the shared inode before reading it, emptying both
/// names.
fn same_existing_file(a: &Path, b: &Path) -> bool {
    if let (Ok(ca), Ok(cb)) = (fs::canonicalize(a), fs::canonicalize(b)) {
        if ca == cb {
            return true;
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(ma), Ok(mb)) = (fs::metadata(a), fs::metadata(b)) {
            if ma.dev() == mb.dev() && ma.ino() == mb.ino() {
                return true;
            }
        }
    }
    false
}

/// Copy `from` onto `to` with the same guarantees as
/// [`write_file_atomic`] — the COPY FILE command's writer. A plain
/// `fs::copy` truncates the destination before writing, so a full
/// disk (or crash) mid-copy destroys the old destination and leaves
/// a torn prefix in its place; it also stamps the SOURCE mode onto
/// an existing destination, silently widening a private 0600 file
/// to the source's 0644. Here the content streams into a tmp
/// sibling and renames over the destination only once complete and
/// synced: a failed copy leaves the old destination byte-for-byte
/// intact and no tmp litter. An existing destination keeps its own
/// permissions/xattrs (like overwriting through a truncating
/// writer); a fresh destination gets the source's permissions,
/// matching `fs::copy`. Symlinked destinations are followed,
/// read-only destinations error, and the hard-link / other-owned /
/// read-only-directory cases fall back in place exactly like
/// [`write_file_atomic`]'s in-place fallback (space-preflighted,
/// growth-first overwrite with snapshot rollback on failure,
/// destination permissions kept — not `fs::copy`, which
/// would stamp the source's mode onto the destination). Copying a file onto
/// itself (same spelling, symlink back to the source, hard link)
/// is a no-op.
pub fn copy_file_atomic(from: &Path, to: &Path) -> io::Result<()> {
    copy_file_atomic_stoppable(from, to, &|| false).map(|_| ())
}

/// [`copy_file_atomic`] polling the playback stop flag between
/// chunks (COPY FILE during playback). `Ok(true)` is a completed
/// copy; `Ok(false)` is a stop abort — the destination keeps its
/// old bytes (tmp removed, or the in-place snapshot rolled back)
/// and no partial copy is left where a later command could mistake
/// it for the finished file. A stop already set at entry copies
/// nothing, and a stop landing in the final phase (the closing
/// `sync_all`, permission restore, or just before the rename /
/// in-place fallback commits) still aborts; only a stop landing
/// after the rename itself — the commit point — counts as a
/// completed copy. The closing sync/rename syscalls themselves
/// cannot be interrupted on a hung mount; the checks bound the
/// damage to waiting for that one call, never to committing after
/// it. Real IO failures stay `Err` even when they race a stop
/// that our own check did not raise.
pub fn copy_file_atomic_stoppable(
    from: &Path,
    to: &Path,
    is_stopped: &dyn Fn() -> bool,
) -> io::Result<bool> {
    if is_stopped() {
        return Ok(false);
    }
    // A destination Windows would mangle is refused before the
    // same-file no-op below can pass it as success: copying
    // `src.mcr` onto its own stripped spelling `src.mcr ` never
    // creates the spelled file there. The shared core re-checks
    // (including the symlink-resolved target); this entry check
    // only closes the no-op bypass.
    ensure_not_mangled_windows_write_path(to)?;
    let aborted = AtomicBool::new(false);
    let source = open_regular_file(from, false)?;
    // Copying a file onto itself (same spelling, symlink back to
    // the source, or a hard link) is a no-op: the destination
    // already holds exactly the source bytes, and the in-place
    // hard-link fallback below would truncate them away.
    if same_existing_file(from, to) {
        return Ok(true);
    }
    let source_md = source.metadata().ok();
    #[cfg(unix)]
    let new_file_mode = {
        use std::os::unix::fs::PermissionsExt;
        source_md
            .as_ref()
            .map(|md| md.permissions().mode() & 0o7777)
            .unwrap_or(0o666)
    };
    #[cfg(not(unix))]
    let new_file_mode = 0o666;
    let fresh_permissions = source_md.as_ref().map(|md| md.permissions());
    let mut source = Some(source);
    let new_len = source_md.as_ref().map(|md| md.len());
    let result = write_file_atomic_core(
        to,
        new_file_mode,
        fresh_permissions.as_ref(),
        new_len,
        &mut create_tmp_exclusive,
        &mut |file| {
            let mut src = source
                .take()
                .expect("copy content writer runs at most once");
            copy_stream_stoppable(&mut src, file, is_stopped, &aborted)?;
            Ok(())
        },
        &mut |effective| copy_in_place_stoppable(from, effective, new_len, is_stopped, &aborted),
        &mut |tmp, effective| fs::rename(tmp, effective),
        Some((is_stopped, &aborted)),
    );
    match result {
        Ok(()) => Ok(true),
        // Only our own chunk check turns a failure into a silent
        // stop abort; a real IO error that merely races a stop
        // still surfaces.
        Err(_) if aborted.load(Ordering::SeqCst) => Ok(false),
        Err(e) => Err(e),
    }
}

/// [`write_file_atomic`] core with the tmp-file opener injected, so
/// tests can simulate a directory that refuses tmp creation (a
/// read-only directory) — chmod cannot reproduce that when the test
/// process runs as root. The opener also receives the creation mode
/// for the tmp sibling (unix): the existing file's mode when
/// replacing one, `0o666` for a first save.
fn write_file_atomic_with(
    path: &Path,
    bytes: &[u8],
    create_tmp: &mut dyn FnMut(&Path, u32) -> io::Result<fs::File>,
) -> io::Result<()> {
    write_file_atomic_with_rename(path, bytes, create_tmp, &mut |tmp, effective| {
        fs::rename(tmp, effective)
    })
}

/// [`write_file_atomic_with`] with the final rename also injected,
/// so tests can simulate a rename denied after the tmp was created
/// and synced (directory permission changed mid-save, destination
/// locked) — hard to reproduce deterministically on a real fs.
fn write_file_atomic_with_rename(
    path: &Path,
    bytes: &[u8],
    create_tmp: &mut dyn FnMut(&Path, u32) -> io::Result<fs::File>,
    rename_tmp: &mut dyn FnMut(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    write_file_atomic_core(
        path,
        0o666,
        None,
        Some(bytes.len() as u64),
        create_tmp,
        &mut |file| file.write_all(bytes),
        &mut |effective| write_bytes_in_place(effective, bytes),
        rename_tmp,
        None,
    )
}

/// Refuse to commit a save whose destination changed after it
/// was resolved/stat-ed at save start: the final link retargeted
/// (the rename would clobber the OLD target while success is
/// reported for a link now pointing at an untouched file), a
/// parent-directory link retargeted (the spelled tmp/rename
/// paths now resolve into a different directory), the existing
/// file replaced or deleted, a file appearing where none was
/// (the rename would clobber content nobody agreed to
/// overwrite), or — when the commit is a rename — a hard link
/// added meanwhile (the rename would strand the new name on the
/// old bytes; a retry writes in place). The caller removes the
/// tmp and surfaces the error; saving again overwrites the
/// current destination deliberately. Identity is unix
/// dev/ino; off unix the spelling/landing/presence checks
/// still apply.
fn ensure_destination_unchanged(
    path: &Path,
    effective: &Path,
    landing: &Option<PathBuf>,
    existing: &Option<fs::Metadata>,
    rename_commits: bool,
) -> io::Result<()> {
    let changed = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "{} changed while saving — save again to overwrite the current file",
                path.display()
            ),
        )
    };
    match resolve_symlink_target(path) {
        Ok(now) if now == effective => {}
        _ => return Err(changed()),
    }
    if &resolved_landing_path(path) != landing {
        return Err(changed());
    }
    let current = fs::metadata(effective).ok();
    match (existing, &current) {
        (None, None) => Ok(()),
        // Identity, not kind: a non-regular destination that
        // is still the judged node passes here and is refused
        // by the caller's own non-regular guard with its
        // clearer message.
        (Some(before), Some(now)) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if before.dev() != now.dev()
                    || before.ino() != now.ino()
                    || before.uid() != now.uid()
                {
                    return Err(changed());
                }
                if rename_commits && before.is_file() && before.nlink() == 1 && now.nlink() > 1 {
                    return Err(changed());
                }
            }
            #[cfg(not(unix))]
            let _ = (before, rename_commits);
            Ok(())
        }
        _ => Err(changed()),
    }
}

/// [`write_file_atomic`] / [`copy_file_atomic`] shared core:
/// `write_content` streams the new content into the tmp sibling
/// (any error — full disk, quota, a source that dies mid-copy —
/// removes the tmp and leaves the previous file intact);
/// `write_in_place` is the truncating fallback for the hard-link
/// and read-only-directory cases. `new_file_mode` /
/// `fresh_permissions` apply only when no file exists yet at the
/// destination (a first save gets `0666 & umask` with owner
/// read/write restored under an extreme umask; a fresh copy
/// gets the source's permissions). `stop` (COPY FILE during
/// playback) is re-checked at every commit point — before the
/// in-place fallback touches the destination and before the
/// rename lands the tmp — so a stop landing after the content
/// stream finished but before either commit still aborts with
/// the old destination intact instead of counting as copied;
/// the rename itself is the point of no return.
#[allow(clippy::too_many_arguments)]
fn write_file_atomic_core(
    path: &Path,
    new_file_mode: u32,
    fresh_permissions: Option<&fs::Permissions>,
    new_len: Option<u64>,
    create_tmp: &mut dyn FnMut(&Path, u32) -> io::Result<fs::File>,
    write_content: &mut dyn FnMut(&mut fs::File) -> io::Result<()>,
    write_in_place: &mut dyn FnMut(&Path) -> io::Result<()>,
    rename_tmp: &mut dyn FnMut(&Path, &Path) -> io::Result<()>,
    stop: Option<(&dyn Fn() -> bool, &AtomicBool)>,
) -> io::Result<()> {
    // True (with `aborted` raised) when playback stopped before
    // the next commit point.
    let stopped = || match stop {
        Some((is_stopped, aborted)) if is_stopped() => {
            aborted.store(true, Ordering::SeqCst);
            true
        }
        _ => false,
    };
    let abort_err = || io::Error::new(io::ErrorKind::Interrupted, "copy aborted: playback stopped");
    // A name Windows would mangle (a `CON.mcr` save or
    // `nul.txt` copy destination naming a device, a
    // `foo:bar.mcr` alternate data stream, a `foo.mcr `
    // trailing space stripped to a different name) is not the
    // spelled file there — refuse before the orphan sweep or
    // tmp staging can touch it (the tmp sibling carries the
    // same stem). The resolved target is checked too: a link
    // spelling can hide it.
    ensure_not_mangled_windows_write_path(path)?;
    let effective = resolve_symlink_target(path)?;
    ensure_not_mangled_windows_write_path(&effective)?;
    // Landing path with parent links resolved, pinned alongside
    // `effective` so a parent link retargeted mid-save is caught
    // before the commit (see [`ensure_destination_unchanged`]).
    let landing = resolved_landing_path(path);
    // Clean up a previous crash's orphan tmp for THIS destination
    // in the user's directory (the config-dir startup sweep never
    // sees it), once per destination per process.
    sweep_orphan_tmp_for_once(&effective);
    let existing = fs::metadata(&effective).ok();
    if let Some(md) = &existing {
        if !md.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is not a regular file", effective.display()),
            ));
        }
        if md.permissions().readonly() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("{} is read-only", effective.display()),
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            // Hard-linked, or owned by another user: the rename
            // would swap the inode — the other link keeps serving
            // the old content, and an other-owned file in a
            // writable directory (the shared-folder case) is
            // silently replaced by one WE own, locking its owner
            // out of writing it; when it was not writable by us at
            // all the save even succeeds where a truncating writer
            // would have raised PermissionDenied (the chown
            // carry-over cannot restore another user's ownership
            // unprivileged). Write in place instead, preserving
            // inode/owner/attributes exactly; a destination we
            // cannot write then errors from the in-place open.
            // SAFETY: geteuid has no preconditions.
            if md.nlink() > 1 || md.uid() != unsafe { libc::geteuid() } {
                if stopped() {
                    return Err(abort_err());
                }
                ensure_destination_unchanged(path, &effective, &landing, &existing, false)?;
                return write_in_place(&effective);
            }
        }
    }
    // Create the tmp with the existing file's mode from the start
    // (umask can only narrow it further; the set_permissions below
    // restores any bits umask stripped, before content lands).
    // Creating `0666 & umask` and chmod-ing afterwards left a
    // window where another local user could open the still-empty
    // tmp and keep that fd: permission checks happen at open, so
    // the later chmod to a private 0600 would not revoke their
    // read access to the content written afterwards.
    #[cfg(unix)]
    let tmp_mode = {
        use std::os::unix::fs::PermissionsExt;
        existing
            .as_ref()
            .map(|md| md.permissions().mode() & 0o7777)
            .unwrap_or(new_file_mode)
    };
    #[cfg(not(unix))]
    let tmp_mode = new_file_mode;
    // A near-limit destination name stages under the short name
    // instead of failing the save; a permission refusal from
    // that retry (read-only directory, masked by the name-length
    // error on the long name) still reaches the in-place
    // fallback below (see [`create_atomic_tmp`]).
    let (tmp, mut file) =
        match create_atomic_tmp(&effective, "tmp", &mut |tmp| create_tmp(tmp, tmp_mode)) {
            Ok(created) => created,
            Err(e)
                if e.kind() == io::ErrorKind::PermissionDenied
                    && existing.as_ref().is_some_and(|md| md.is_file()) =>
            {
                // Read-only directory, writable existing file (the
                // read-only-file case returned above): write in place.
                // Permissions/inode/xattrs are preserved by construction.
                if stopped() {
                    return Err(abort_err());
                }
                ensure_destination_unchanged(path, &effective, &landing, &existing, false)?;
                return write_in_place(&effective);
            }
            Err(e) => return Err(e),
        };
    // The tmp's real location, pinned now: if a parent link is
    // retargeted mid-save the spelled tmp path resolves into a
    // different directory, so cleanup through the spelling would
    // orphan the staged tmp (and could remove a same-named file
    // elsewhere). Removal goes through the pinned directory.
    let tmp_pinned = tmp
        .parent()
        .and_then(|dir| fs::canonicalize(dir).ok())
        .and_then(|dir| tmp.file_name().map(|name| dir.join(name)));
    let remove_tmp = || {
        let _ = fs::remove_file(tmp_pinned.as_deref().unwrap_or(&tmp));
    };
    if let Some(md) = &existing {
        // Restore any permission bits umask stripped at creation
        // BEFORE any content lands in the tmp (creation already used
        // the existing mode, so this only ever widens back to what
        // the user had — never exposes a private file). Best-effort:
        // content correctness must not fail on an attribute copy the
        // filesystem refuses.
        let _ = fs::set_permissions(&tmp, md.permissions());
        // Same carry-over for xattrs/ACL/ownership (Finder tags,
        // `user.*` attributes, ACLs): the rename replaces the
        // inode, so copy them onto the tmp before content lands.
        copy_file_attributes_best_effort(&effective, &tmp);
    } else if let Some(permissions) = fresh_permissions {
        // Fresh destination (a copy): restore any source-mode bits
        // umask stripped at creation, before content lands — the
        // tmp was created with that same mode, so this never widens
        // past what the source already exposed.
        let _ = fs::set_permissions(&tmp, permissions.clone());
    } else {
        // Fresh destination (a first save): the tmp was created
        // `0666 & umask`, so an extreme umask (`0777`, or `0277`
        // stripping owner write) minted it `0000`/`0400` and the
        // landed file was one its owner could not reopen or
        // re-save. Restore owner read/write through the open
        // handle before content lands, leaving the group/other
        // bits the umask allowed exactly as they are — this
        // never widens past `0666 & umask` for anyone but the
        // owner, and a typical umask's mode already has both
        // bits, so no chmod happens there. Best-effort like the
        // restores above.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(md) = file.metadata() {
                let mode = md.permissions().mode() & 0o7777;
                if mode & 0o600 != 0o600 {
                    let _ = file.set_permissions(fs::Permissions::from_mode(mode | 0o600));
                }
            }
        }
    }
    let write_result = write_content(&mut file).and_then(|()| file.sync_all());
    drop(file);
    if write_result.is_err() {
        remove_tmp();
        write_result?;
    }
    if let Some(md) = &existing {
        // Writing the content clears setuid/setgid bits the
        // attribute copy restored above (the kernel strips them on
        // write by a non-owner), so re-apply the existing mode once
        // the bytes are durable and before the rename lands it.
        let _ = fs::set_permissions(&tmp, md.permissions());
    } else if let Some(permissions) = fresh_permissions {
        let _ = fs::set_permissions(&tmp, permissions.clone());
    }
    // Final-phase stop: the content is durable in the tmp, but
    // the rename has not committed it yet — a stop landing during
    // the closing sync_all/permission restore still aborts with
    // the old destination intact and no tmp litter.
    if stopped() {
        remove_tmp();
        return Err(abort_err());
    }
    // Destination changed while the tmp was written (link or
    // parent link retargeted, file replaced/deleted/appeared,
    // hard link added): refuse instead of clobbering the old
    // target or the replacement and reporting success for a
    // path that no longer names the landed bytes.
    if let Err(e) = ensure_destination_unchanged(path, &effective, &landing, &existing, true) {
        remove_tmp();
        return Err(e);
    }
    match rename_tmp(&tmp, &effective) {
        Ok(()) => {
            // Same rename-durability guarantee as the JSON stores:
            // without it a power loss right after a reported-
            // successful Save could revert the macro to its previous
            // content (or lose a first save outright).
            sync_parent_dir(&effective);
            Ok(())
        }
        Err(e)
            if e.kind() == io::ErrorKind::PermissionDenied
                && existing.as_ref().is_some_and(|md| md.is_file()) =>
        {
            // Rename denied after the tmp landed (directory
            // permission changed mid-save, destination locked on
            // Windows) but the existing file itself is writable
            // (the read-only-file case returned above): fall back
            // in place, exactly like the read-only-directory tmp
            // creation denial. Other rename failures (cross-device,
            // full disk) must not degrade to a truncating write.
            // Space preflight while the synced tmp still exists: if
            // the growth cannot fit, fail with the old file intact
            // instead of tearing it on ENOSPC mid-overwrite.
            // A stop that landed during the failed rename attempt
            // aborts here instead of starting the in-place rewrite.
            if stopped() {
                remove_tmp();
                return Err(abort_err());
            }
            // Same changed-destination refusal as the rename
            // commit: the in-place fallback must not write the
            // old target after a retarget during the rename
            // attempt.
            if let Err(e) =
                ensure_destination_unchanged(path, &effective, &landing, &existing, false)
            {
                remove_tmp();
                return Err(e);
            }
            let old_len = existing.as_ref().map(|md| md.len()).unwrap_or(0);
            if let Err(e) = ensure_space_for_in_place(&effective, old_len, new_len) {
                remove_tmp();
                return Err(e);
            }
            remove_tmp();
            write_in_place(&effective)
        }
        Err(e) => {
            remove_tmp();
            Err(e)
        }
    }
}

// ---------------- per-key merge state (W4-H1) ----------------
//
// `Settings.Save` writes each value individually via registry
// `SetValue`, so the recorder, launcher and compiled-runner processes
// only ever write the values THEY touched — a stale in-memory copy
// cannot revert another process's edits. The JSON store is one file,
// so we reproduce that granularity with a per-path snapshot: the last
// `Settings` document this process loaded (or last wrote). On save we
// diff the current in-memory settings against that snapshot and overlay
// ONLY the changed keys onto the freshly-read on-disk document.
//
// Snapshot = the serialized settings document (same shape
// [`settings_to_json_map`] produces, `Window*` `-1` keys already
// omitted). It deliberately stores OUR serialization — not the raw disk
// bytes — so "changed" means "this process's value differs from what it
// last knew", which is exactly the set of `SetValue` calls C# would
// have made.

type SettingsDocument = serde_json::Map<String, serde_json::Value>;

/// Per-path load snapshot: our serialized document plus the raw
/// garbage values load sanitized away (see
/// [`garbage_settings_values`]), so the next save can heal them.
struct SettingsSnapshot {
    doc: SettingsDocument,
    garbage: SettingsDocument,
    /// Canonical keys to materialize when a case-variant spelling
    /// heals away and the canonical key is still absent (see
    /// [`garbage_settings_values`]).
    heal_insert: SettingsDocument,
}

static SETTINGS_SNAPSHOTS: Mutex<Option<HashMap<PathBuf, SettingsSnapshot>>> = Mutex::new(None);

fn settings_snapshots() -> std::sync::MutexGuard<'static, Option<HashMap<PathBuf, SettingsSnapshot>>>
{
    // A poisoned lock just means a previous holder panicked mid-update;
    // the map contents stay valid, so recover rather than propagate.
    SETTINGS_SNAPSHOTS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Stable identity for the snapshot map, independent of whether the
/// file exists yet. The previous `canonicalize(path).unwrap_or(raw)`
/// split the key across the file's creation: a first-run load (file
/// absent) recorded the snapshot under the raw path, but once another
/// process created the file the save looked it up under the
/// canonical path — always different on Windows (`\\?\` prefix), and
/// different anywhere the config dir is reached through a symlink —
/// missed, and fell back to a whole-document overwrite that reverted
/// the other process's edits (U3, audit pivot 2026-12-13).
///
/// So canonicalize only the PARENT chain (its nearest existing
/// ancestor, with the not-yet-created tail appended lexically) and
/// append the file name verbatim: the key is the same before and
/// after creation, and different spellings of the same directory
/// still share one snapshot. The final component is never resolved,
/// so a symlinked `settings.json` also keeps one key.
fn snapshot_key(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        match std::env::current_dir() {
            Ok(cwd) => cwd.join(path),
            Err(_) => return path.to_path_buf(),
        }
    };
    let Some(file_name) = absolute.file_name().map(|n| n.to_os_string()) else {
        return absolute;
    };
    let parent = absolute.parent().unwrap_or_else(|| Path::new(""));
    // Walk up to the nearest ancestor that exists and canonicalize
    // that; the missing tail (config dir not created yet) is appended
    // back lexically, resolving `.`/`..` against the accumulated path.
    let mut ancestor = parent;
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut key = loop {
        match fs::canonicalize(ancestor) {
            Ok(canon) => break canon,
            Err(_) => match (ancestor.parent(), ancestor.file_name()) {
                (Some(up), Some(name)) => {
                    tail.push(name.to_os_string());
                    ancestor = up;
                }
                _ => break parent.to_path_buf(),
            },
        }
    };
    for component in tail.iter().rev() {
        if component == ".." {
            key.pop();
        } else if component != "." {
            key.push(component);
        }
    }
    key.push(file_name);
    key
}

/// Record `settings` as this process's last-known document for `path`.
fn record_settings_snapshot(
    path: &Path,
    settings: &Settings,
    garbage: SettingsDocument,
    heal_insert: SettingsDocument,
) {
    if let Ok(doc) = settings_to_json_map(settings) {
        settings_snapshots()
            .get_or_insert_with(HashMap::new)
            .insert(
                snapshot_key(path),
                SettingsSnapshot {
                    doc,
                    garbage,
                    heal_insert,
                },
            );
    }
}

/// Drop the snapshot for `path` — used by the Windows registry-import
/// path, which writes settings this process never loaded and must not
/// diff against a stale snapshot.
#[allow(dead_code)] // called only from the #[cfg(windows)] import branch
fn clear_settings_snapshot(path: &Path) {
    if let Some(map) = settings_snapshots().as_mut() {
        map.remove(&snapshot_key(path));
    }
}

/// Serialize `settings` to the JSON object written on save — all fields
/// PascalCase, with the `Window*` `-1` unset sentinel omitted (absent =
/// centred `GetValue` default; a stored `-1` would clamp to 0 — audit
/// F1). Shared by the save path and the snapshot diff so both compare
/// identical shapes.
fn settings_to_json_map(settings: &Settings) -> io::Result<SettingsDocument> {
    let mut value = serde_json::to_value(settings)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if let serde_json::Value::Object(map) = &mut value {
        for key in ["WindowTop", "WindowLeft", "WindowWidth", "WindowHeight"] {
            if map.get(key).and_then(serde_json::Value::as_i64) == Some(-1) {
                map.remove(key);
            }
        }
        return Ok(std::mem::take(map));
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "settings did not serialize to a JSON object",
    ))
}

/// The current on-disk document as a raw JSON object. Foreign keys are
/// preserved verbatim — in C# the same registry key also holds `Email`/
/// `Code`, `Hotkey{n}*`, `RecentFile{n}` etc., and per-value `SetValue`
/// never deletes them, so neither do we. Missing, unreadable, corrupt
/// or non-object content yields an empty map (the merge then writes
/// every known key, same as the pre-merge whole-file save).
fn read_settings_document(path: &Path) -> SettingsDocument {
    let Ok(text) = read_store_text(path) else {
        return SettingsDocument::new();
    };
    match parse_store_value(&text) {
        Some(serde_json::Value::Object(map)) => map,
        _ => SettingsDocument::new(),
    }
}

/// Merge `ours` (this process's serialized settings) into the current
/// on-disk document, per key:
///
/// - **changed since this process's last load** (`ours` differs from
///   the recorded snapshot) -> our value wins. Per-key last-writer-wins
///   is the `SetValue` analogue: two processes editing DIFFERENT keys
///   no longer lose each other's writes.
/// - **unchanged** -> keep the file's CURRENT value verbatim, even when
///   it differs from ours — that difference means another process wrote
///   the key after we loaded, and C# would not have overwritten it
///   either (we never called the setter). Absence is kept absent too:
///   a store/key deleted after our load (the user's reset-to-defaults)
///   must not be resurrected from our stale in-memory copy by an
///   unrelated save. Known limitation shared with
///   C#: if WE changed a key and another process changed it later, the
///   later write wins only until our next save of that same key.
/// - **absent from `ours` but present in the snapshot** — a `Window*`
///   geometry field reset to the `-1` "unset" sentinel — -> the key is
///   REMOVED from the merged document. This is the JSON encoding of
///   "the value is not stored" (absent keys reload as unset/centred;
///   a literal `-1` would clamp to 0 — audit F1). C# has no unset
///   operation (`SetValue` only writes), so deletion is a deliberate,
///   documented divergence required by our sentinel encoding; it only
///   ever removes keys THIS process changed.
/// - **garbage raw value from load** (clamped/reset/wrong-typed/
///   migrated at load, see [`garbage_settings_values`]) -> healed to
///   our value (or removed, for an unset `Window*`) while the file
///   still holds that exact raw value; a foreign rewrite or deletion
///   after load wins instead.
/// - **no snapshot** (this process never loaded the file — e.g. a
///   first-run save or the registry import) -> write every known key,
///   preserving foreign keys already on disk. Same coverage as the old
///   whole-file write for the settings schema.
fn merge_settings_document(path: &Path, ours: &SettingsDocument) -> SettingsDocument {
    let mut merged = read_settings_document(path);
    let snapshots = settings_snapshots();
    let snapshot = snapshots
        .as_ref()
        .and_then(|map| map.get(&snapshot_key(path)));
    match snapshot {
        Some(snapshot) => {
            for (key, value) in ours {
                // Write only when the value changed since our last
                // load. A key absent from the file stays absent when
                // we did not change it: absence is meaningful — the
                // user deleted the store (or the key) to reset to
                // defaults, or a foreign writer produced a partial
                // document whose missing keys reload as defaults
                // anyway. Materializing our stale in-memory value
                // here silently undid that reset on the next
                // unrelated save (toolbar toggle, geometry on close).
                if snapshot.doc.get(key) != Some(value) {
                    merged.insert(key.clone(), value.clone());
                }
            }
            // Keys we unset since the snapshot (Window* -1 omission):
            // remove them so "unset" round-trips as absent.
            for key in snapshot.doc.keys() {
                if !ours.contains_key(key) {
                    merged.remove(key);
                }
            }
            // Heal garbage raw values load sanitized away, while the
            // file still holds exactly that raw value. A foreign
            // rewrite (merged differs from the raw garbage) or
            // deletion (key absent) after load wins.
            let mut variant_healed: Vec<String> = Vec::new();
            for (key, raw) in &snapshot.garbage {
                // Respelled is not rewritten: a foreign writer
                // changing only the garbage value's numeric
                // spelling (`1000` -> `1e3`) has not edited the
                // value, so the heal still applies; a different
                // value (or a deletion) wins as before.
                if merged
                    .get(key)
                    .is_some_and(|current| json_values_equal(current, raw))
                {
                    // Garbage holds case-variant and recognized
                    // padded spellings; both heal the same way.
                    let variant_canonical = canonical_settings_key(key)
                        .map(str::to_string)
                        .or_else(|| padded_known_key(key, canonical_settings_keys()));
                    match variant_canonical.as_deref() {
                        // Variant spelling: remove it; the
                        // canonical key is materialized below
                        // when it was absent at load and is still
                        // absent (a canonical key written or
                        // deleted after load wins).
                        Some(canonical) if canonical != key.as_str() => {
                            merged.remove(key);
                            variant_healed.push(canonical.to_string());
                        }
                        _ => match ours.get(key) {
                            Some(value) => {
                                merged.insert(key.clone(), value.clone());
                            }
                            None => {
                                merged.remove(key);
                            }
                        },
                    }
                }
            }
            for canonical in snapshot.heal_insert.keys() {
                if variant_healed.contains(canonical) && !merged.contains_key(canonical) {
                    if let Some(value) = ours.get(canonical) {
                        merged.insert(canonical.clone(), value.clone());
                    }
                }
            }
        }
        None => {
            // Every known key is written below, so a case-variant
            // spelling already on disk would become a stale
            // shadow of the canonical key; drop it (the original
            // document is `.bak`-preserved by the lossy check).
            // Genuinely foreign keys stay verbatim.
            let padded = unambiguous_padded_keys(
                merged.keys().map(String::as_str),
                canonical_settings_keys(),
            );
            merged.retain(|key, _| {
                !padded.contains_key(key)
                    && canonical_settings_key(key).is_none_or(|canonical| canonical == key)
            });
            for (key, value) in ours {
                merged.insert(key.clone(), value.clone());
            }
        }
    }
    merged
}

/// Cross-process save lock for the settings store (`<path>.lock`,
/// `create_new` arbitration). The per-key merge is a
/// read-modify-rename: recorder and launcher both write
/// `settings.json`, and two saves landing together would let the
/// last rename win the WHOLE file, losing the other process's
/// changed keys — the per-value registry `SetValue` writes this
/// merge emulates had no such race. The lock is held only across
/// merge+write+snapshot (milliseconds), so contention is a brief
/// spin, never a hang: a lock older than the stale threshold is
/// broken (its holder crashed mid-save) — by mtime age, or by
/// continuous observation of the same lock file for the whole
/// threshold, so a leftover whose mtime lies in the future
/// (clock stepped back, restored backup) is breakable too
/// instead of spinning every save to the deadline unlocked.
/// A lock that cannot be created at all (read-only config
/// dir), a non-regular entry at
/// the lock path (never a live holder), or a stale lock that
/// cannot be removed degrades to the unlocked save so the real
/// write error still surfaces, and a hard deadline caps the wait.
/// The file carries a unique token so a holder whose lock was
/// stale-broken never deletes the next holder's lock.
struct SettingsSaveLock {
    path: PathBuf,
    token: String,
    held: bool,
}

/// Identity of the entry currently at the lock path, for
/// telling "the same lock file, still there" apart from "the
/// holder released and a new holder created a fresh lock"
/// while waiting. Content is the token when readable (unique
/// per acquisition); the metadata fields cover an unreadable
/// lock. Two successive holders could in principle reuse an
/// inode with the same timestamps and an unreadable token —
/// that residual only matters inside one stale window and is
/// no weaker than the mtime-only check it supplements.
#[derive(Clone, PartialEq, Eq)]
struct SettingsSaveLockIdentity {
    len: u64,
    modified: Option<std::time::SystemTime>,
    created: Option<std::time::SystemTime>,
    content: Option<Vec<u8>>,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
}

fn settings_save_lock_identity(path: &Path, md: &fs::Metadata) -> SettingsSaveLockIdentity {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    SettingsSaveLockIdentity {
        len: md.len(),
        modified: md.modified().ok(),
        created: md.created().ok(),
        // Bounded, like the drop's token check: a foreign
        // oversized file at the lock path must not be read
        // whole on every spin iteration. A real token is
        // far under this cap.
        content: read_settings_save_lock_content(path, 512),
        #[cfg(unix)]
        dev: md.dev(),
        #[cfg(unix)]
        ino: md.ino(),
    }
}

/// Bounded read of the lock file's content, or `None` when it
/// cannot be read as a regular file. Never blocks on a
/// swapped-in FIFO/device and never loads more than `cap`
/// bytes (see [`settings_save_lock_is_ours`]).
fn read_settings_save_lock_content(path: &Path, cap: u64) -> Option<Vec<u8>> {
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NONBLOCK);
    }
    let file = opts.open(path).ok()?;
    if !file.metadata().is_ok_and(|md| md.is_file()) {
        return None;
    }
    let mut content = Vec::new();
    file.take(cap).read_to_end(&mut content).ok()?;
    Some(content)
}

fn acquire_settings_save_lock(path: &Path) -> SettingsSaveLock {
    acquire_settings_save_lock_within(
        path,
        std::time::Duration::from_secs(5),
        std::time::Duration::from_secs(10),
    )
}

fn acquire_settings_save_lock_within(
    path: &Path,
    stale_after: std::time::Duration,
    wait_budget: std::time::Duration,
) -> SettingsSaveLock {
    static LOCK_COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut lock_os = path.as_os_str().to_os_string();
    lock_os.push(".lock");
    let lock_path = PathBuf::from(lock_os);
    let token = format!(
        "{}.{:x}.{}",
        std::process::id(),
        LOCK_COUNTER.fetch_add(1, Ordering::Relaxed),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    // A lock path that is a live store's landing path — this
    // store symlinked onto its own `.lock` slot, or a sibling
    // store landing there — holds that store, not a lock:
    // creating the lock would mint the store's file with a
    // token in it, and stale-removing it would delete the
    // store's only copy before the merge ever reads it.
    // Proceed unlocked, like every other lock failure.
    if live_store_landing_keys(path).contains(&snapshot_key(&lock_path)) {
        return SettingsSaveLock {
            path: lock_path,
            token,
            held: false,
        };
    }
    let deadline = std::time::Instant::now() + wait_budget;
    // The lock file currently being waited on and since when
    // this call first saw it. A future mtime (clock stepped
    // back after the holder crashed, a restored backup, a
    // touched file) makes `mtime.elapsed()` an error, which
    // the mtime-age check below reads as age zero — such a
    // leftover never went stale, so every save spun the full
    // deadline, proceeded unlocked, and left it in place for
    // the next save. Continuous observation of the SAME lock
    // file for the whole stale threshold is the same proof of
    // abandonment the mtime age gives: a live holder finishes
    // in milliseconds and its file disappears, resetting the
    // window via the identity change, so mutual exclusion for
    // a genuinely held lock — future mtime or not — is kept
    // for exactly as long as the mtime check kept it.
    let mut observed: Option<(SettingsSaveLockIdentity, std::time::Instant)> = None;
    loop {
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            // Owner-only at creation, like the instance lock:
            // the token is this process's release credential.
            opts.mode(0o600);
        }
        match opts.open(&lock_path) {
            Ok(mut file) => {
                // `create_new` succeeded, so this call minted
                // the file — but the requested `0600` is masked
                // by the process umask, so under an extreme
                // umask (`0777`, or `0277` stripping owner
                // write) it landed `0000`/`0400`. The token
                // write below still lands through this fd, yet
                // a `0000` lock can never be read back by the
                // drop's token check, so it was left behind and
                // every later save spun to the stale threshold.
                // Heal only this self-created file back to
                // exactly `0600` through its fd (group/other
                // were never granted, so nothing is widened);
                // an existing entry never reaches this branch
                // and keeps its mode untouched. Best-effort: a
                // chmod failure must not turn a held lock into
                // an unlocked save.
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if file
                        .metadata()
                        .is_ok_and(|md| md.permissions().mode() & 0o777 != 0o600)
                    {
                        let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
                    }
                }
                let _ = file.write_all(token.as_bytes());
                return SettingsSaveLock {
                    path: lock_path,
                    token,
                    held: true,
                };
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                // A live holder's lock is the regular file
                // `create_new` made above. Anything else at the
                // lock path — a directory, FIFO or symlink
                // (dangling included) left by a sync tool or a
                // stray mkdir — can never be a live holder, so
                // proceed unlocked at once instead of waiting
                // for it to go stale and then failing to remove
                // it forever. `symlink_metadata`, so a symlink
                // is judged as itself, not its target.
                let entry = fs::symlink_metadata(&lock_path);
                if entry.as_ref().is_ok_and(|md| !md.file_type().is_file()) {
                    break;
                }
                // Break a stale lock (holder crashed mid-save; a
                // live holder finishes in milliseconds, far under
                // the threshold even on a slow disk). A stale
                // lock that cannot be removed (another user's
                // entry in a shared/sticky directory, an
                // immutable file) degrades to the unlocked save
                // like every other lock failure — retrying the
                // removal would spin without ever reaching the
                // deadline check below.
                let identity = entry
                    .as_ref()
                    .ok()
                    .map(|md| settings_save_lock_identity(&lock_path, md));
                let now = std::time::Instant::now();
                let observed_since = match (&observed, &identity) {
                    (Some((seen, since)), Some(current)) if seen == current => *since,
                    _ => {
                        observed = identity.clone().map(|id| (id, now));
                        now
                    }
                };
                let stale = entry
                    .and_then(|md| md.modified())
                    .map(|mtime| mtime.elapsed().unwrap_or_default() > stale_after)
                    .unwrap_or(false)
                    || (identity.is_some() && now.duration_since(observed_since) > stale_after);
                if stale {
                    // Re-verify the entry is still the lock
                    // judged stale before removing it: the
                    // holder may have released and a new holder
                    // created a fresh lock since the metadata
                    // read above, and removing that one would
                    // break a live holder. A changed (or
                    // vanished) entry restarts the observation
                    // window instead.
                    let current = fs::symlink_metadata(&lock_path)
                        .ok()
                        .filter(|md| md.file_type().is_file())
                        .map(|md| settings_save_lock_identity(&lock_path, &md));
                    if current != identity {
                        observed = current.map(|id| (id, std::time::Instant::now()));
                        continue;
                    }
                    match fs::remove_file(&lock_path) {
                        Ok(()) => continue,
                        // The holder released it between the
                        // metadata read and the removal: retry
                        // the create.
                        Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                        Err(_) => break,
                    }
                }
                if std::time::Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            // Cannot create the lock (permissions, missing dir):
            // proceed unlocked — the write below surfaces the real
            // error, and locking must never become a new failure
            // mode for saving settings.
            Err(_) => break,
        }
    }
    SettingsSaveLock {
        path: lock_path,
        token,
        held: false,
    }
}

/// Whether the entry at `path` is still our lock file: a regular
/// file holding exactly `token`. The check must never hang or
/// grow without bound — the lock file can be replaced while the
/// save runs (a sync tool, a stray cleanup), and reading the
/// replacement back whole would block forever on a swapped-in
/// FIFO/device (or a symlink to one) and load a huge regular
/// replacement into memory just to compare it against a token
/// of known length. On unix the open is non-blocking so even a
/// swap landing between any metadata check and the open cannot
/// park it; the opened fd is then judged regular before a
/// bounded read of at most `token.len() + 1` bytes (the extra
/// byte is what distinguishes "exactly the token" from "the
/// token plus a tail"). Anything else — missing, non-regular,
/// unreadable, different content — is not ours and is left in
/// place, exactly as a mismatched token was before.
fn settings_save_lock_is_ours(path: &Path, token: &str) -> bool {
    read_settings_save_lock_content(path, token.len() as u64 + 1)
        .is_some_and(|content| content == token.as_bytes())
}

impl Drop for SettingsSaveLock {
    fn drop(&mut self) {
        if self.held && settings_save_lock_is_ours(&self.path, &self.token) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Write `settings` to `path` as compact JSON (same shape as C#
/// `JsonSerializer.Serialize(new SettingsData { .. })`), merged
/// per-key against the current file contents — see
/// [`merge_settings_document`] for the W4-H1 semantics. Still atomic
/// via [`write_json_atomic`]; the merge only changes WHICH keys land in
/// the document, not how it is written. The whole
/// merge+write+snapshot runs under [`acquire_settings_save_lock`] so
/// a concurrent recorder/launcher save cannot clobber this one's
/// changed keys (or vice versa).
pub fn save_settings_to(path: &Path, settings: &Settings) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        ensure_config_dir(dir)?;
    }
    preserve_store_before_save(path, StoreShape::Object, settings_document_is_lossy);
    let _save_lock = acquire_settings_save_lock(path);
    // Sanitize a clone before serializing: load already clamps
    // hand-edited garbage, but an in-memory value set after load
    // (geometry write-back on a minimized/degenerate window, a
    // draft field outside its spin range) would otherwise be
    // written verbatim — the app minting the very `WindowWidth: 0`
    // / `PlaybackSpeed: 1000` garbage keys the next load then has
    // to heal. Only the serialized form is clamped; the caller's
    // in-memory `Settings` is untouched, and every value the UI
    // can represent passes through unchanged, so the per-key merge
    // diff below sees exactly the representable document.
    let mut sanitized = settings.clone();
    sanitize_loaded_settings(&mut sanitized);
    let ours = settings_to_json_map(&sanitized)?;
    let merged = merge_settings_document(path, &ours);
    let json = serde_json::to_string(&serde_json::Value::Object(merged))
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    // The writer's race re-check is told this is the settings
    // store, so a merged document preserving an `Email`/`Code`
    // foreign pair is judged as settings by identity, not by
    // the ambiguous payload signature (the license save's
    // mirror image).
    write_json_atomic_within(path, &json, Some(WriterStoreContext::Settings))?;
    // The file now holds `merged`; our last-known document is OUR
    // serialization (`ours`), NOT `merged` — unchanged keys may carry
    // foreign values we must keep deferring to on the next save. This
    // also makes a save->revert->save sequence write the reverted value
    // (the first save moved the snapshot forward).
    settings_snapshots()
        .get_or_insert_with(HashMap::new)
        .insert(
            snapshot_key(path),
            SettingsSnapshot {
                doc: ours,
                garbage: SettingsDocument::new(),
                heal_insert: SettingsDocument::new(),
            },
        );
    Ok(())
}

/// Clamp hand-edited / foreign-store values to the ranges the UI can
/// represent, on every load path (JSON + registry import). Without
/// this, a stored `PlaybackSpeed` of e.g. 1000 makes
/// `speed_coefficient()` astronomically large (inf at i32::MAX), so
/// every DELAY saturates to ~24 days and playback wedges; a negative
/// `NumberOfPlaybacks` makes Play silently run zero passes (and must
/// NOT clamp to 0 — 0 is the deliberate "infinite" value, so garbage
/// negatives reset to the default 1 instead); garbage
/// modifier bits make two visibly identical chords compare unequal in
/// the Settings duplicate check; a hotkey VK outside the byte range
/// (e.g. 999999) can never register and renders as a truncated chord
/// ("Ctrl+"), so it drops to unbound — as do the LWin/RWin codes
/// 91/92, which the capture control renders as "None" (modifiers
/// included) and can never produce (a bare Win press captures as
/// the Win modifier), yet a stored 91/92 armed the Win key itself:
/// an invisible binding. Other in-range values (everything the
/// app itself writes: speed 0..=9, playbacks 0..=99999, modifier
/// flags Alt|Control|Shift|Win, VK 0..=255 incl. OEM codes) pass
/// through untouched.
fn sanitize_loaded_settings(settings: &mut Settings) {
    settings.playback_speed = settings.playback_speed.clamp(0, 9);
    // Same 50..=300 range the Settings spin and `ui_scale_factor`
    // clamp to — sanitize here too so the in-memory (and next saved)
    // value is the representable one, not hand-edited garbage.
    settings.ui_scale_percent = settings.ui_scale_percent.clamp(50, 300);
    // 0 = infinite is a deliberate stored value and passes through;
    // a negative is garbage that ran zero passes in the specified
    // loop — clamping it to 0 would turn that into infinite
    // playback, so reset it to the default single pass.
    settings.number_of_playbacks = if settings.number_of_playbacks < 0 {
        1
    } else {
        settings.number_of_playbacks.min(99_999)
    };
    for mods in [
        &mut settings.abort_play_key_mod,
        &mut settings.pause_play_key_mod,
        &mut settings.record_key_mod,
        &mut settings.step_by_step_play_key_mod,
        &mut settings.abort_rec_key_mod,
    ] {
        mods.0 &= 0xF;
    }
    // Hotkey VKs are byte codes (0 = unbound). Anything outside
    // 0..=255 is hand-edited garbage: registration can only fail on
    // it and the chord label truncates to the modifier prefix
    // ("Ctrl+"). The LWin/RWin codes 91/92 are the same class: the
    // Settings capture control renders them as "None" and capture
    // can never produce them (a bare Win/Super/Command press is
    // the Win modifier), yet registration armed the Win key
    // itself — invisible in Settings and unclearable there. Drop
    // either to unbound — "(none)", registration skips it, and the
    // garbage-heal merge rewrites the stored value on the next
    // save (the lossy-document check preserves the original store
    // as `.bak`). Modifiers stay: they are masked above and a
    // later capture overwrites the whole chord anyway.
    for vk in [
        &mut settings.abort_play_key,
        &mut settings.pause_play_key,
        &mut settings.record_key,
        &mut settings.step_by_step_play_key,
        &mut settings.abort_rec_key,
    ] {
        if !(0..=255).contains(vk) || *vk == 91 || *vk == 92 {
            *vk = 0;
        }
    }
    // Window size: `-1` is the unset sentinel and plausible stored
    // sizes pass through, but 0/other negatives would collapse the
    // client to 1px at apply time and absurd values (i32::MAX from a
    // corrupt/hand-edited store) ask the WM/renderer for a gigantic
    // surface — no desktop clamps that to something usable. Reset
    // unusable sizes to unset so the 900x700 default applies. The
    // cap is the X11 16-bit coordinate limit; every real window
    // (incl. multi-monitor spans) fits under it.
    for size in [&mut settings.window_width, &mut settings.window_height] {
        if *size != -1 && !(1..=32_767).contains(size) {
            *size = -1;
        }
    }
    // Window origin: `-1` is the unset sentinel (a STORED -1 was
    // already rewritten to 0 by `normalize_stored_window_origin` /
    // `stored_window_origin`, so -1 here means "never stored" and
    // must survive), but any other negative is a position the
    // apply-time getter (`csharp_window_origin`) clamps to 0
    // unconditionally — the specified `WindowTop`/`WindowLeft`
    // getters clamp every stored `<0` to 0. Normalizing here is
    // therefore apply-identical, and it lets the garbage-heal merge
    // rewrite a hand-edited `WindowLeft: -99999` instead of carrying
    // it in the file (and in memory) forever. Positive origins pass
    // raw: whether one is off-screen depends on the working area,
    // which only the apply-time getter knows.
    for origin in [&mut settings.window_top, &mut settings.window_left] {
        if *origin < -1 {
            *origin = 0;
        }
    }
}

/// Specified migration: a stored
/// `PausePlayKey == 19` (Pause/Break) is reset to `P` + Ctrl.
fn apply_pause_play_key_migration(settings: &mut Settings) {
    if settings.pause_play_key == 19 {
        settings.pause_play_key = 0x50; // P
        settings.pause_play_key_mod = HotkeyModifiers::CONTROL;
    }
}

// ---------------- recent files ----------------

/// Recent files in menu order (`RecentFile1..5`). Missing or corrupt
/// storage yields an empty list; entries beyond [`MAX_RECENT_FILES`] are
/// dropped.
pub fn load_recent_files() -> Vec<PathBuf> {
    load_recent_files_within(
        recent_canonicalize_deadline(),
        &RECENT_CANONICALIZE_REGISTRY,
        &recent_fs_canonicalizer(),
    )
}

fn load_recent_files_within(
    deadline: Instant,
    registry: &RecentCanonicalizeRegistry,
    canonicalize: &RecentCanonicalizer,
) -> Vec<PathBuf> {
    sweep_config_dir_orphans_once();
    match recent_path() {
        Some(path) => {
            // Same shadowing guard as `load_settings`/`load_license`: a
            // present-but-corrupt recent.json must not hide valid HKCU
            // `RecentFile1..5` values forever.
            // Lenient-parse aware (ftx): element-level damage no longer
            // makes the file "corrupt" — only a missing file or a
            // non-array top level does, matching what
            // `load_recent_files_from` can actually recover.
            #[cfg(windows)]
            let registry_shadowed = match read_store_text(&path) {
                Ok(text) => parse_store_value(&text).map_or(true, |v| !v.is_array()),
                Err(_) => true,
            };
            #[cfg(windows)]
            if registry_shadowed {
                // Same cleanup as the JSON load — the registry values
                // are just as hand-editable, and returning them raw
                // let duplicates/blank rows into the menu (and into
                // the JSON written below).
                let files = clean_recent_files_within(
                    import_windows_registry_recent_files(),
                    deadline,
                    registry,
                    canonicalize,
                    false,
                );
                if !files.is_empty() {
                    // Already cleaned above; write directly so the
                    // shared deadline is not spent re-keying them.
                    let _ = write_recent_files_to_within(
                        &path,
                        &files,
                        deadline,
                        registry,
                        canonicalize,
                    );
                    record_recent_snapshot(&path, &files, &files);
                    return files;
                }
            }
            load_recent_files_from_within(&path, deadline, registry, canonicalize)
        }
        None => Vec::new(),
    }
}

pub fn load_recent_files_from(path: &Path) -> Vec<PathBuf> {
    load_recent_files_from_within(
        path,
        recent_canonicalize_deadline(),
        &RECENT_CANONICALIZE_REGISTRY,
        &recent_fs_canonicalizer(),
    )
}

fn load_recent_files_from_within(
    path: &Path,
    deadline: Instant,
    registry: &RecentCanonicalizeRegistry,
    canonicalize: &RecentCanonicalizer,
) -> Vec<PathBuf> {
    let (files, raw) = read_recent_files_from_within(path, deadline, registry, canonicalize);
    // The merge base for the next save (see
    // [`merge_recent_files`]): what this process last knew the
    // store to hold, so a save can tell its own delta apart
    // from entries another writer added since.
    record_recent_snapshot(path, &files, &raw);
    files
}

/// The cleaned list currently on disk at `path` plus the raw
/// decodable spellings it was cleaned from, without touching
/// the merge snapshot — the load path records both, the save
/// merge only reads the cleaned list.
fn read_recent_files_from_within(
    path: &Path,
    deadline: Instant,
    registry: &RecentCanonicalizeRegistry,
    canonicalize: &RecentCanonicalizer,
) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let Ok(text) = read_store_text(path) else {
        return (Vec::new(), Vec::new());
    };
    // Lenient per-element parse: the previous whole-document
    // deserialize let ONE undecodable element drop the entire
    // list (`unwrap_or_default` -> empty). Keep the decodable
    // elements instead — the same blast-radius fix as
    // `parse_settings_lenient` (w10-settings-lenient-siblings-ftx).
    let raw: Vec<PathBuf> = parse_store_value(&text)
        .and_then(|v| v.as_array().cloned())
        .map(|arr| arr.iter().filter_map(recent_entry_from_json).collect())
        .unwrap_or_default();
    let files = clean_recent_files_within(raw.clone(), deadline, registry, canonicalize, false);
    (files, raw)
}

/// JSON spelling of one recent entry. UTF-8 paths keep the
/// historical plain-string form, so existing stores load
/// unchanged and ordinary entries never change format. A
/// non-UTF-8 path (legal on Unix; an unpaired surrogate in a
/// Windows name) cannot be a JSON string without mangling, so
/// it is stored as a platform-tagged unit array —
/// `{"unix": [<bytes>]}` on Unix, `{"windows": [<UTF-16
/// units>]}` on Windows — the same encoding the launcher
/// hotkey store uses, round-tripping verbatim on the platform
/// that wrote it. A foreign tag (a store synced from another
/// OS) does not decode here: the lenient load drops that entry
/// and the lossy-store guard `.bak`-preserves the original
/// before any save, rather than guessing at another
/// platform's encoding or recording a U+FFFD-mangled namesake.
fn recent_entry_to_json(path: &Path) -> serde_json::Value {
    if let Some(text) = path.to_str() {
        return serde_json::Value::String(text.to_string());
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        serde_json::json!({ "unix": path.as_os_str().as_bytes() })
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let units: Vec<u16> = path.as_os_str().encode_wide().collect();
        serde_json::json!({ "windows": units })
    }
    #[cfg(not(any(unix, windows)))]
    {
        // No non-UTF-8 path model on other platforms; the lossy
        // spelling is the best available (unreachable in
        // practice: `to_str` above already handled every
        // representable name).
        serde_json::Value::String(path.to_string_lossy().into_owned())
    }
}

/// Upper bound on a tagged entry's unit count — far above any
/// real path, so a hand-edited pathological array cannot make
/// load allocate unboundedly.
const MAX_RECENT_ENTRY_UNITS: usize = 1 << 20;

/// Inverse of [`recent_entry_to_json`]: `None` for a
/// wrong-typed value, a foreign platform tag, or an
/// over-long/garbage unit array.
fn recent_entry_from_json(value: &serde_json::Value) -> Option<PathBuf> {
    if let Some(text) = value.as_str() {
        return Some(PathBuf::from(text));
    }
    let map = value.as_object()?;
    if map.len() != 1 {
        return None;
    }
    // A padded platform tag (`{" unix ": [...]}`) is the same
    // tag hand-edited; the lone key cannot be ambiguous.
    let tagged = |tag: &str| {
        map.get(tag).or_else(|| {
            map.iter()
                .find(|(key, _)| key.trim() == tag && key.as_str() != tag)
                .map(|(_, value)| value)
        })
    };
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        let units = tagged("unix")?.as_array()?;
        if units.len() > MAX_RECENT_ENTRY_UNITS {
            return None;
        }
        let bytes: Option<Vec<u8>> = units
            .iter()
            .map(|u| u.as_u64().and_then(|n| u8::try_from(n).ok()))
            .collect();
        Some(PathBuf::from(std::ffi::OsString::from_vec(bytes?)))
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt;
        let units = tagged("windows")?.as_array()?;
        if units.len() > MAX_RECENT_ENTRY_UNITS {
            return None;
        }
        let wide: Option<Vec<u16>> = units
            .iter()
            .map(|u| u.as_u64().and_then(|n| u16::try_from(n).ok()))
            .collect();
        Some(PathBuf::from(std::ffi::OsString::from_wide(&wide?)))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = tagged;
        None
    }
}

/// Whether an entry is blank (empty or whitespace-only) or
/// carries an embedded NUL in its native spelling — never a
/// real macro file either way. Judged on the native units so
/// a non-UTF-8 name is not mistaken for blank/NUL through its
/// lossy rendering.
fn recent_entry_is_blank_or_nul(path: &Path) -> bool {
    if path.as_os_str().is_empty() || path.to_str().is_some_and(|text| text.trim().is_empty()) {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes().contains(&0)
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        path.as_os_str().encode_wide().any(|u| u == 0)
    }
    #[cfg(not(any(unix, windows)))]
    {
        path.to_string_lossy().contains('\0')
    }
}

/// Heal a trailing-separator spelling (`a.mcr/`, `a.mcr/.`,
/// `a.mcr//`) to the openable form. The trailing form names the
/// same file, but opening it fails with ENOTDIR where the file
/// exists — a permanently dead menu row the missing-file prune
/// (NotFound only) never drops — and it canonicalises to nothing,
/// so it keyed lexically while the clean spelling keyed
/// canonically and the pair held two slots. Roots keep their
/// separator (`/`, `C:\`, a bare `//`): there it is the path.
/// Purely lexical, probes nothing.
fn heal_recent_spelling(entry: &Path) -> PathBuf {
    // Only the platform's own separators heal: off Windows a
    // trailing backslash is a literal file-name character, and
    // stripping it would retarget the entry at a different
    // file. Work on native units so a non-UTF-8 name heals
    // verbatim, never through its lossy rendering.
    fn is_separator(unit: u32) -> bool {
        unit == u32::from(b'/') || (cfg!(windows) && unit == u32::from(b'\\'))
    }
    fn heal_units(units: &mut Vec<u32>) {
        loop {
            if units.len() > 1 && is_separator(*units.last().unwrap()) {
                let trimmed = &units[..units.len() - 1];
                // Keep a root's separator: all-separator (`//`),
                // or a drive root (`C:` left behind by `C:\\`).
                if trimmed.iter().all(|&u| is_separator(u))
                    || (trimmed.len() == 2 && trimmed[1] == u32::from(b':'))
                {
                    break;
                }
                units.pop();
                continue;
            }
            if units.len() > 2
                && *units.last().unwrap() == u32::from(b'.')
                && is_separator(units[units.len() - 2])
            {
                let trimmed = &units[..units.len() - 2];
                // A drive root's `.` (`C:\\.`) stays: healing it
                // would leave the drive-relative `C:`.
                if trimmed.len() == 2 && trimmed[1] == u32::from(b':') {
                    break;
                }
                units.truncate(units.len() - 2);
                continue;
            }
            break;
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        let mut units: Vec<u32> = entry
            .as_os_str()
            .as_bytes()
            .iter()
            .map(|&b| u32::from(b))
            .collect();
        heal_units(&mut units);
        let bytes: Vec<u8> = units.iter().map(|&u| u as u8).collect();
        PathBuf::from(std::ffi::OsString::from_vec(bytes))
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        let mut units: Vec<u32> = entry.as_os_str().encode_wide().map(u32::from).collect();
        heal_units(&mut units);
        let wide: Vec<u16> = units.iter().map(|&u| u as u16).collect();
        PathBuf::from(std::ffi::OsString::from_wide(&wide))
    }
    #[cfg(not(any(unix, windows)))]
    {
        match entry.to_str() {
            Some(text) => {
                let mut units: Vec<u32> = text.chars().map(u32::from).collect();
                heal_units(&mut units);
                PathBuf::from(
                    units
                        .iter()
                        .filter_map(|&u| char::from_u32(u))
                        .collect::<String>(),
                )
            }
            None => entry.to_path_buf(),
        }
    }
}

/// Drop blank entries, heal trailing-separator spellings, dedupe
/// (equivalent spellings count as repeats, first occurrence
/// kept), cap at [`MAX_RECENT_FILES`] — shared by the JSON load,
/// the Windows registry import, and the save boundary so neither
/// store can surface or persist phantom/duplicate menu rows.
/// `cached_fallback` is the preserve/lossy check's alone (see
/// [`RecentCanonicalizeState`]): load/save dedupe must never drop
/// an entry on a cached identity.
fn clean_recent_files_within(
    mut files: Vec<PathBuf>,
    deadline: Instant,
    registry: &RecentCanonicalizeRegistry,
    canonicalize: &RecentCanonicalizer,
    cached_fallback: bool,
) -> Vec<PathBuf> {
    // `RecentFiles()` skips `IsNullOrEmpty` entries — a hand-edited
    // `[""]` must not produce a phantom menu row. Whitespace-only
    // entries are the same phantom (blank row, dead click): stored
    // entries are absolute paths, never whitespace-only. An entry
    // with an embedded NUL is likewise never a real file (no
    // filesystem allows NUL in a path), and the missing-file prune
    // cannot drop it — probing it fails with an invalid-name
    // error, not `NotFound` — so it would hold a slot forever.
    files.retain(|f| !recent_entry_is_blank_or_nul(f));
    // Heal trailing-separator spellings before keying (see
    // [`heal_recent_spelling`]): the healed form canonicalises
    // onto its clean sibling instead of holding a second,
    // unopenable slot.
    for entry in &mut files {
        *entry = heal_recent_spelling(entry);
    }
    // A hand-edited list can repeat a path; duplicates waste menu
    // slots and break `add_recent_file`'s uniqueness assumption.
    // Keep the first (most recent) occurrence. Equivalent spellings
    // (`/macros/./a.mcr` vs `/macros/a.mcr`, or a symlinked alias of
    // an existing file) count as repeats — the same file must not
    // hold two of the five slots. Stop scanning
    // once the cap is full: the result is exactly the first
    // `MAX_RECENT_FILES` unique entries, and deduping a huge
    // hand-edited/sync-duplicated list first was quadratic (5k
    // unique entries took ~14s of startup, 50k minutes).
    //
    // Identity keys are resolved a cap-sized batch at a time under
    // ONE shared canonicalisation deadline (see
    // [`recent_path_keys_bounded`]): a stored entry on a dead
    // network share must not hang startup inside `canonicalize`,
    // and entries past a full cap are never probed at all. When
    // the budget runs out mid-list (pathological duplicate-heavy
    // store, or a share that ate it), the remaining entries key
    // lexically instead of probing the filesystem further (or,
    // for the lossy check, by their cached canonical path).
    let mut deduped: Vec<PathBuf> = Vec::with_capacity(MAX_RECENT_FILES);
    let mut deduped_keys: Vec<RecentPathKey> = Vec::with_capacity(MAX_RECENT_FILES);
    for chunk in files.chunks(MAX_RECENT_FILES) {
        if deduped.len() >= MAX_RECENT_FILES {
            break;
        }
        let budget = deadline.saturating_duration_since(Instant::now());
        let keys = recent_path_keys_bounded(
            chunk,
            budget,
            registry,
            Arc::clone(canonicalize),
            cached_fallback,
        );
        for (f, key) in chunk.iter().zip(keys) {
            if deduped.len() >= MAX_RECENT_FILES {
                break;
            }
            if !deduped_keys.contains(&key) {
                deduped.push(f.clone());
                deduped_keys.push(key);
            }
        }
    }
    deduped
}

/// Per-path last-known recent list, the merge base for
/// [`write_recent_files_to_within`] — the recent store's
/// analogue of the settings snapshot map. Recorded on load and
/// on every successful save (as OUR list, not the merged one,
/// so foreign entries the merge kept keep deferring to disk on
/// the next save instead of becoming entries this session is
/// deemed to have removed when its in-memory list lacks them).
#[derive(Clone)]
struct RecentSnapshot {
    /// The cleaned list this session loaded (or last saved).
    base: Vec<PathBuf>,
    /// The raw spellings on disk at load, before cleaning
    /// dropped blank/duplicate/alias/over-cap entries. A disk
    /// entry spelled here was already there at load — dropped
    /// by cleaning, not added by a foreign writer since — so
    /// the merge must not resurrect it as a foreign addition.
    raw_at_load: Vec<PathBuf>,
}

static RECENT_SNAPSHOTS: Mutex<Option<HashMap<PathBuf, RecentSnapshot>>> = Mutex::new(None);

fn recent_snapshots() -> std::sync::MutexGuard<'static, Option<HashMap<PathBuf, RecentSnapshot>>> {
    // A poisoned lock just means a previous holder panicked
    // mid-update; the map contents stay valid, so recover
    // rather than propagate (the settings snapshot rule).
    RECENT_SNAPSHOTS.lock().unwrap_or_else(|e| e.into_inner())
}

fn record_recent_snapshot(path: &Path, files: &[PathBuf], raw_at_load: &[PathBuf]) {
    recent_snapshots().get_or_insert_with(HashMap::new).insert(
        snapshot_key(path),
        RecentSnapshot {
            base: files.to_vec(),
            raw_at_load: raw_at_load.to_vec(),
        },
    );
}

fn recent_snapshot(path: &Path) -> Option<RecentSnapshot> {
    recent_snapshots()
        .as_ref()
        .and_then(|map| map.get(&snapshot_key(path)).cloned())
}

/// Three-way merge for the recent store, mirroring the
/// settings/launcher/scheduler saves: this session's list
/// (`ours`, order included — the AddRecent swap-to-front and
/// the menu order are ours to set) with the entries another
/// writer added since our load (`disk` minus the `base` we
/// loaded) kept after it, and the entries this session removed
/// since load (prune, clear) kept removed even though the
/// foreign list still carries them. Identity is
/// [`same_recent_path`]'s lexical normalisation; the caller
/// re-cleans the result, so a canonical-alias duplicate the
/// lexical comparison cannot see still collapses to one slot
/// (ours first) and the cap still holds.
fn merge_recent_files(
    base: &[PathBuf],
    raw_at_load: &[PathBuf],
    ours: &[PathBuf],
    disk: &[PathBuf],
) -> Vec<PathBuf> {
    let removed: Vec<&PathBuf> = base
        .iter()
        .filter(|entry| !ours.iter().any(|ours| same_recent_path(ours, entry)))
        .collect();
    let mut merged = ours.to_vec();
    for entry in disk {
        let known = merged.iter().any(|ours| same_recent_path(ours, entry));
        let dropped = removed.iter().any(|gone| same_recent_path(gone, entry));
        // Already on disk at load but dropped by load cleaning
        // (an alias duplicate, a blank, an over-cap tail): not
        // a foreign addition, and resurrecting it would undo
        // the cleaning the load (and the lossy `.bak` preserve)
        // already accounted for.
        let was_there = raw_at_load.iter().any(|raw| same_recent_path(raw, entry));
        if !known && !dropped && !was_there {
            merged.push(entry.clone());
        }
    }
    merged
}

pub fn save_recent_files(files: &[PathBuf]) -> io::Result<()> {
    save_recent_files_within(
        files,
        recent_canonicalize_deadline(),
        &RECENT_CANONICALIZE_REGISTRY,
        &recent_fs_canonicalizer(),
    )
}

fn save_recent_files_within(
    files: &[PathBuf],
    deadline: Instant,
    registry: &RecentCanonicalizeRegistry,
    canonicalize: &RecentCanonicalizer,
) -> io::Result<()> {
    // Clean before either store is written, with the same
    // keep-first semantics as load/record: every in-tree caller
    // already cleaned on load/record, but a direct save must not
    // persist a duplicate (healing `a.mcr/` next to `a.mcr`
    // would otherwise manufacture one), a blank phantom, or an
    // over-cap tail to the JSON or the registry peer for another
    // reader to surface. The prune-on-missing save can also hand
    // in an alias pair that keyed lexically apart while the file
    // was missing at load. Cleaning shares the caller's
    // deadline, so a combined record still blocks for at most
    // one canonicalisation budget in total; past it, exact and
    // healed duplicates still collapse lexically.
    let files = clean_recent_files_within(files.to_vec(), deadline, registry, canonicalize, false);
    // `RecentFiles.SaveToRegistry` runs on EVERY Add/Clear in C# — the
    // HKCU write-through is unconditional like the hotkeys/license
    // exports, independent of the JSON write's outcome (the two stores
    // are peers, not layers). It exports the list the JSON write
    // actually landed (the merge may have kept foreign entries
    // this session never saw), or our list when the write failed
    // or no JSON store exists, so the peer never lags the merge.
    match recent_path() {
        Some(path) => {
            match write_recent_files_to_within(&path, &files, deadline, registry, canonicalize) {
                Ok(merged) => {
                    export_windows_recent_files(&merged);
                    Ok(())
                }
                Err(e) => {
                    export_windows_recent_files(&files);
                    Err(e)
                }
            }
        }
        None => {
            export_windows_recent_files(&files);
            Err(io::Error::new(
                io::ErrorKind::NotFound,
                "no platform config directory",
            ))
        }
    }
}

pub fn save_recent_files_to(path: &Path, files: &[PathBuf]) -> io::Result<()> {
    save_recent_files_to_within(
        path,
        files,
        recent_canonicalize_deadline(),
        &RECENT_CANONICALIZE_REGISTRY,
        &recent_fs_canonicalizer(),
    )
}

fn save_recent_files_to_within(
    path: &Path,
    files: &[PathBuf],
    deadline: Instant,
    registry: &RecentCanonicalizeRegistry,
    canonicalize: &RecentCanonicalizer,
) -> io::Result<()> {
    // Clean at the write boundary too (see
    // [`save_recent_files_within`]): this entry point is public
    // and bypasses that wrapper.
    let files = clean_recent_files_within(files.to_vec(), deadline, registry, canonicalize, false);
    write_recent_files_to_within(path, &files, deadline, registry, canonicalize).map(|_| ())
}

/// "Clear recent items": wipe the WHOLE recent list at the
/// platform path, including entries another writer added after
/// this session loaded. Unlike a record/prune save — whose
/// three-way merge deliberately keeps foreign additions — a
/// clear is the user asking for an empty list; routing it
/// through the merge left foreign entries on disk, invisible
/// in this session's menu, resurrecting on the next launch,
/// and no repeated clear could remove them (they never enter
/// the load snapshot removals are diffed against). The
/// registry peer is emptied too, like every Add/Clear.
pub fn clear_recent_files() -> io::Result<()> {
    let deadline = recent_canonicalize_deadline();
    let canonicalize = recent_fs_canonicalizer();
    match recent_path() {
        Some(path) => {
            let result = write_recent_files_to_within_mode(
                &path,
                &[],
                deadline,
                &RECENT_CANONICALIZE_REGISTRY,
                &canonicalize,
                true,
            )
            .map(|_| ());
            export_windows_recent_files(&[]);
            result
        }
        None => {
            export_windows_recent_files(&[]);
            Err(io::Error::new(
                io::ErrorKind::NotFound,
                "no platform config directory",
            ))
        }
    }
}

/// [`clear_recent_files`] at an explicit path.
pub fn clear_recent_files_to(path: &Path) -> io::Result<()> {
    write_recent_files_to_within_mode(
        path,
        &[],
        recent_canonicalize_deadline(),
        &RECENT_CANONICALIZE_REGISTRY,
        &recent_fs_canonicalizer(),
        true,
    )
    .map(|_| ())
}

/// Persist an already-cleaned list (see
/// [`clean_recent_files_within`]) to the JSON store, preserving
/// a lossy/corrupt on-disk document first. Returns the list
/// actually written.
///
/// The write is a locked three-way merge, not a blind
/// whole-list replace — the recent store was the one JSON
/// store without the discipline the settings, launcher and
/// scheduler saves already had: the in-memory list is a
/// snapshot from load, so an entry another writer (a second
/// copy, a sync tool, a hand edit) added since was silently
/// dropped by the next record/prune/clear save rewriting the
/// stale list over it, and two saves landing together let the
/// later rename win the whole file. Under the same per-path
/// save lock as the settings merge, the store is re-read and
/// only this session's delta against its load snapshot is
/// replayed onto it (see [`merge_recent_files`]); with no
/// load snapshot (a direct save that never loaded) the list
/// writes whole, as before. A corrupt/unreadable disk list
/// merges as empty — the preserve step below still
/// `.bak`-guards its bytes, and the atomic writer still
/// refuses unloaded bytes it could not preserve.
fn write_recent_files_to_within(
    path: &Path,
    files: &[PathBuf],
    deadline: Instant,
    registry: &RecentCanonicalizeRegistry,
    canonicalize: &RecentCanonicalizer,
) -> io::Result<Vec<PathBuf>> {
    write_recent_files_to_within_mode(path, files, deadline, registry, canonicalize, false)
}

/// [`write_recent_files_to_within`] with the merge optionally
/// bypassed: `whole_list` writes `files` as the entire store
/// (the explicit clear — see [`clear_recent_files_to`]).
fn write_recent_files_to_within_mode(
    path: &Path,
    files: &[PathBuf],
    deadline: Instant,
    registry: &RecentCanonicalizeRegistry,
    canonicalize: &RecentCanonicalizer,
    whole_list: bool,
) -> io::Result<Vec<PathBuf>> {
    if let Some(dir) = path.parent() {
        ensure_config_dir(dir)?;
    }
    let _save_lock = acquire_settings_save_lock(path);
    // Same preserve step as `preserve_store_before_save`, but the
    // lossy check shares the caller's canonicalisation deadline
    // instead of opening a second budget (see
    // `recent_document_is_lossy_within`) — and so does the
    // writer's own preserve re-check, which otherwise re-probes
    // the next dead spelling under a fresh budget whenever the
    // store carries its canonical `recent.json` name (see
    // `RecentLossyContext`).
    let lossy_on_disk = read_store_text(path).ok().is_some_and(|text| {
        recent_document_is_lossy_within(&text, deadline, registry, canonicalize)
    });
    if lossy_on_disk {
        preserve_store_backup(path);
    } else {
        preserve_corrupt_store(path, StoreShape::Array);
    }
    let snapshot = recent_snapshot(path);
    let merged = match &snapshot {
        Some(snapshot) if !whole_list => {
            let (disk, _raw) =
                read_recent_files_from_within(path, deadline, registry, canonicalize);
            clean_recent_files_within(
                merge_recent_files(&snapshot.base, &snapshot.raw_at_load, files, &disk),
                deadline,
                registry,
                canonicalize,
                false,
            )
        }
        // No snapshot, or a whole-list write (the explicit
        // clear): `files` lands exactly as handed in.
        _ => files.to_vec(),
    };
    let json = serde_json::to_string(&serde_json::Value::Array(
        merged.iter().map(|f| recent_entry_to_json(f)).collect(),
    ))
    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    write_json_atomic_within(
        path,
        &json,
        Some(WriterStoreContext::Recent(&RecentLossyContext {
            deadline,
            registry,
            canonicalize,
        })),
    )?;
    // Our list is the new merge base, not the merged one (see
    // [`RECENT_SNAPSHOTS`]); the raw-at-load spellings carry
    // over, so a foreign entry the merge kept is still
    // recognised as foreign — not as a load-dropped spelling —
    // on the next save. With no prior snapshot the written
    // list is both. A whole-list write (the explicit clear)
    // resets both: nothing on disk predates it, so a later
    // merge cannot resurrect a cleared entry as foreign.
    let raw_at_load = if whole_list {
        merged.clone()
    } else {
        snapshot
            .map(|snapshot| snapshot.raw_at_load)
            .unwrap_or_else(|| merged.clone())
    };
    record_recent_snapshot(path, files, &raw_at_load);
    Ok(merged)
}

/// Identity key for a Recent spelling. An existing file keys by its
/// canonical path plus, where the platform reports one, its file
/// identity (device+inode on Unix, volume serial+file index on
/// Windows): the same macro reached through a symlinked directory
/// or file name, a `..` segment, a case-variant spelling on a
/// case-insensitive filesystem, or a second hard-link name (whose
/// canonical path differs from the first name's) is one entry, not
/// two of the five slots. A missing file cannot be canonicalized,
/// so it keys lexically: component-wise, ignoring `.` segments and doubled
/// separators (`Path::components` already collapses both, except a
/// leading `./`); `..` is kept (collapsing it lexically would be
/// wrong across symlinks) and case stays significant, so two missing
/// `A.mcr`/`a.mcr` spellings remain distinct entries like the
/// specified string comparison.
#[derive(Debug, Clone)]
enum RecentPathKey {
    Canonical(PathBuf, Option<(u64, u64)>),
    Lexical(Vec<std::ffi::OsString>),
}

impl PartialEq for RecentPathKey {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            // Same canonical path, or two hard-link names of one
            // file (canonical paths differ, identity matches). An
            // unknown identity never matches on identity alone.
            (Self::Canonical(path_a, id_a), Self::Canonical(path_b, id_b)) => {
                path_a == path_b || (id_a.is_some() && id_a == id_b)
            }
            (Self::Lexical(a), Self::Lexical(b)) => a == b,
            _ => false,
        }
    }
}

/// File identity of an existing path for [`RecentPathKey`]:
/// device+inode on Unix, volume serial+file index on Windows,
/// `None` where the platform/filesystem reports none (a zero
/// Windows file index, as on FAT, is unknown, not an identity
/// every file on the volume shares). Probed on the canonical
/// path inside the bounded canonicalisation worker, so a slow
/// filesystem cannot block the caller past the batch budget.
fn recent_file_identity(path: &Path) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        store_inode(path)
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        // kernel32, declared like `pid_is_alive` above.
        extern "system" {
            fn CreateFileW(
                name: *const u16,
                access: u32,
                share: u32,
                security: *mut std::ffi::c_void,
                disposition: u32,
                flags: u32,
                template: *mut std::ffi::c_void,
            ) -> *mut std::ffi::c_void;
            fn GetFileInformationByHandle(
                handle: *mut std::ffi::c_void,
                info: *mut [u32; 13],
            ) -> i32;
            fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
        }
        const GENERIC_READ: u32 = 0x8000_0000;
        const FILE_SHARE_READ_WRITE_DELETE: u32 = 0x1 | 0x2 | 0x4;
        const OPEN_EXISTING: u32 = 3;
        const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: `wide` is NUL-terminated and outlives the call;
        // read-only access with full sharing, so probing identity
        // never blocks a concurrent reader/writer/deleter, and
        // BACKUP_SEMANTICS lets directories open like the Unix
        // metadata probe. The handle is closed on every path.
        unsafe {
            let handle = CreateFileW(
                wide.as_ptr(),
                GENERIC_READ,
                FILE_SHARE_READ_WRITE_DELETE,
                std::ptr::null_mut(),
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_BACKUP_SEMANTICS,
                std::ptr::null_mut(),
            );
            if handle.is_null() || handle as isize == -1 {
                return None;
            }
            // BY_HANDLE_FILE_INFORMATION as 13 DWORDs: attributes,
            // three FILETIMEs, volume serial (7), size high/low,
            // link count, file index high (11) / low (12).
            let mut info = [0u32; 13];
            let ok = GetFileInformationByHandle(handle, &mut info) != 0;
            CloseHandle(handle);
            if !ok {
                return None;
            }
            let index = (u64::from(info[11]) << 32) | u64::from(info[12]);
            if index == 0 {
                return None;
            }
            Some((u64::from(info[7]), index))
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        None
    }
}

fn lexical_recent_key(p: &Path) -> RecentPathKey {
    RecentPathKey::Lexical(recent_path_components(p))
}

fn recent_path_components(p: &Path) -> Vec<std::ffi::OsString> {
    p.components()
        .filter(|c| *c != std::path::Component::CurDir)
        .map(|c| c.as_os_str().to_os_string())
        .collect()
}

/// Case-fold path components where the platform filesystem is
/// conventionally case-insensitive, so a case-variant spelling
/// normalises onto its sibling. On case-sensitive platforms
/// components pass through verbatim: `A.mcr`/`a.mcr` there are
/// usually distinct files, and the lossy check must not
/// preserve on their account.
#[cfg(any(windows, target_os = "macos"))]
fn fold_recent_components(components: &[std::ffi::OsString]) -> Vec<std::ffi::OsString> {
    components
        .iter()
        .map(|c| match c.to_str() {
            Some(text) => std::ffi::OsString::from(text.to_lowercase()),
            None => c.clone(),
        })
        .collect()
}

#[cfg(not(any(windows, target_os = "macos")))]
fn fold_recent_components(components: &[std::ffi::OsString]) -> Vec<std::ffi::OsString> {
    components.to_vec()
}

/// Lexically normalised components for the preserve/lossy
/// check's unresolved fallback: `.` dropped, `..` collapsed
/// against the preceding normal component (kept when it would
/// escape a relative path, dropped at a root), case folded per
/// [`fold_recent_components`]. Collapsing `..` is wrong across
/// symlinks, which is exactly why load/add dedupe never uses
/// this — but the lossy check only decides whether to keep a
/// `.bak` trace, so a false positive there costs one unneeded
/// backup, while a true `..` alias pair behind a dead spelling
/// is recognised with no filesystem probe at all.
fn normalised_recent_components(p: &Path) -> Vec<std::ffi::OsString> {
    use std::path::Component;
    // (component, is a normal name a `..` may collapse)
    let mut out: Vec<(std::ffi::OsString, bool)> = Vec::new();
    let mut rooted = false;
    for component in p.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if out.last().is_some_and(|(_, normal)| *normal) {
                    out.pop();
                } else if !rooted {
                    out.push((component.as_os_str().to_os_string(), false));
                }
            }
            Component::Normal(name) => out.push((name.to_os_string(), true)),
            prefix_or_root => {
                rooted = true;
                out.push((prefix_or_root.as_os_str().to_os_string(), false));
            }
        }
    }
    let components: Vec<std::ffi::OsString> = out.into_iter().map(|(c, _)| c).collect();
    fold_recent_components(&components)
}

/// Whether two Recent spellings denote the same path under lexical
/// normalisation alone: `.`/`..` segments collapsed, doubled
/// separators and a trailing separator ignored, case folded where
/// the platform filesystem is conventionally case-insensitive.
/// Deliberately probes nothing on the filesystem — the caller is
/// pruning a just-confirmed-missing entry, and canonicalising the
/// other stored spellings could park the UI on a dead share (see
/// [`recent_path_keys_bounded`]). A symlinked-directory alias of a
/// missing file therefore does not match and keeps its own slot
/// until it is picked (and pruned) itself. Relative spellings are
/// compared as given; callers that resolve against the working
/// directory should resolve both sides first.
pub fn same_recent_path(a: &Path, b: &Path) -> bool {
    normalised_recent_components(a) == normalised_recent_components(b)
}

/// Which spellings could be an alias of another spelling in the
/// same batch: two distinct spellings sharing a file name
/// (case-insensitively) are the alias candidates — a symlinked
/// directory, a `..` detour, or a case variant all keep the
/// file's name. Only a renamed file symlink does not, and no
/// lexical signal can spot that one. Used by the lossy check
/// alone to order its probes (see [`recent_path_keys_bounded`]).
fn recent_alias_candidates(spellings: &[PathBuf]) -> Vec<bool> {
    let mut by_name: HashMap<String, Vec<&Path>> = HashMap::new();
    for spelling in spellings {
        if let Some(name) = spelling.file_name() {
            let distinct = by_name
                .entry(name.to_string_lossy().to_lowercase())
                .or_default();
            if !distinct.contains(&spelling.as_path()) {
                distinct.push(spelling.as_path());
            }
        }
    }
    spellings
        .iter()
        .map(|spelling| {
            spelling.file_name().is_some_and(|name| {
                by_name
                    .get(&name.to_string_lossy().to_lowercase())
                    .is_some_and(|distinct| distinct.len() > 1)
            })
        })
        .collect()
}

/// Total time one Recent load / record may spend canonicalising
/// stored spellings before falling back to lexical keys. Local
/// canonicalisation is sub-millisecond and a healthy LAN share
/// answers in a few round trips, so this never bites in normal
/// use; it exists for the stored entry whose network share is
/// dead, where a synchronous `canonicalize` on the startup path
/// blocks for the filesystem's own timeout — tens of seconds on
/// SMB, potentially unbounded on a hard-mounted NFS export.
const RECENT_CANONICALIZE_BUDGET: Duration = Duration::from_millis(500);

/// How long a spelling whose canonicalisation timed out is skipped
/// (keyed lexically without probing) before it is tried again.
/// Without this, every file open would pay the full budget again
/// while the dead entry sits in the list, and each attempt would
/// leave another worker thread parked inside the filesystem call.
/// The TTL alone does not bound those parked workers, though: on a
/// hard-mounted share the abandoned call may still be parked when
/// the TTL expires, and re-probing then parks a second worker on
/// the same spelling — one more every TTL window for as long as
/// the session keeps opening files. So a spelling is only probed
/// again once BOTH the TTL has expired and the worker that timed
/// out on it has actually returned (see
/// [`RecentCanonicalizeSkip::worker_done`]): at most one parked
/// worker per distinct dead spelling, ever. If the share comes
/// back the parked call returns, and alias dedupe resumes on its
/// own after the TTL (the entry itself opens from the menu either
/// way — only alias-spelling dedupe is degraded while skipped).
const RECENT_CANONICALIZE_SKIP_TTL: Duration = Duration::from_secs(300);

/// One timed-out spelling's skip state.
struct RecentCanonicalizeSkip {
    /// Earliest time the spelling may be probed again.
    retry_at: Instant,
    /// Set by the worker when its canonicalisation call for this
    /// spelling finally returns, however long that takes. While
    /// this is unset the worker is still parked inside the
    /// filesystem and the spelling stays skipped past `retry_at`,
    /// so a re-probe can never park a second worker on it. (If the
    /// call returned between the budget expiring and the skip
    /// being recorded, the flag is already set and the TTL alone
    /// governs — no worker is parked in that case.)
    worker_done: Arc<AtomicBool>,
}

/// Bound on the canonical-result cache below. The working set is
/// tiny (at most [`MAX_RECENT_FILES`] stored spellings plus the
/// one being recorded), so this is generous; hitting it clears
/// the cache rather than evicting entry by entry, and the next
/// resolutions simply repopulate it.
const RECENT_CANONICAL_CACHE_MAX: usize = 64;

/// Process-wide canonicalisation state shared by the load at
/// startup and the record on each file open: which spellings
/// timed out (skip state), and the canonical key (path plus file
/// identity, so a hard-link pair is recognised too) each
/// spelling last resolved to within budget.
///
/// The cache exists for the save's preserve/lossy check. That
/// check shares the record's deadline, so when an earlier phase
/// spent the budget on a dead spelling it keys the stored
/// spellings lexically — and an alias-duplicate pair (the same
/// file under a symlinked/`..`/case-variant spelling) then
/// looks like two distinct entries, so the `.bak` preserve that
/// should precede overwriting the duplicate spelling is
/// missed. The alias pair was, however, necessarily resolved
/// by whichever earlier load/add dropped the duplicate from
/// the in-memory list; reusing that paid-for result lets the
/// lossy check still recognise the pair past the deadline
/// without probing anything (no second budget, no extra
/// worker parked on a dead share). The cache is consulted
/// ONLY by the lossy check, never by load/add dedupe: a stale
/// entry (a symlink retargeted since it resolved) can then at
/// worst preserve a `.bak` that was not strictly needed, never
/// drop a now-distinct entry from the menu. Only successful
/// resolutions are cached — a missing file keys lexically, and
/// caching that would blind the check to a file created since.
#[derive(Default)]
struct RecentCanonicalizeState {
    timed_out: HashMap<PathBuf, RecentCanonicalizeSkip>,
    canonical: HashMap<PathBuf, RecentPathKey>,
}

type RecentCanonicalizeRegistry = Mutex<Option<RecentCanonicalizeState>>;
static RECENT_CANONICALIZE_REGISTRY: RecentCanonicalizeRegistry = Mutex::new(None);

/// Lock the registry, recovering from poisoning like the other
/// store registries: a panicked holder must not wedge every
/// later Recent operation.
fn recent_canonicalize_state(
    registry: &RecentCanonicalizeRegistry,
) -> std::sync::MutexGuard<'_, Option<RecentCanonicalizeState>> {
    registry.lock().unwrap_or_else(|e| e.into_inner())
}

enum RecentCanonicalizeMsg {
    Started(usize),
    Done(usize, Option<(PathBuf, Option<(u64, u64)>)>),
}

/// The canonicaliser seam: the real filesystem one in production,
/// a slow stub in tests. Shared (`Arc`) so one record operation
/// can hand the same canonicaliser to its load/add/save phases.
type RecentCanonicalizer = Arc<dyn Fn(&Path) -> Option<PathBuf> + Send + Sync>;

fn recent_fs_canonicalizer() -> RecentCanonicalizer {
    Arc::new(|p| fs::canonicalize(p).ok())
}

/// One Recent operation's canonicalisation deadline: a single
/// load, add, or save gets the full budget; a combined record
/// (load+add+save, or add+save) shares ONE deadline across all
/// its phases, so dead spellings first entering the skip
/// registry during the record cannot make it block for a fresh
/// budget per phase (~1s for add+save, ~1.5s with the load).
fn recent_canonicalize_deadline() -> Instant {
    Instant::now() + RECENT_CANONICALIZE_BUDGET
}

/// Identity keys for `spellings`, canonicalising within
/// `budget`, with the canonicaliser and the registry injected,
/// so the slow-filesystem behaviour is testable without a real
/// dead share.
///
/// Canonicalisation runs on ONE worker thread for the whole batch
/// (never one thread per spelling) and results stream back as
/// they land: spellings resolved before the budget expires keep
/// their canonical key (and refresh the registry's canonical
/// cache), the spelling still in flight at expiry and any not
/// yet attempted fall back to their lexical key. Only
/// the in-flight spelling is recorded as timed out — the ones
/// behind it were never probed and must not be poisoned; the next
/// load/record probes them with the dead one skipped. The worker
/// is detached, never joined (and process exit does not wait for
/// it): if the filesystem call eventually returns it observes the
/// cancellation flag (or the closed channel) and exits, so a hung
/// share parks at most one thread per distinct dead spelling
/// instead of hanging startup. A zero budget (or a failed thread
/// spawn) probes nothing.
///
/// With `cached_fallback` (the save's preserve/lossy check
/// only — see [`RecentCanonicalizeState`]), two extra defences
/// keep an alias-duplicate pair behind a dead spelling from
/// slipping past the preserve, neither probing anything extra:
/// same-file-name alias candidates (see
/// [`recent_alias_candidates`]) probe before unique-name
/// spellings, so a fast local pair resolves before a dead
/// unique entry ahead of it in the document can eat the whole
/// budget; and a spelling the batch still could not resolve
/// (past the deadline, inside its skip window, or behind the
/// spelling that ate the budget) keys by its cached canonical
/// path when one exists, else by its lexically normalised form
/// (see [`normalised_recent_components`]), seeded against the
/// keys the rest of the document already produced. A spelling
/// the batch DID resolve — including to "missing" — never
/// falls back: the fresh answer wins over cache and lexical
/// normalisation alike. Load/add never take either defence, so
/// their dedupe semantics and probe order are unchanged.
fn recent_path_keys_bounded(
    spellings: &[PathBuf],
    budget: Duration,
    registry: &RecentCanonicalizeRegistry,
    canonicalize: RecentCanonicalizer,
    cached_fallback: bool,
) -> Vec<RecentPathKey> {
    let mut keys: Vec<RecentPathKey> = spellings.iter().map(|p| lexical_recent_key(p)).collect();
    // Indices the batch actually resolved (canonical or missing);
    // only the rest may take the cached fallback.
    let mut resolved = vec![false; spellings.len()];
    if budget.is_zero() {
        apply_recent_lossy_fallback(spellings, &resolved, registry, cached_fallback, &mut keys);
        return keys;
    }
    // Distinct spellings worth probing, each with every index it
    // keys (identical spellings canonicalise once). Spellings
    // still inside their skip window are left lexical.
    let now = Instant::now();
    let mut work: Vec<(PathBuf, Vec<usize>, Arc<AtomicBool>)> = Vec::new();
    let mut work_pos: HashMap<&Path, usize> = HashMap::new();
    {
        let mut state = recent_canonicalize_state(registry);
        let state = state.get_or_insert_with(RecentCanonicalizeState::default);
        // A skip lifts only when the TTL has expired AND the
        // worker that timed out has returned; expiring on the TTL
        // alone would park another worker on a spelling whose
        // first call is still stuck in the filesystem.
        state
            .timed_out
            .retain(|_, skip| skip.retry_at > now || !skip.worker_done.load(Ordering::Relaxed));
        // Probe order: document order, except the lossy check
        // probes alias candidates first (stable within each
        // group) so a dead unique-name spelling cannot eat the
        // budget ahead of a fast alias pair behind it.
        let candidates = cached_fallback.then(|| recent_alias_candidates(spellings));
        let mut order: Vec<usize> = (0..spellings.len()).collect();
        if let Some(candidates) = &candidates {
            order.sort_by_key(|&idx| !candidates[idx]);
        }
        for idx in order {
            let spelling = &spellings[idx];
            if state.timed_out.contains_key(spelling.as_path()) {
                continue;
            }
            match work_pos.get(spelling.as_path()) {
                Some(&pos) => work[pos].1.push(idx),
                None => {
                    work_pos.insert(spelling.as_path(), work.len());
                    work.push((
                        spelling.clone(),
                        vec![idx],
                        Arc::new(AtomicBool::new(false)),
                    ));
                }
            }
        }
    }
    if work.is_empty() {
        apply_recent_lossy_fallback(spellings, &resolved, registry, cached_fallback, &mut keys);
        return keys;
    }
    let work = Arc::new(work);
    let cancelled = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel::<RecentCanonicalizeMsg>();
    let worker_work = Arc::clone(&work);
    let worker_cancelled = Arc::clone(&cancelled);
    let spawned = std::thread::Builder::new()
        .name("recent-canonicalize".to_string())
        .spawn(move || {
            for (pos, (spelling, _, worker_done)) in worker_work.iter().enumerate() {
                if worker_cancelled.load(Ordering::Relaxed) {
                    break;
                }
                if tx.send(RecentCanonicalizeMsg::Started(pos)).is_err() {
                    break;
                }
                let resolved = canonicalize(spelling).map(|canonical| {
                    let identity = recent_file_identity(&canonical);
                    (canonical, identity)
                });
                worker_done.store(true, Ordering::Relaxed);
                if tx.send(RecentCanonicalizeMsg::Done(pos, resolved)).is_err() {
                    break;
                }
            }
        });
    if spawned.is_err() {
        apply_recent_lossy_fallback(spellings, &resolved, registry, cached_fallback, &mut keys);
        return keys;
    }
    let deadline = Instant::now() + budget;
    let mut in_flight: Option<usize> = None;
    let mut done = 0usize;
    let mut budget_expired = false;
    // Successful resolutions, written to the canonical cache
    // once the batch settles (one lock, not one per spelling).
    let mut newly_canonical: Vec<(PathBuf, RecentPathKey)> = Vec::new();
    while done < work.len() {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            budget_expired = true;
            break;
        };
        match rx.recv_timeout(remaining) {
            Ok(RecentCanonicalizeMsg::Started(pos)) => in_flight = Some(pos),
            Ok(RecentCanonicalizeMsg::Done(pos, canonical)) => {
                in_flight = None;
                done += 1;
                for &idx in &work[pos].1 {
                    resolved[idx] = true;
                }
                if let Some((canonical, identity)) = canonical {
                    let key = RecentPathKey::Canonical(canonical, identity);
                    for &idx in &work[pos].1 {
                        keys[idx] = key.clone();
                    }
                    newly_canonical.push((work[pos].0.clone(), key));
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                budget_expired = true;
                break;
            }
            // Worker died (a panicking canonicaliser): whatever
            // already landed stands, the rest stays lexical.
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    if budget_expired || !newly_canonical.is_empty() {
        let mut state = recent_canonicalize_state(registry);
        let state = state.get_or_insert_with(RecentCanonicalizeState::default);
        for (spelling, canonical) in newly_canonical {
            if state.canonical.len() >= RECENT_CANONICAL_CACHE_MAX
                && !state.canonical.contains_key(&spelling)
            {
                state.canonical.clear();
            }
            state.canonical.insert(spelling, canonical);
        }
        if budget_expired {
            // Only the spelling actually inside the filesystem call
            // is known-slow; record just that one. (Also covers the
            // Started-arrived-just-as-the-budget-ran-out edge, where
            // no recv ever times out.)
            if let Some(pos) = in_flight {
                state.timed_out.insert(
                    work[pos].0.clone(),
                    RecentCanonicalizeSkip {
                        retry_at: Instant::now() + RECENT_CANONICALIZE_SKIP_TTL,
                        worker_done: Arc::clone(&work[pos].2),
                    },
                );
            }
        }
    }
    cancelled.store(true, Ordering::Relaxed);
    apply_recent_lossy_fallback(spellings, &resolved, registry, cached_fallback, &mut keys);
    keys
}

/// Key every spelling the batch did not resolve for the
/// preserve/lossy check (see [`RecentCanonicalizeState`]): by
/// its cached canonical path when an earlier phase resolved it,
/// else by its lexically normalised form — adopting another
/// entry's key outright when that entry's canonical/lexical
/// components normalise to the same form, so an unresolved
/// `..`/case-variant spelling still collides with the resolved
/// sibling it aliases. Probes nothing, so it is safe past the
/// deadline and inside a skip window.
fn apply_recent_lossy_fallback(
    spellings: &[PathBuf],
    resolved: &[bool],
    registry: &RecentCanonicalizeRegistry,
    cached_fallback: bool,
    keys: &mut [RecentPathKey],
) {
    if !cached_fallback {
        return;
    }
    for (idx, spelling) in spellings.iter().enumerate() {
        if resolved.get(idx).copied().unwrap_or(false) {
            continue;
        }
        let cached = {
            let state = recent_canonicalize_state(registry);
            state
                .as_ref()
                .and_then(|state| state.canonical.get(spelling.as_path()).cloned())
        };
        if let Some(cached_key) = cached {
            keys[idx] = cached_key;
            continue;
        }
        let normalised = normalised_recent_components(spelling);
        let adopted = keys.iter().enumerate().find_map(|(other, key)| {
            if other == idx {
                return None;
            }
            let components = match key {
                RecentPathKey::Canonical(path, _) => recent_path_components(path),
                RecentPathKey::Lexical(components) => components.clone(),
            };
            (fold_recent_components(&components) == normalised).then(|| key.clone())
        });
        keys[idx] = adopted.unwrap_or(RecentPathKey::Lexical(normalised));
    }
}

/// Port of `MainForm.AddRecent`'s `MoveToTop` quirk — NOT a true MRU:
/// - already first: unchanged;
/// - present at index `idx > 0`: **swap** slots 0 and `idx`;
/// - absent: appended at the end, or — when the list is full — the last
///   entry is dropped and the path inserted at index 0.
pub fn add_recent_file(files: &mut Vec<PathBuf>, path: &Path) {
    add_recent_file_within(
        files,
        path,
        recent_canonicalize_deadline(),
        &RECENT_CANONICALIZE_REGISTRY,
        &recent_fs_canonicalizer(),
    )
}

fn add_recent_file_within(
    files: &mut Vec<PathBuf>,
    path: &Path,
    deadline: Instant,
    registry: &RecentCanonicalizeRegistry,
    canonicalize: &RecentCanonicalizer,
) {
    // A blank (or NUL-bearing) path is never a real macro file;
    // recording one would surface a phantom menu row until the
    // next load cleans it.
    if recent_entry_is_blank_or_nul(path) {
        return;
    }
    // Heal trailing-separator spellings (see
    // [`heal_recent_spelling`]) on the recorded path and the
    // handed-in list alike, so neither stores an unopenable row
    // nor keys apart from its clean sibling.
    let path = heal_recent_spelling(path);
    for entry in files.iter_mut() {
        *entry = heal_recent_spelling(entry);
    }
    // One bounded batch for the new spelling plus every stored
    // one: a dead-share entry already in the list must not hang
    // recording the file the user just opened (the per-entry
    // synchronous canonicalise this replaces did exactly that,
    // once per stored spelling, on every open).
    let mut spellings: Vec<PathBuf> = Vec::with_capacity(files.len() + 1);
    spellings.push(path.clone());
    spellings.extend(files.iter().cloned());
    let budget = deadline.saturating_duration_since(Instant::now());
    let keys = recent_path_keys_bounded(
        &spellings,
        budget,
        registry,
        Arc::clone(canonicalize),
        false,
    );
    let (key, existing_keys) = keys.split_first().expect("new spelling keyed first");
    // The handed-in list is not guaranteed clean: entries that were
    // missing at load keyed lexically, so two spellings of one file
    // (`sub/../a.mcr` next to `a.mcr`, a symlinked alias) can both
    // hold slots until the file exists and a record keys them
    // canonically. Recording must not leave that duplicate (or a
    // blank phantom row) behind for the menu and the next save —
    // drop blanks, NUL entries and later duplicate keys first, keeping the
    // first (most recent) spelling, exactly as load cleaning does.
    // Keys that fell back to lexical past the canonicalisation
    // budget only collide on spelling variants that are the same
    // path by construction (`.`/doubled/trailing separators), so
    // this never merges two distinct files.
    let cleaned_keys: Vec<&RecentPathKey> = {
        let mut seen: Vec<&RecentPathKey> = Vec::with_capacity(files.len());
        let mut keep: Vec<bool> = Vec::with_capacity(files.len());
        for (entry, entry_key) in files.iter().zip(existing_keys.iter()) {
            let duplicate = recent_entry_is_blank_or_nul(entry) || seen.contains(&entry_key);
            if !duplicate {
                seen.push(entry_key);
            }
            keep.push(!duplicate);
        }
        let mut index = 0;
        files.retain(|_| {
            let kept = keep[index];
            index += 1;
            kept
        });
        seen
    };
    // The cap is a list invariant, not just a load-time cleanup: an
    // over-cap list handed in by a caller must not keep extra entries
    // the menu would show but the next load would silently drop.
    // Enforce it BEFORE the swap/insert below: an entry past the cap
    // is not a visible row, so recording it is recording a new path
    // — swapping it with slot 0 first and truncating after evicted
    // the most recent entry instead of the last visible one.
    files.truncate(MAX_RECENT_FILES);
    let cleaned_keys = &cleaned_keys[..files.len()];
    match cleaned_keys.iter().position(|k| *k == key) {
        Some(0) => {}
        Some(idx) => files.swap(0, idx),
        None => {
            if files.len() >= MAX_RECENT_FILES {
                files.pop();
                files.insert(0, path);
            } else {
                files.push(path);
            }
        }
    }
}

/// Record `path` in `files` and persist the list, under ONE
/// shared canonicalisation deadline. Calling [`add_recent_file`]
/// and [`save_recent_files`] back to back instead lets each open
/// its own budget: with two dead-share spellings stored, the add
/// spends its budget on the first (registering it in the skip
/// registry) and the save's preserve/lossy check then spends a
/// second budget probing the next one — ~1s blocking the UI on
/// a single file open. Sharing the deadline caps the whole
/// record at one budget; phases past it key lexically (the
/// lossy check still catches blank/lexical-duplicate/over-cap
/// damage, and an alias-duplicate pair an earlier phase
/// resolved via the canonical cache — see
/// [`recent_document_is_lossy_within`] for the residual). A
/// blank `path` records nothing but still saves, matching the
/// previous add-then-save sequence.
pub fn add_and_save_recent_file(files: &mut Vec<PathBuf>, path: &Path) -> io::Result<()> {
    let deadline = recent_canonicalize_deadline();
    let canonicalize = recent_fs_canonicalizer();
    add_recent_file_within(
        files,
        path,
        deadline,
        &RECENT_CANONICALIZE_REGISTRY,
        &canonicalize,
    );
    save_recent_files_within(
        files,
        deadline,
        &RECENT_CANONICALIZE_REGISTRY,
        &canonicalize,
    )
}

/// Convenience: load, record `path`, save — all three phases
/// under one shared canonicalisation deadline (see
/// [`add_and_save_recent_file`]). I/O errors are swallowed like
/// the specified `AddRecent` (the in-memory list is still updated).
pub fn record_recent_file(path: &Path) {
    let deadline = recent_canonicalize_deadline();
    let canonicalize = recent_fs_canonicalizer();
    let mut files =
        load_recent_files_within(deadline, &RECENT_CANONICALIZE_REGISTRY, &canonicalize);
    add_recent_file_within(
        &mut files,
        path,
        deadline,
        &RECENT_CANONICALIZE_REGISTRY,
        &canonicalize,
    );
    let _ = save_recent_files_within(
        &files,
        deadline,
        &RECENT_CANONICALIZE_REGISTRY,
        &canonicalize,
    );
}

// ---------------- license record ----------------
//
// `LicenseChecker` persists `Email`/`Code` as values under
// `HKCU\Software\OpenMacroRecorder` — the SAME registry key the
// settings import reads, but a separate JSON file here so the
// `SettingsData` schema stays untouched. JSON keys keep the specified value
// names (`Email`/`Code`).

/// Stored license credentials (`LicenseChecker._username`/`_serial`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
pub struct LicenseRecord {
    pub email: String,
    pub code: String,
}

/// Load the stored license. Missing/corrupt file -> empty record
/// (unregistered). On Windows a missing OR corrupt `license.json`
/// triggers a one-time `Email`/`Code` import from the HKCU key,
/// mirroring the settings/recent-files import (a torn file must not
/// shadow valid registry credentials forever).
pub fn load_license() -> LicenseRecord {
    sweep_config_dir_orphans_once();
    match license_path() {
        Some(path) => {
            // Same shadowing guard as `load_settings`: a present-but-
            // CORRUPT license.json would otherwise hide valid HKCU
            // `Email`/`Code` values forever.
            // Lenient-parse aware (ftx): a wrong-typed field drops only
            // that field now, so "corrupt" means missing file or a
            // non-object top level — the only shapes
            // `load_license_from`/`parse_license_record` can't recover.
            #[cfg(windows)]
            let registry_shadowed = match read_store_text(&path) {
                Ok(text) => parse_store_value(&text).map_or(true, |v| !v.is_object()),
                Err(_) => true,
            };
            #[cfg(windows)]
            if registry_shadowed {
                if let Some(imported) = import_windows_registry_license() {
                    let _ = save_license_to(&path, &imported);
                    return imported;
                }
            }
            load_license_from(&path)
        }
        None => LicenseRecord::default(),
    }
}

pub fn load_license_from(path: &Path) -> LicenseRecord {
    let Ok(text) = read_store_text(path) else {
        return LicenseRecord::default();
    };
    parse_license_record(&text)
}

/// Per-field tolerant license parse: a wrong-typed field drops
/// to empty while its sibling still loads, and a non-object top
/// level yields the empty record, matching the corrupt-file
/// fallback. A case-variant spelling of `Email`/`Code` loads as
/// that credential (see [`canonical_license_key`]), but an
/// exact canonical key in the same document is authoritative —
/// the variant is a shadowed duplicate then, even when the
/// exact value is wrong-typed and falls back to empty, so a
/// stale shadow can never supply a credential the canonical
/// key did not. Among variants of one key the last spelling
/// in map order wins, like duplicate keys. Only a JSON string
/// is a credential: a numeric or otherwise wrong-typed value
/// is never coerced into one, so verification downstream sees
/// exactly the stored strings or nothing.
fn parse_license_record(text: &str) -> LicenseRecord {
    let Some(serde_json::Value::Object(map)) = parse_store_value(text) else {
        return LicenseRecord::default();
    };
    let padded = unambiguous_padded_keys(map.keys().map(String::as_str), &["Email", "Code"]);
    let field = |canonical: &str| -> String {
        let value = map.get(canonical).or_else(|| {
            map.iter()
                .filter(|(key, _)| {
                    canonical_license_key(key) == Some(canonical)
                        || padded.get(key.as_str()).is_some_and(|c| c == canonical)
                })
                .map(|(_, value)| value)
                .last()
        });
        value
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    LicenseRecord {
        email: field("Email"),
        code: field("Code"),
    }
}

/// Per-field tolerant record parse — the same isolation strategy as
/// [`parse_settings_lenient`], generalized for the sibling JSON stores.
/// `T` must use a container-level `#[serde(default)]`
/// so each field's own default fills in when its key is dropped.
/// A wrong-typed field is dropped (its `serde(default)` applies on the
/// final pass) while sibling fields still load; a non-object top level
/// yields pure defaults, matching the old corrupt-file fallback.
/// `pub` so sibling stores (ui `launcher_settings.json`) share it.
pub fn parse_record_lenient<T>(text: &str) -> T
where
    T: serde::de::DeserializeOwned + Default,
{
    let Some(serde_json::Value::Object(map)) = parse_store_value(text) else {
        return T::default();
    };
    let mut clean = serde_json::Map::with_capacity(map.len());
    for (key, value) in map {
        let mut probe = serde_json::Map::new();
        probe.insert(key.clone(), value.clone());
        if serde_json::from_value::<T>(serde_json::Value::Object(probe)).is_ok() {
            clean.insert(key, value);
        }
    }
    serde_json::from_value(serde_json::Value::Object(clean)).unwrap_or_default()
}

pub fn save_license(record: &LicenseRecord) -> io::Result<()> {
    // `LicenseChecker.Register` writes `Email`/`Code` under
    // `HKCU\Software\OpenMacroRecorder` on every OK — the write-
    // through keeps the installed specified's stored credentials in
    // sync (same policy as the hotkeys/recent-files exports).
    export_windows_license(record);
    match license_path() {
        Some(path) => save_license_to(&path, record),
        None => Err(io::Error::new(
            io::ErrorKind::NotFound,
            "no platform config directory",
        )),
    }
}

/// One value in the Windows registry peer store. Text values
/// are plain strings; path values keep their native spelling
/// (on Windows that includes any unpaired surrogates in a
/// file name).
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
enum PeerValue {
    Text(String),
    Path(PathBuf),
}

/// The registry peer as the export executors see it: named
/// values that can be set, deleted, and (for text) read back.
/// Every operation reports success instead of swallowing its
/// error, so an executor can retry or neutralise a value
/// rather than leave a stale one for a later import to
/// resurrect. Extracted from the registry calls so the
/// failure handling is testable off Windows.
#[cfg_attr(not(windows), allow(dead_code))]
trait PeerValueStore {
    fn set_value(&mut self, name: &str, value: &PeerValue) -> bool;
    fn delete_value(&mut self, name: &str) -> bool;
    fn text_value(&mut self, name: &str) -> Option<String>;
}

/// The real peer: values under the per-user registry key the
/// imports read.
#[cfg(windows)]
struct WindowsPeerStore(winreg::RegKey);

#[cfg(windows)]
impl PeerValueStore for WindowsPeerStore {
    fn set_value(&mut self, name: &str, value: &PeerValue) -> bool {
        match value {
            PeerValue::Text(text) => self.0.set_value(name, text).is_ok(),
            PeerValue::Path(path) => {
                // Raw wide units, never through a lossy
                // `String`, so a name with unpaired surrogates
                // survives verbatim.
                let raw = winreg::RegValue {
                    bytes: crate::single_instance::reg_sz_bytes_from_wide_units(
                        std::os::windows::ffi::OsStrExt::encode_wide(path.as_os_str()),
                    ),
                    vtype: winreg::enums::REG_SZ,
                };
                self.0.set_raw_value(name, &raw).is_ok()
            }
        }
    }

    fn delete_value(&mut self, name: &str) -> bool {
        self.0.delete_value(name).is_ok()
    }

    fn text_value(&mut self, name: &str) -> Option<String> {
        self.0.get_value::<String, _>(name).ok()
    }
}

/// Open the peer key for writing, creating it when absent.
/// `None` when it cannot be created; the export then does
/// nothing, as before.
#[cfg(windows)]
fn windows_peer_store() -> Option<WindowsPeerStore> {
    winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER)
        .create_subkey(REGISTRY_SUBKEY)
        .ok()
        .map(|(key, _)| WindowsPeerStore(key))
}

/// Set a value, retrying once: a transient failure must not
/// be the reason a stale value survives.
#[cfg_attr(not(windows), allow(dead_code))]
fn peer_set_with_retry(store: &mut impl PeerValueStore, name: &str, value: &PeerValue) -> bool {
    store.set_value(name, value) || store.set_value(name, value)
}

/// Make a value unreadable as data: overwrite it with the
/// empty tombstone the imports skip, then delete it. Either
/// step alone suffices — a failed delete after a landed
/// tombstone leaves only the empty value, and a failed
/// tombstone can still be cleared by the delete — so both
/// are attempted, and the pair is retried once when both
/// fail.
#[cfg_attr(not(windows), allow(dead_code))]
fn peer_neutralise(store: &mut impl PeerValueStore, name: &str, empty: &PeerValue) {
    for _ in 0..2 {
        let tombstoned = store.set_value(name, empty);
        let deleted = store.delete_value(name);
        if tombstoned || deleted {
            return;
        }
    }
}

/// Whether an email/code pair is a complete credential: both
/// halves present and non-blank. A lone half can only be a
/// partial write or a hand edit, and can never verify.
#[cfg_attr(not(windows), allow(dead_code))]
fn license_pair_is_complete(email: &str, code: &str) -> bool {
    !email.trim().is_empty() && !code.trim().is_empty()
}

/// The license record a peer `Email`/`Code` pair imports as:
/// only a complete pair. Importing a lone half would persist
/// the partial pair into the JSON store, shadowing a
/// complete pair written to the peer later.
#[cfg_attr(not(windows), allow(dead_code))]
fn license_record_from_peer(email: String, code: String) -> Option<LicenseRecord> {
    license_pair_is_complete(&email, &code).then_some(LicenseRecord { email, code })
}

/// Export the license pair to the peer. The two values are
/// only meaningful together, so a write that still fails
/// after its retry must not leave a mismatched pair (new
/// email with the old code, or a cleared email with the code
/// still present) for a later import to resurrect: when both
/// the intended and the previous pair are complete, the
/// previous pair is restored; otherwise both values are
/// neutralised. A field whose stored value already equals
/// the intended one counts as written even if its write
/// failed.
#[cfg_attr(not(windows), allow(dead_code))]
fn export_license_to_peer(store: &mut impl PeerValueStore, record: &LicenseRecord) {
    let previous_email = store.text_value("Email");
    let previous_code = store.text_value("Code");
    let email_ok = peer_set_with_retry(store, "Email", &PeerValue::Text(record.email.clone()))
        || previous_email.as_deref() == Some(record.email.as_str());
    let code_ok = peer_set_with_retry(store, "Code", &PeerValue::Text(record.code.clone()))
        || previous_code.as_deref() == Some(record.code.as_str());
    if email_ok && code_ok {
        return;
    }
    let previous_complete = match (&previous_email, &previous_code) {
        (Some(email), Some(code)) => license_pair_is_complete(email, code),
        _ => false,
    };
    if previous_complete && license_pair_is_complete(&record.email, &record.code) {
        let restored_email = peer_set_with_retry(
            store,
            "Email",
            &PeerValue::Text(previous_email.unwrap_or_default()),
        );
        let restored_code = peer_set_with_retry(
            store,
            "Code",
            &PeerValue::Text(previous_code.unwrap_or_default()),
        );
        if restored_email && restored_code {
            return;
        }
    }
    // No complete pair to fall back to (a clear, a first
    // registration, or a failed restore): leave nothing
    // importable rather than a mismatched or removed pair.
    let empty = PeerValue::Text(String::new());
    peer_neutralise(store, "Code", &empty);
    peer_neutralise(store, "Email", &empty);
}

/// Export the recent list to the peer slots
/// `RecentFile1..=MAX_RECENT_FILES`. Current slots are
/// written first — deleting everything first, as this export
/// used to, destroyed the peer copy before its replacement
/// landed, and a swallowed delete error on a shrink or clear
/// left the tail in place for a later import to resurrect.
/// Stale slots past the end of the list are tombstoned and
/// deleted (see [`peer_neutralise`]), and a current slot
/// whose write keeps failing is neutralised the same way so
/// its previous entry cannot resurrect in place of the new
/// one.
#[cfg_attr(not(windows), allow(dead_code))]
fn export_recent_files_to_peer(store: &mut impl PeerValueStore, files: &[PathBuf]) {
    let files = &files[..files.len().min(MAX_RECENT_FILES)];
    let empty = PeerValue::Path(PathBuf::new());
    for (i, file) in files.iter().enumerate() {
        let name = format!("RecentFile{}", i + 1);
        if !peer_set_with_retry(store, &name, &PeerValue::Path(file.clone())) {
            peer_neutralise(store, &name, &empty);
        }
    }
    for i in files.len()..MAX_RECENT_FILES {
        peer_neutralise(store, &format!("RecentFile{}", i + 1), &empty);
    }
}

/// Write the `Email`/`Code` pair to the registry peer (see
/// [`export_license_to_peer`] for the failure handling).
/// No-op off Windows or when the key can't be created;
/// callers already treat persistence as log-and-continue.
#[cfg(windows)]
pub fn export_windows_license(record: &LicenseRecord) {
    if let Some(mut store) = windows_peer_store() {
        export_license_to_peer(&mut store, record);
    }
}

#[cfg(not(windows))]
pub fn export_windows_license(_record: &LicenseRecord) {}

/// Write the `Email`/`Code` pair to `path`, preserving every
/// foreign/future key currently in the document verbatim —
/// per-value registry `SetValue` never deletes sibling values,
/// so neither does this save (a register or a clear must not
/// destroy keys a newer version or a hand edit added, including
/// ones added after this process loaded). The pair itself is
/// written as a unit: every caller saves an explicit record
/// (a verified register pair, a registry import, a clear), so
/// a per-key merge against a load snapshot could persist a
/// mismatched pair — one half foreign-edited, one half ours —
/// that no longer verifies. Case-variant spellings of the pair
/// are removed instead of being left as stale shadows of the
/// canonical keys (the original document is `.bak`-preserved
/// by the lossy check), and a salvaged partial document keeps
/// its intact foreign keys while the torn original is
/// `.bak`-preserved by the corrupt guard. The read-merge-write
/// runs under the same per-path save lock as the settings
/// merge so a concurrent save cannot clobber the foreign keys
/// this one just read, or vice versa.
pub fn save_license_to(path: &Path, record: &LicenseRecord) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        ensure_config_dir(dir)?;
    }
    preserve_store_before_save(path, StoreShape::Object, license_document_is_lossy);
    let _save_lock = acquire_settings_save_lock(path);
    let mut merged = match read_store_text(path)
        .ok()
        .and_then(|text| parse_store_value(&text))
    {
        Some(serde_json::Value::Object(map)) => map,
        _ => serde_json::Map::new(),
    };
    // Recognized padded spellings heal into the canonical
    // pair; ambiguous padded spellings are foreign and stay.
    let padded = unambiguous_padded_keys(merged.keys().map(String::as_str), &["Email", "Code"]);
    merged.retain(|key, _| canonical_license_key(key).is_none() && !padded.contains_key(key));
    merged.insert(
        "Email".to_string(),
        serde_json::Value::String(record.email.clone()),
    );
    merged.insert(
        "Code".to_string(),
        serde_json::Value::String(record.code.clone()),
    );
    let json = serde_json::to_string(&serde_json::Value::Object(merged))
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    // Email+Code credentials: `write_json_atomic` creates the tmp file
    // mode 0600 on unix (HKCU per-user ACL analogue) before the rename.
    // The writer's race re-check is told this is the license
    // store, so foreign keys spelling settings keys are judged
    // by identity against the merged payload, not as settings.
    write_json_atomic_within(path, &json, Some(WriterStoreContext::License))
}

// ---------------- Windows registry import (E1) ----------------

/// `HKCU\Software\OpenMacroRecorder` — the specified only store.
#[cfg(windows)]
const REGISTRY_SUBKEY: &str = r"Software\OpenMacroRecorder";

#[cfg(windows)]
fn registry_key() -> Option<winreg::RegKey> {
    winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER)
        .open_subkey(REGISTRY_SUBKEY)
        .ok()
}

/// `RegistryKey.GetValue(name, default)` + `(int)` cast — .NET stores
/// ints as REG_DWORD; REG_SZ numerals are accepted for foreign writers.
#[cfg(windows)]
fn reg_i32(key: &winreg::RegKey, name: &str, default: i32) -> i32 {
    reg_i32_opt(key, name).unwrap_or(default)
}

#[cfg(windows)]
fn reg_i32_opt(key: &winreg::RegKey, name: &str) -> Option<i32> {
    if let Ok(v) = key.get_value::<u32, _>(name) {
        return Some(v as i32);
    }
    if let Ok(v) = key.get_value::<u64, _>(name) {
        return i32::try_from(v).ok();
    }
    key.get_value::<String, _>(name)
        .ok()
        .and_then(|s| s.trim().parse::<i32>().ok())
}

/// `Convert.ToBoolean(GetValue(name, default))` — bools land as
/// REG_DWORD 0/1 via `SetValue`; REG_SZ "true"/"false" also parses.
#[cfg(windows)]
fn reg_bool(key: &winreg::RegKey, name: &str, default: bool) -> bool {
    if let Some(v) = reg_i32_opt(key, name) {
        return v != 0;
    }
    if let Ok(s) = key.get_value::<String, _>(name) {
        return matches!(s.trim().to_ascii_lowercase().as_str(), "true" | "1" | "yes");
    }
    default
}

/// Read `Settings.Load`'s registry table verbatim — every `GetValue`
/// default mirrored, including the `HideRecordingConfimation` typo and
/// the `PausePlayKey == 19` migration. Window geometry uses `-1` (unset)
/// ONLY for missing values: the specified screen-relative defaults are computed
/// at apply time, which our `-1` sentinel already reproduces. A stored
/// `-1` is NOT unset — the specified `WindowTop`/`WindowLeft` getters clamp any
/// stored `<0` to 0 (audit F1) — so it is normalized to 0 here, the same
/// rewrite [`normalize_stored_window_origin`] applies to JSON.
#[cfg(windows)]
fn import_windows_registry_settings() -> Option<Settings> {
    let key = registry_key()?;
    let ctrl = HotkeyModifiers::CONTROL.0;
    let alt_ctrl = HotkeyModifiers::ALT.0 | HotkeyModifiers::CONTROL.0;
    let mut s = Settings {
        playback_speed: reg_i32(&key, "PlaybackSpeed", 5),
        record_mouse_moves: reg_bool(&key, "RecordMouseMoves", true),
        number_of_playbacks: reg_i32(&key, "NumberOfPlaybacks", 1),
        auto_play_shell_open: reg_bool(&key, "AutoPlayShellOpen", false),
        enable_keyboard_recording: reg_bool(&key, "EnableKeyboardRecording", true),
        enable_mouse_recording: reg_bool(&key, "EnableMouseRecording", true),
        auto_close_shell_open: reg_bool(&key, "AutoCloseShellOpen", false),
        start_maximized: reg_bool(&key, "StartMaximized", false),
        abort_play_key: reg_i32(&key, "AbortPlayKey", 81),
        abort_play_key_mod: HotkeyModifiers(reg_i32(&key, "AbortPlayKeyMod", ctrl)),
        abort_rec_key: reg_i32(&key, "AbortRecKey", 81),
        abort_rec_key_mod: HotkeyModifiers(reg_i32(&key, "AbortRecKeyMod", ctrl)),
        pause_play_key: reg_i32(&key, "PausePlayKey", 80),
        pause_play_key_mod: HotkeyModifiers(reg_i32(&key, "PausePlayKeyMod", ctrl)),
        record_key: reg_i32(&key, "RecordKey", 82),
        record_key_mod: HotkeyModifiers(reg_i32(&key, "RecordKeyMod", ctrl)),
        step_by_step_play_key: reg_i32(&key, "StepByStepPlayKey", 121),
        step_by_step_play_key_mod: HotkeyModifiers(reg_i32(&key, "StepByStepPlayKeyMod", alt_ctrl)),
        spy_mode: reg_bool(&key, "SpyMode", false),
        standart_toolbar: reg_bool(&key, "StandartToolbar", true),
        insert_toolbar: reg_bool(&key, "InsertToolbar", true),
        playback_ignore_timeouts: reg_bool(&key, "PlaybackIgnoreTimeouts", false),
        hide_play_wnd: reg_bool(&key, "HidePlayWnd", false),
        dont_restore_mouse_position_after_playback: reg_bool(
            &key,
            "DontRestoreMousePositionAfterPlayback",
            false,
        ),
        record_relative_mouse_coords: reg_bool(&key, "RecordRelativeMouseCoords", false),
        record_mouse_offsets: reg_bool(&key, "RecordMouseOffsets", false),
        invert_mouse_buttons: reg_bool(&key, "InvertMouseButtons", false),
        pause_on_mouse: reg_bool(&key, "PauseOnMouse", false),
        block_input_on_playback: reg_bool(&key, "BlockInputOnPlayback", false),
        disable_startup_screen: reg_bool(&key, "DisableStartupScreen", false),
        check_for_updates: reg_bool(&key, "CheckForUpdates", true),
        play_rec_forms_on_the_right: reg_bool(&key, "PlayRecFormsOnTheRight", false),
        // Registry keeps the specified behaviour "Confimation" typo; JSON does not.
        hide_recording_confirmation: reg_bool(&key, "HideRecordingConfimation", false),
        // Stored -1 clamps to 0 like every other negative (C# getter);
        // only a MISSING value keeps the -1 unset sentinel (audit F1) —
        // same rule as the JSON path via [`stored_window_origin`].
        window_top: stored_window_origin(reg_i32_opt(&key, "WindowTop")),
        window_left: stored_window_origin(reg_i32_opt(&key, "WindowLeft")),
        window_width: reg_i32_opt(&key, "WindowWidth").unwrap_or(-1),
        window_height: reg_i32_opt(&key, "WindowHeight").unwrap_or(-1),
        ..Settings::default()
    };
    // `Settings.Load` migrates PausePlayKey==19 right after reading.
    apply_pause_play_key_migration(&mut s);
    Some(s)
}

/// One `Hotkey{n}` row as read by the launcher's
/// `LoadHotkeysFromRegistry` — `(key VK, modifiers, path, enabled)`.
/// The path is a `PathBuf`, not a `String`: a Windows file name may
/// hold unpaired surrogates, and the registry round-trip below moves
/// raw `REG_SZ` wide units so such a name survives verbatim instead
/// of baking in U+FFFD (same treatment as the `LastOpenFile`
/// hand-off in `single_instance`).
pub type LauncherHotkeyRow = (i32, i32, PathBuf, bool);

/// One `Hotkey{n}path` registry value as a verbatim path: raw
/// `REG_SZ`/`REG_EXPAND_SZ` wide units rebuilt with
/// `OsString::from_wide` (unpaired surrogates intact); anything else
/// (missing, DWORD, …) is the empty path.
#[cfg(windows)]
fn reg_path_value(key: &winreg::RegKey, name: &str) -> PathBuf {
    let Ok(raw) = key.get_raw_value(name) else {
        return PathBuf::new();
    };
    if raw.vtype != winreg::enums::REG_SZ && raw.vtype != winreg::enums::REG_EXPAND_SZ {
        return PathBuf::new();
    }
    let units = crate::single_instance::wide_units_from_reg_sz_bytes(&raw.bytes);
    PathBuf::from(<std::ffi::OsString as std::os::windows::ffi::OsStringExt>::from_wide(&units))
}

/// `MacroHotkeyCollection.LoadHotkeysFromRegistry` — reads
/// `Hotkey{n}key/modifier/path/enabled` under the same HKCU key until
/// `Hotkey{n}key` is missing or `-1` (the specified `for(;;num++)` break).
/// `None` off Windows or when the subkey is absent. The reference
/// `MacroHotkeyCollection.LoadHotkeysFromRegistry` calls
/// `OpenSubKey(...).GetValue(...)` UNGUARDED — an absent subkey NREs
/// there; we return `None` instead (callers treat `None` as "no
/// import" and fall back to the JSON/default store, equivalent for
/// the empty case).
#[cfg(windows)]
pub fn import_windows_launcher_hotkeys() -> Option<Vec<LauncherHotkeyRow>> {
    let key = registry_key()?;
    let mut rows = Vec::new();
    for num in 1usize.. {
        let vk = reg_i32(&key, &format!("Hotkey{num}key"), -1);
        if vk == -1 {
            break;
        }
        // `GetValue(name, -1)` + `Convert.ToInt32` — missing or
        // non-numeric modifier lands as -1 (all modifier bits set).
        let modifier = reg_i32(&key, &format!("Hotkey{num}modifier"), -1);
        // Raw `REG_SZ` units, never through a lossy `String`, so a
        // path with unpaired surrogates imports verbatim. Missing or
        // non-string values (e.g. a DWORD path — `GetValue(name)` +
        // `.ToString()` would keep those; garbage-in edge only) drop
        // to the empty path.
        let path = reg_path_value(&key, &format!("Hotkey{num}path"));
        let enabled = reg_i32(&key, &format!("Hotkey{num}enabled"), 1) == 1;
        rows.push((vk, modifier, path, enabled));
    }
    Some(rows)
}

#[cfg(not(windows))]
pub fn import_windows_launcher_hotkeys() -> Option<Vec<LauncherHotkeyRow>> {
    None
}

/// Write the launcher hotkeys to the registry peer: the
/// current entries at `Hotkey{n}` (n = index+1, `enabled` as
/// DWORD 1/0), then removal of every stale row value still
/// present past the end of the list — see
/// [`hotkey_export_plan`] for why the cleanup is driven by
/// the values actually in the key rather than a fixed row
/// range, and why writes precede deletes. Within a row the
/// `key` value is written last: the import stops at the
/// first missing `Hotkey{n}key`, so a newly appearing row
/// becomes visible only once its modifier/path/enabled are
/// in place instead of importing with defaults. No-op off
/// Windows or when the key can't be created; individual
/// value errors are best-effort like the other peer exports.
#[cfg(windows)]
pub fn export_windows_launcher_hotkeys(rows: &[LauncherHotkeyRow]) {
    let Ok((key, _)) =
        winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER).create_subkey(REGISTRY_SUBKEY)
    else {
        return;
    };
    let mut existing: Vec<String> = Vec::new();
    let mut enumeration_complete = true;
    for entry in key.enum_values() {
        match entry {
            Ok((name, _)) => existing.push(name),
            Err(_) => enumeration_complete = false,
        }
    }
    if !enumeration_complete {
        // A value the enumeration could not name might be a
        // stale row the plan would otherwise keep. Seed the
        // historically cleaned range so those rows are still
        // deleted (deleting an absent value is a no-op error);
        // rows past it can only be found by enumeration.
        for num in (rows.len() + 1)..256usize {
            for suffix in ["key", "modifier", "path", "enabled"] {
                existing.push(format!("Hotkey{num}{suffix}"));
            }
        }
    }
    for op in hotkey_export_plan(&existing, rows.len()) {
        match op {
            HotkeyExportOp::WriteRow(n) => {
                let (vk, mods, path, enabled) = &rows[n - 1];
                // `SetValue(name, int)` writes REG_DWORD; VK/modifier
                // values are non-negative in practice (`as u32`
                // preserves the bits).
                let _ = key.set_value(format!("Hotkey{n}modifier"), &(*mods as u32));
                // `SetValue(name, string)` infers REG_SZ; write the
                // raw wide units so unpaired surrogates in the name
                // survive verbatim.
                let raw = winreg::RegValue {
                    bytes: crate::single_instance::reg_sz_bytes_from_wide_units(
                        std::os::windows::ffi::OsStrExt::encode_wide(path.as_os_str()),
                    ),
                    vtype: winreg::enums::REG_SZ,
                };
                let _ = key.set_raw_value(format!("Hotkey{n}path"), &raw);
                let _ = key.set_value(format!("Hotkey{n}enabled"), &(*enabled as u32));
                // Commit marker last (see the doc comment).
                let _ = key.set_value(format!("Hotkey{n}key"), &(*vk as u32));
            }
            HotkeyExportOp::DeleteValue(name) => {
                let _ = key.delete_value(name);
            }
        }
    }
}

#[cfg(not(windows))]
pub fn export_windows_launcher_hotkeys(_rows: &[LauncherHotkeyRow]) {}

/// One step of a launcher-hotkey registry export, in execution
/// order. Extracted as a pure plan so the ordering and the
/// stale-row cleanup are testable off Windows.
#[derive(Debug, PartialEq, Eq)]
enum HotkeyExportOp {
    /// Write row `n` (1-based) in full.
    WriteRow(usize),
    /// Delete the named registry value.
    DeleteValue(String),
}

/// Plan a hotkey export against the value names currently in
/// the registry key: write every current row first, then
/// delete each present `Hotkey{n}{suffix}` value whose row is
/// past the current list (row 0 included — the import never
/// reads it). Deleting only a fixed 1..=255 range, as this
/// export used to, left rows past 255 behind whenever a list
/// that large shrank: the store cap is
/// [`MAX_LAUNCHER_ENTRIES`], so such rows are written and
/// read back, and a later export growing past 255 again made
/// the stale tail contiguous and resurrected deleted
/// hotkeys on import. Writing before deleting also means a
/// failed or interrupted export leaves the previous peer
/// copy (or a superset of the new one) instead of the
/// delete-first prefix the import would silently accept as
/// the whole list. Foreign values sharing the key are never
/// touched; name matching is case-insensitive like the
/// registry itself, and deletions keep the original
/// spelling.
fn hotkey_export_plan(existing: &[String], row_count: usize) -> Vec<HotkeyExportOp> {
    const SUFFIXES: [&str; 4] = ["key", "modifier", "path", "enabled"];
    let mut stale: Vec<(usize, usize, String)> = existing
        .iter()
        .filter_map(|name| {
            let lower = name.to_ascii_lowercase();
            let rest = lower.strip_prefix("hotkey")?;
            let digits_len = rest.bytes().take_while(u8::is_ascii_digit).count();
            if digits_len == 0 {
                return None;
            }
            let (digits, suffix) = rest.split_at(digits_len);
            let suffix_idx = SUFFIXES.iter().position(|s| *s == suffix)?;
            let row: usize = digits.parse().ok()?;
            (row == 0 || row > row_count).then(|| (row, suffix_idx, name.clone()))
        })
        .collect();
    stale.sort();
    stale.dedup();
    (1..=row_count)
        .map(HotkeyExportOp::WriteRow)
        .chain(
            stale
                .into_iter()
                .map(|(_, _, name)| HotkeyExportOp::DeleteValue(name)),
        )
        .collect()
}

/// Launcher `Settings` static ctor (reference
/// the specification): `_startMinimized =
/// Convert.ToBoolean(GetValue("StartLauncherMinimized", true))` —
/// REG_DWORD 0/1 like every other C# bool value, default **true**.
/// `None` off Windows or when the subkey is absent; a present key with
/// no value yields `Some(true)` (the `GetValue` default).
#[cfg(windows)]
pub fn import_windows_launcher_minimized() -> Option<bool> {
    let key = registry_key()?;
    Some(reg_bool(&key, "StartLauncherMinimized", true))
}

#[cfg(not(windows))]
pub fn import_windows_launcher_minimized() -> Option<bool> {
    None
}

/// `Settings.StartMinimized` setter — `SetValue("StartLauncherMinimized",
/// value)` writes a C# bool as REG_DWORD 0/1, same as the other bool
/// values in this store. No-op off Windows or when the key can't be
/// created (the specified `CreateSubKey`+`SetValue` errors propagate; our
/// callers already log-and-continue like `export_windows_launcher_hotkeys`).
#[cfg(windows)]
pub fn export_windows_launcher_minimized(minimized: bool) {
    let Ok((key, _)) =
        winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER).create_subkey(REGISTRY_SUBKEY)
    else {
        return;
    };
    // `SetValue(name, bool)` infers REG_DWORD; `as u32` keeps the
    // 0/1 bits identical to the `Hotkey{n}enabled` export above.
    let _ = key.set_value("StartLauncherMinimized", &(minimized as u32));
}

#[cfg(not(windows))]
pub fn export_windows_launcher_minimized(_minimized: bool) {}

/// `EditCSharpForm_FormClosed` (`MacroRecorder/MacroRecorder/
/// the specification`): `CreateSubKey("Software\\OpenMacroRecorder\\Macro
/// Recorder").SetValue("csFormPosition", Width + "," + Height)` — a
/// REG_SZ "W,H" write under the same HKCU key on EVERY dialog close,
/// unconditional (no try/catch, fires for OK/Cancel/X alike). The
/// port's `csharp_form_size.txt` is the persistence layer; this
/// write-through keeps the specified behaviour C# app's stored editor size in
/// sync — the same compatibility `export_windows_launcher_*` gives the
/// launcher stores. No-op off Windows or when the key can't be
/// created (the specified `CreateSubKey`+`SetValue` errors propagate; our
/// callers already log-and-continue like the launcher exports).
#[cfg(windows)]
pub fn export_windows_csharp_form_size(width: i32, height: i32) {
    let Ok((key, _)) =
        winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER).create_subkey(REGISTRY_SUBKEY)
    else {
        return;
    };
    // `SetValue(name, string)` infers REG_SZ — identical payload to
    // the file store's "W,H".
    let _ = key.set_value("csFormPosition", &format!("{width},{height}"));
}

#[cfg(not(windows))]
pub fn export_windows_csharp_form_size(_width: i32, _height: i32) {}

/// Read the `Email`/`Code` pair from the registry peer.
/// Only a complete pair imports (see
/// [`license_record_from_peer`]): returning a partial pair
/// would write it into `license.json`, shadowing a complete
/// pair written to the peer later.
#[cfg(windows)]
fn import_windows_registry_license() -> Option<LicenseRecord> {
    let key = registry_key()?;
    license_record_from_peer(
        key.get_value::<String, _>("Email").unwrap_or_default(),
        key.get_value::<String, _>("Code").unwrap_or_default(),
    )
}

/// Write the recent list to the registry peer slots (see
/// [`export_recent_files_to_peer`] for the ordering and
/// failure handling). No-op off Windows or when the key
/// can't be created.
#[cfg(windows)]
pub fn export_windows_recent_files(files: &[PathBuf]) {
    if let Some(mut store) = windows_peer_store() {
        export_recent_files_to_peer(&mut store, files);
    }
}

#[cfg(not(windows))]
pub fn export_windows_recent_files(_files: &[PathBuf]) {}

/// `RecentFiles.LoadFromRegistry` — `RecentFile1..5` in order, empties
/// skipped, cap [`MAX_RECENT_FILES`].
#[cfg(windows)]
fn import_windows_registry_recent_files() -> Vec<PathBuf> {
    let Some(key) = registry_key() else {
        return Vec::new();
    };
    (1..=MAX_RECENT_FILES as u32)
        .map(|i| reg_path_value(&key, &format!("RecentFile{i}")))
        .filter(|path| !path.as_os_str().is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// Recent entries as paths, for asserting/constructing the
    /// `Vec<PathBuf>` recent list from plain spellings.
    fn recent_paths(paths: &[&str]) -> Vec<PathBuf> {
        paths.iter().map(PathBuf::from).collect()
    }

    fn temp_file(name: &str) -> PathBuf {
        // `name` must be unique per test: the dir is keyed on it so
        // parallel tests never share a file.
        let dir = std::env::temp_dir().join(format!(
            "openrecorder-engine-test-{}-{}",
            std::process::id(),
            name
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir.join("data.json")
    }

    #[test]
    fn relative_base_dir_counts_as_missing() {
        // A relative `HOME` (or `.`) with no absolute
        // `XDG_CONFIG_HOME` makes `BaseDirs` return a
        // cwd-relative config path; accepting it would root
        // every store under the launch directory instead of the
        // user's config home. It must read as "no config
        // directory", like a missing one, while an absolute
        // path passes through untouched.
        for relative in [
            "relative/home/.config/OpenMacroRecorder",
            "./.config/OpenMacroRecorder",
            ".config/OpenMacroRecorder",
            "",
        ] {
            assert_eq!(
                absolute_base_dir(Some(PathBuf::from(relative))),
                None,
                "{relative:?}"
            );
        }
        assert_eq!(absolute_base_dir(None), None);
        let absolute = std::env::temp_dir().join("OpenMacroRecorder");
        assert!(absolute.is_absolute());
        assert_eq!(absolute_base_dir(Some(absolute.clone())), Some(absolute));
    }

    /// The config directory itself must be owner-only on unix.
    /// The stores inside it are already owner-only, but a
    /// group/world-traversable directory still lets another
    /// local user enumerate its entries and reach anything
    /// whose own mode is wider (a legacy store, a backup slot,
    /// a macro the user saved there). A freshly created config
    /// dir is made `0700`, and a wide-open one left by an older
    /// build is tightened on save — but only the app's own
    /// directory: a symlinked config dir (dotfiles-managed)
    /// keeps its target's mode, and an unrelated existing
    /// directory a store path happens to point into is never
    /// chmod-ed.
    #[cfg(unix)]
    #[test]
    fn config_dir_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777;
        let root = std::env::temp_dir().join(format!(
            "openrecorder-engine-test-{}-config-dir-mode",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);

        // Fresh config dir (with a missing parent chain): the
        // leaf is owner-only, ancestors keep the default mode.
        let fresh = root.join("fresh").join(APP_DIR_NAME);
        save_settings_to(&fresh.join(SETTINGS_FILE), &Settings::default()).unwrap();
        assert_eq!(mode(&fresh) & 0o077, 0, "fresh config dir is traversable");
        assert_eq!(mode(&fresh), 0o700);

        // Wide-open config dir left by an older build: tightened
        // on save, owner bits kept.
        let legacy = root.join("legacy").join(APP_DIR_NAME);
        fs::create_dir_all(&legacy).unwrap();
        fs::set_permissions(&legacy, fs::Permissions::from_mode(0o755)).unwrap();
        save_settings_to(&legacy.join(SETTINGS_FILE), &Settings::default()).unwrap();
        assert_eq!(mode(&legacy), 0o700, "legacy config dir not tightened");

        // A symlinked config dir is followed for the save, but
        // its target's mode is never tightened through the link.
        let target = root.join("shared-target");
        fs::create_dir_all(&target).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
        let link_parent = root.join("linked");
        fs::create_dir_all(&link_parent).unwrap();
        let link = link_parent.join(APP_DIR_NAME);
        std::os::unix::fs::symlink(&target, &link).unwrap();
        save_settings_to(&link.join(SETTINGS_FILE), &Settings::default()).unwrap();
        assert_eq!(mode(&target), 0o755, "symlink target was chmod-ed");

        // An unrelated existing directory is not the app's to
        // chmod, even when a store is saved into it directly.
        let unrelated = root.join("unrelated");
        fs::create_dir_all(&unrelated).unwrap();
        fs::set_permissions(&unrelated, fs::Permissions::from_mode(0o755)).unwrap();
        save_settings_to(&unrelated.join(SETTINGS_FILE), &Settings::default()).unwrap();
        assert_eq!(mode(&unrelated), 0o755, "unrelated dir was chmod-ed");

        let _ = fs::remove_dir_all(&root);
    }

    /// Child half of
    /// [`fresh_config_dir_survives_extreme_umask`]: runs only
    /// when the parent test re-execs this binary with the
    /// target directory and umask in the environment (umask is
    /// process-wide, so setting it in-process would race the
    /// parallel tests). Without the environment it is a no-op.
    #[cfg(unix)]
    #[test]
    fn extreme_umask_first_save_child() {
        let (Ok(dir), Ok(mask)) = (
            std::env::var("OMR_EXTREME_UMASK_CHILD_DIR"),
            std::env::var("OMR_EXTREME_UMASK_CHILD_MASK"),
        ) else {
            return;
        };
        let mask = u32::from_str_radix(&mask, 8).unwrap();
        // SAFETY: umask has no preconditions; this process runs
        // only this test (the parent passes `--exact`).
        unsafe { libc::umask(mask as libc::mode_t) };
        save_settings_to(&Path::new(&dir).join(SETTINGS_FILE), &Settings::default()).unwrap();
    }

    /// `mkdir`'s mode is masked by the process umask, so under
    /// an extreme umask (`0777`, or `0277` stripping owner
    /// write) a first-run config dir was minted `0000`/`0500`
    /// despite the requested `0700` — untraversable or
    /// unwritable, and with a missing ancestor chain the leaf
    /// could not even be created inside its `0000` parent, so
    /// the first save failed on every launch until the user
    /// chmod-ed by hand. A directory this call creates must
    /// land with owner access restored (the leaf exactly
    /// `0700`), while an existing read-only leaf keeps the
    /// preserve-owner-bits behaviour pinned above.
    #[cfg(unix)]
    #[test]
    fn fresh_config_dir_survives_extreme_umask() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777;
        let root = std::env::temp_dir().join(format!(
            "openrecorder-engine-test-{}-config-dir-umask",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        for mask in [0o777u32, 0o277] {
            let parent = root.join(format!("mask-{mask:o}"));
            let dir = parent.join(APP_DIR_NAME);
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "settings_store::tests::extreme_umask_first_save_child",
                    "--nocapture",
                ])
                .env("OMR_EXTREME_UMASK_CHILD_DIR", &dir)
                .env("OMR_EXTREME_UMASK_CHILD_MASK", format!("{mask:o}"))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "first save under umask {mask:o} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(mode(&dir), 0o700, "leaf under umask {mask:o}");
            assert_eq!(
                mode(&parent) & 0o700,
                0o700,
                "created ancestor under umask {mask:o} lacks owner access"
            );
            assert!(dir.join(SETTINGS_FILE).exists());
        }

        let _ = fs::remove_dir_all(&root);
    }

    /// The missing-entry write heal must keep every guard the
    /// owner-only tightening has: only an app-owned real
    /// directory with the entry actually missing gets its
    /// owner write bit back. An existing entry (even a
    /// dangling symlink), a symlinked leaf, and an unrelated
    /// directory all stay read-only.
    #[cfg(unix)]
    #[test]
    fn owner_write_heal_for_missing_entry_respects_guards() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777;
        let root = std::env::temp_dir().join(format!(
            "openrecorder-engine-test-{}-write-heal-guards",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let heal = |dir: &Path| {
            restore_owner_write_for_missing_entry(dir, &[APP_DIR_NAME], "config.ini");
        };
        let read_only_leaf = |parent: &str| {
            let dir = root.join(parent).join(APP_DIR_NAME);
            fs::create_dir_all(&dir).unwrap();
            dir
        };

        // Missing entry: owner write restored, owner read kept.
        let missing = read_only_leaf("missing");
        fs::set_permissions(&missing, fs::Permissions::from_mode(0o500)).unwrap();
        heal(&missing);
        assert_eq!(mode(&missing), 0o700, "missing-entry leaf not healed");

        // Existing entry: a read-only leaf stays read-only.
        let existing = read_only_leaf("existing");
        fs::write(existing.join("config.ini"), "marker").unwrap();
        fs::set_permissions(&existing, fs::Permissions::from_mode(0o500)).unwrap();
        heal(&existing);
        assert_eq!(mode(&existing), 0o500, "existing-entry leaf was chmod-ed");

        // A dangling symlink entry still counts as existing:
        // creating its target needs write on the target's
        // parent, not on this leaf.
        let dangling = read_only_leaf("dangling");
        std::os::unix::fs::symlink(root.join("no-such-target.ini"), dangling.join("config.ini"))
            .unwrap();
        fs::set_permissions(&dangling, fs::Permissions::from_mode(0o500)).unwrap();
        heal(&dangling);
        assert_eq!(mode(&dangling), 0o500, "dangling-entry leaf was chmod-ed");

        // A symlinked leaf keeps its target's mode.
        let target = root.join("shared-target");
        fs::create_dir_all(&target).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o500)).unwrap();
        let link_parent = root.join("linked");
        fs::create_dir_all(&link_parent).unwrap();
        let link = link_parent.join(APP_DIR_NAME);
        std::os::unix::fs::symlink(&target, &link).unwrap();
        heal(&link);
        assert_eq!(mode(&target), 0o500, "symlink target was chmod-ed");

        // An unrelated directory is never chmod-ed.
        let unrelated = root.join("unrelated");
        fs::create_dir_all(&unrelated).unwrap();
        fs::set_permissions(&unrelated, fs::Permissions::from_mode(0o500)).unwrap();
        heal(&unrelated);
        assert_eq!(mode(&unrelated), 0o500, "unrelated dir was chmod-ed");

        for dir in [&missing, &existing, &dangling, &target, &unrelated] {
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn defaults_match_csharp_table() {
        let s = Settings::default();
        assert_eq!(s.number_of_playbacks, 1);
        assert_eq!(s.playback_speed, 5);
        assert!(!s.pause_on_mouse && !s.block_input_on_playback);
        assert!(!s.dont_restore_mouse_position_after_playback);
        assert!(!s.hide_play_wnd && !s.playback_ignore_timeouts);
        assert!(s.enable_keyboard_recording && s.enable_mouse_recording);
        assert!(s.record_mouse_moves);
        assert!(!s.record_mouse_offsets && !s.record_relative_mouse_coords);
        assert!(!s.invert_mouse_buttons && !s.hide_recording_confirmation);
        assert_eq!(s.abort_play_key, 0x51);
        assert_eq!(s.pause_play_key, 0x50);
        assert_eq!(s.record_key, 0x52);
        assert_eq!(s.abort_play_key_mod, HotkeyModifiers::CONTROL);
        assert_eq!(s.pause_play_key_mod, HotkeyModifiers::CONTROL);
        assert_eq!(s.record_key_mod, HotkeyModifiers::CONTROL);
        assert_eq!(
            s.step_by_step_play_key_mod,
            HotkeyModifiers::CONTROL | HotkeyModifiers::ALT
        );
        assert_eq!(s.step_by_step_play_key, 0x79);
        assert_eq!(s.abort_rec_key, 0x51);
        assert_eq!(s.abort_rec_key_mod, HotkeyModifiers::CONTROL);
        assert!(!s.auto_close_shell_open && !s.play_rec_forms_on_the_right);
        assert!(!s.start_maximized && !s.disable_startup_screen);
        assert!(!s.spy_mode && !s.auto_play_shell_open);
        assert!(s.standart_toolbar && s.insert_toolbar && s.check_for_updates);
        assert_eq!(s.window_top, -1);
        assert_eq!(s.window_left, -1);
        assert_eq!(s.window_width, -1);
        assert_eq!(s.window_height, -1);
    }

    #[test]
    fn missing_file_yields_defaults() {
        // temp_file creates the dir but never writes data.json.
        let path = temp_file("missing");
        assert_eq!(
            serde_json::to_string(&load_settings_from(&path)).unwrap(),
            serde_json::to_string(&Settings::default()).unwrap()
        );
    }

    #[test]
    fn corrupt_file_yields_defaults() {
        let path = temp_file("corrupt");
        fs::write(&path, b"{ not json !!!").unwrap();
        let loaded = load_settings_from(&path);
        assert_eq!(loaded.playback_speed, Settings::default().playback_speed);
        assert_eq!(loaded.pause_play_key, 0x50);
    }

    #[test]
    fn corrupt_store_preserved_as_bak_on_save() {
        // A truncated store loads as defaults; the first save must
        // not destroy the (mostly recoverable) original bytes.
        let path = temp_file("corrupt-bak-settings");
        let original = b"{\"PlaybackSpeed\": 9, \"NumberOfPlaybacks\": 7";
        fs::write(&path, original).unwrap();
        let loaded = load_settings_from(&path);
        save_settings_to(&path, &loaded).unwrap();
        let bak = path.with_file_name("data.json.bak");
        assert_eq!(fs::read(&bak).unwrap(), original);
        // The store itself now holds valid JSON again.
        assert!(
            serde_json::from_str::<serde_json::Value>(&fs::read_to_string(&path).unwrap()).is_ok()
        );

        // Recent (array shape) and license (object shape) alike.
        let path = temp_file("corrupt-bak-recent");
        fs::write(&path, b"[\"/a.mcr\", \"/b.mcr\"").unwrap();
        save_recent_files_to(&path, &["/c.mcr".into()]).unwrap();
        assert_eq!(
            fs::read(path.with_file_name("data.json.bak")).unwrap(),
            b"[\"/a.mcr\", \"/b.mcr\""
        );

        let path = temp_file("corrupt-bak-license");
        fs::write(&path, b"{\"Email\": \"a@b.c\", \"Code\": \"XYZ").unwrap();
        save_license_to(&path, &LicenseRecord::default()).unwrap();
        assert_eq!(
            fs::read(path.with_file_name("data.json.bak")).unwrap(),
            b"{\"Email\": \"a@b.c\", \"Code\": \"XYZ"
        );
    }

    #[test]
    fn salvage_truncated_settings_keeps_good_fields() {
        // Missing final `}` (torn write / sync splice): the fields
        // that are intact must survive instead of the whole document
        // resetting to defaults.
        let path = temp_file("salvage-truncated");
        fs::write(&path, b"{\"PlaybackSpeed\": 9, \"NumberOfPlaybacks\": 7").unwrap();
        let loaded = load_settings_from(&path);
        assert_eq!(loaded.playback_speed, 9);
        assert_eq!(loaded.number_of_playbacks, 7);

        // Truncated mid-member: dangling key, and key+colon with no
        // value — the incomplete member drops, siblings survive.
        fs::write(&path, b"{\"PlaybackSpeed\": 8, \"NumberOfPlay").unwrap();
        let loaded = load_settings_from(&path);
        assert_eq!(loaded.playback_speed, 8);
        assert_eq!(loaded.number_of_playbacks, 1);

        fs::write(&path, b"{\"PlaybackSpeed\": 8, \"NumberOfPlaybacks\":").unwrap();
        let loaded = load_settings_from(&path);
        assert_eq!(loaded.playback_speed, 8);
        assert_eq!(loaded.number_of_playbacks, 1);

        // Unterminated string in the last field (license): earlier
        // fields survive and the partial string is kept as-is.
        let path = temp_file("salvage-unterminated-string");
        fs::write(&path, b"{\"Email\": \"a@b.c\", \"Code\": \"XYZ").unwrap();
        let record = load_license_from(&path);
        assert_eq!(record.email, "a@b.c");
        assert_eq!(record.code, "XYZ");
    }

    #[test]
    fn salvage_bad_number_token_only_kills_that_field() {
        // `NaN`/`Infinity` are not JSON numbers: serde_json
        // rejects the WHOLE document, so one bad field used to reset
        // every setting. Only the bad field may fall back. (A
        // `1e999` spelling IS a JSON number — an integer far
        // outside `i32` — and clamps like any other out-of-range
        // value; see `f64_overflow_and_underflow_spellings_heal_exactly`.)
        let path = temp_file("salvage-nan");
        for bad in ["NaN", "Infinity", "-Infinity"] {
            fs::write(
                &path,
                format!("{{\"PlaybackSpeed\": {bad}, \"NumberOfPlaybacks\": 7}}"),
            )
            .unwrap();
            let loaded = load_settings_from(&path);
            assert_eq!(loaded.playback_speed, 5, "bad token {bad}");
            assert_eq!(loaded.number_of_playbacks, 7, "bad token {bad}");
        }

        // The same words INSIDE a string are data, not tokens: a
        // trailing comma forces the salvage path and the strings
        // must come through verbatim.
        let path = temp_file("salvage-nan-in-string");
        fs::write(&path, b"{\"Email\": \"NaN\", \"Code\": \"Infinity\",}").unwrap();
        let record = load_license_from(&path);
        assert_eq!(record.email, "NaN");
        assert_eq!(record.code, "Infinity");
    }

    #[test]
    fn salvage_lone_surrogate_escape_only_damages_that_string() {
        // A lone `\uD83D` (half of a surrogate pair, e.g. an emoji in
        // a recent-file path written by an escaping tool and then
        // torn/hand-edited) is invalid JSON: serde_json rejects the
        // WHOLE document, and the repair scan used to pass the escape
        // through verbatim so the repaired text failed too — every
        // setting reset to defaults over one damaged string. The
        // damaged code unit must degrade to U+FFFD (the same lossy
        // fallback the byte decoder uses) while siblings survive.
        let path = temp_file("salvage-lone-surrogate");
        fs::write(
            &path,
            br#"{"PlaybackSpeed": 9, "FutureKey": "x\uD83Dy", "NumberOfPlaybacks": 7}"#,
        )
        .unwrap();
        let loaded = load_settings_from(&path);
        assert_eq!(loaded.playback_speed, 9);
        assert_eq!(loaded.number_of_playbacks, 7);

        // Lone low surrogate, high surrogate followed by a non-low
        // escape, and a valid pair (must stay the real character)
        // in the recent-files store.
        let path = temp_file("salvage-surrogate-recent");
        fs::write(
            &path,
            br#"["/a\uDE00.mcr", "/b\uD83D\u0041.mcr", "/c\uD83D\uDE00.mcr"]"#,
        )
        .unwrap();
        assert_eq!(
            load_recent_files_from(&path),
            recent_paths(&["/a\u{fffd}.mcr", "/b\u{fffd}A.mcr", "/c\u{1f600}.mcr"])
        );
    }

    #[test]
    fn salvage_trailing_comma_and_truncated_array() {
        let path = temp_file("salvage-trailing-comma");
        fs::write(&path, b"{\"PlaybackSpeed\": 9,}").unwrap();
        assert_eq!(load_settings_from(&path).playback_speed, 9);

        let path = temp_file("salvage-recent");
        fs::write(&path, b"[\"/a.mcr\", \"/b.mcr\",]").unwrap();
        assert_eq!(
            load_recent_files_from(&path),
            recent_paths(&["/a.mcr", "/b.mcr"])
        );
        // Truncated array (missing `]`).
        fs::write(&path, b"[\"/a.mcr\", \"/b.mcr\"").unwrap();
        assert_eq!(
            load_recent_files_from(&path),
            recent_paths(&["/a.mcr", "/b.mcr"])
        );
    }

    #[test]
    fn salvage_concatenated_documents_keeps_first() {
        // Two complete documents spliced together (sync conflict /
        // append after a torn save): the first complete document
        // wins instead of every setting resetting to defaults.
        // Saves are atomic replaces, never appends, so there is no
        // evidence the second document is newer; it stays
        // recoverable from the `.bak` preserved on save (below).
        let path = temp_file("salvage-concat");
        fs::write(&path, b"{\"PlaybackSpeed\": 9}{\"PlaybackSpeed\": 1}").unwrap();
        assert_eq!(load_settings_from(&path).playback_speed, 9);

        // Whitespace/newlines and JSONC comments between (and after)
        // the documents do not change the outcome.
        fs::write(
            &path,
            b"// splice\n{\"PlaybackSpeed\": 9}\n  // second copy\n{\"PlaybackSpeed\": 1}\n",
        )
        .unwrap();
        assert_eq!(load_settings_from(&path).playback_speed, 9);
        assert_eq!(
            parse_store_value("{\"a\": 1} /* splice */ {\"a\": 2}  "),
            Some(serde_json::json!({"a": 1}))
        );
        // Trailing garbage after a complete document is dropped the
        // same way.
        assert_eq!(
            parse_store_value("{\"a\": 1} trailing-garbage"),
            Some(serde_json::json!({"a": 1}))
        );

        // Array stores salvage their first document too.
        let path = temp_file("salvage-concat-recent");
        fs::write(&path, b"[\"/a.mcr\"]\n[\"/b.mcr\"]").unwrap();
        assert_eq!(load_recent_files_from(&path), recent_paths(&["/a.mcr"]));

        // A first document that never completes keeps the old
        // whole-document fallback: do not jump to the second
        // document and guess.
        let path = temp_file("salvage-concat-broken-first");
        fs::write(&path, b"{\"PlaybackSpeed\": 9 {\"PlaybackSpeed\": 1}").unwrap();
        assert_eq!(load_settings_from(&path).playback_speed, 5);
        fs::write(&path, b"garbage {\"PlaybackSpeed\": 9}").unwrap();
        assert_eq!(load_settings_from(&path).playback_speed, 5);

        // Salvaged is not valid: the first save still preserves the
        // exact spliced bytes as `.bak` (both documents recoverable
        // by hand) and writes the first document's values.
        let path = temp_file("salvage-concat-bak");
        let original = b"{\"ForeignKey\": \"keep\", \"PlaybackSpeed\": 9}\n{\"PlaybackSpeed\": 1}";
        fs::write(&path, original).unwrap();
        let loaded = load_settings_from(&path);
        assert_eq!(loaded.playback_speed, 9);
        save_settings_to(&path, &loaded).unwrap();
        assert_eq!(
            fs::read(path.with_file_name("data.json.bak")).unwrap(),
            original
        );
        assert!(fs::read_to_string(&path).unwrap().contains("ForeignKey"));
        assert_eq!(load_settings_from(&path).playback_speed, 9);
    }

    #[test]
    fn salvage_jsonc_comments() {
        // A hand-edited store with JSONC comments used to fail
        // salvage entirely and reset every field to defaults.
        let path = temp_file("salvage-jsonc");
        fs::write(
            &path,
            b"// user settings\n{\n  /* speed */ \"PlaybackSpeed\": 9, // fast\n  \"NumberOfPlaybacks\": /* count */ 7\n}\n",
        )
        .unwrap();
        let loaded = load_settings_from(&path);
        assert_eq!(loaded.playback_speed, 9);
        assert_eq!(loaded.number_of_playbacks, 7);

        // Comments hugging tokens, and a trailing comma whose next
        // real token hides behind a comment.
        fs::write(
            &path,
            b"{\"PlaybackSpeed\":9/*fast*/,\"NumberOfPlaybacks\":7//count\n,}",
        )
        .unwrap();
        let loaded = load_settings_from(&path);
        assert_eq!(loaded.playback_speed, 9);
        assert_eq!(loaded.number_of_playbacks, 7);

        // Comment markers inside strings are data, including after
        // an escaped quote.
        let path = temp_file("salvage-jsonc-string");
        fs::write(
            &path,
            br#"{"Email": "a//b@c", "Code": "/*XYZ*/ \" // keep",}"#,
        )
        .unwrap();
        let record = load_license_from(&path);
        assert_eq!(record.email, "a//b@c");
        assert_eq!(record.code, "/*XYZ*/ \" // keep");

        // Braces/quotes inside a block comment do not touch the
        // bracket stack, and block comments do not nest: the first
        // `*/` ends the comment.
        assert_eq!(
            parse_store_value("{\"a\": /* } ] \" { */ 1}"),
            Some(serde_json::json!({"a": 1}))
        );
        assert_eq!(
            parse_store_value("{\"a\": /* outer /* inner */ 2}"),
            Some(serde_json::json!({"a": 2}))
        );

        // Unterminated block comment (torn edit): the intact fields
        // before it survive; a value hidden behind it defaults.
        assert_eq!(
            parse_store_value("{\"a\": 1 /* torn"),
            Some(serde_json::json!({"a": 1}))
        );
        assert_eq!(
            parse_store_value("{\"a\": /* torn"),
            Some(serde_json::json!({"a": null}))
        );
        // Line comment running into EOF without a newline.
        assert_eq!(
            parse_store_value("{\"a\": 1} // torn"),
            Some(serde_json::json!({"a": 1}))
        );

        // A comment-only file has no document; a comment between
        // two concatenated documents still salvages the first.
        assert_eq!(parse_store_value("// nothing\n/* here */"), None);
        assert_eq!(
            parse_store_value("{\"a\": 1} // splice\n{\"a\": 2}"),
            Some(serde_json::json!({"a": 1}))
        );

        // A lone slash is not a comment: it stays a garbage token,
        // so only that field defaults and siblings survive.
        let path = temp_file("salvage-jsonc-lone-slash");
        for bad in ["/", "1/2"] {
            fs::write(
                &path,
                format!("{{\"PlaybackSpeed\": {bad}, \"NumberOfPlaybacks\": 7}}"),
            )
            .unwrap();
            let loaded = load_settings_from(&path);
            assert_eq!(loaded.playback_speed, 5, "lone slash {bad}");
            assert_eq!(loaded.number_of_playbacks, 7, "lone slash {bad}");
        }
    }

    #[test]
    fn salvage_leaves_valid_and_garbage_unchanged() {
        // Valid document: exact values, duplicate keys keep serde's
        // last-wins semantics (no salvage involved).
        let path = temp_file("salvage-valid");
        fs::write(&path, b"{\"PlaybackSpeed\": 9, \"PlaybackSpeed\": 3}").unwrap();
        assert_eq!(load_settings_from(&path).playback_speed, 3);

        // Pure garbage still defaults.
        fs::write(&path, b"{ not json !!!").unwrap();
        assert_eq!(load_settings_from(&path).playback_speed, 5);

        // Two concatenated documents (sync splice) salvage the
        // first complete one; see
        // `salvage_concatenated_documents_keeps_first`.
        fs::write(&path, b"{\"PlaybackSpeed\": 9}{\"PlaybackSpeed\": 1}").unwrap();
        assert_eq!(load_settings_from(&path).playback_speed, 9);
    }

    #[test]
    fn salvageable_store_still_preserved_as_bak_on_save() {
        // Salvageable is not valid: the on-disk bytes are still
        // corrupt, so the first save must preserve them as `.bak`
        // exactly like an unsalvageable store.
        let path = temp_file("salvage-bak");
        let original = b"{\"ForeignKey\": \"keep\", \"PlaybackSpeed\": 9";
        fs::write(&path, original).unwrap();
        let loaded = load_settings_from(&path);
        assert_eq!(loaded.playback_speed, 9);
        save_settings_to(&path, &loaded).unwrap();
        // The per-key merge also reads through salvage: a foreign
        // key in the truncated document is not dropped on save.
        assert!(fs::read_to_string(&path).unwrap().contains("ForeignKey"));
        assert_eq!(
            fs::read(path.with_file_name("data.json.bak")).unwrap(),
            original
        );
        assert_eq!(load_settings_from(&path).playback_speed, 9);
    }

    #[test]
    fn valid_or_empty_store_not_preserved_on_save() {
        let path = temp_file("valid-no-bak");
        fs::write(&path, b"{\"PlaybackSpeed\": 9}").unwrap();
        save_settings_to(&path, &load_settings_from(&path)).unwrap();
        assert!(!path.with_file_name("data.json.bak").exists());

        let path = temp_file("empty-no-bak");
        fs::write(&path, b"  \n").unwrap();
        save_settings_to(&path, &Settings::default()).unwrap();
        assert!(!path.with_file_name("data.json.bak").exists());

        // Wrong shape counts as corrupt even though it parses.
        let path = temp_file("wrong-shape-bak");
        fs::write(&path, b"[{\"PlaybackSpeed\": 9}]").unwrap();
        save_settings_to(&path, &Settings::default()).unwrap();
        assert_eq!(
            fs::read(path.with_file_name("data.json.bak")).unwrap(),
            b"[{\"PlaybackSpeed\": 9}]"
        );
    }

    #[test]
    fn lossy_valid_store_preserved_as_bak_on_save() {
        // A syntactically valid document can still load LOSSY: a
        // wrong-typed or out-of-range known field falls back /
        // clamps at load and the garbage-heal merge then rewrites
        // it on the first save. That used to destroy the original
        // spelling silently (the corrupt guard saw a valid
        // document); it must be `.bak`-preserved with a warning,
        // like the launcher store's lossy documents.
        let path = temp_file("lossy-settings-bak");
        let original =
            br#"{"PlaybackSpeed":"fast","EnableKeyboardRecording":"yes","NumberOfPlaybacks":7,"ForeignKey":1}"#;
        fs::write(&path, original).unwrap();
        let loaded = load_settings_from(&path);
        assert_eq!(loaded.playback_speed, 5);
        assert!(loaded.enable_keyboard_recording);
        assert_eq!(loaded.number_of_playbacks, 7);
        save_settings_to(&path, &loaded).unwrap();
        assert_eq!(
            fs::read(path.with_file_name("data.json.bak")).unwrap(),
            original
        );
        // The save still healed the garbage and kept the foreign
        // key and the intact sibling.
        let healed = fs::read_to_string(&path).unwrap();
        assert!(healed.contains("\"ForeignKey\":1"), "{healed}");
        assert_eq!(load_settings_from(&path).number_of_playbacks, 7);

        // Out-of-range values the sanitize clamps are lossy too.
        let path = temp_file("lossy-settings-clamp-bak");
        let original = br#"{"PlaybackSpeed":1000,"AbortPlayKey":999999}"#;
        fs::write(&path, original).unwrap();
        save_settings_to(&path, &load_settings_from(&path)).unwrap();
        assert_eq!(
            fs::read(path.with_file_name("data.json.bak")).unwrap(),
            original
        );

        // License: a wrong-typed credential field is dropped by
        // the load and healed by the save, so the original is
        // `.bak`-preserved; the foreign key survives the save
        // itself, verbatim.
        let path = temp_file("lossy-license-bak");
        let original = br#"{"Email":123,"Code":"XYZ","FutureKey":true}"#;
        fs::write(&path, original).unwrap();
        let record = load_license_from(&path);
        assert_eq!(record.email, "");
        assert_eq!(record.code, "XYZ");
        save_license_to(&path, &record).unwrap();
        assert_eq!(
            fs::read(path.with_file_name("data.json.bak")).unwrap(),
            original
        );
        assert_eq!(load_license_from(&path).code, "XYZ");
        let doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(doc["FutureKey"], serde_json::json!(true));

        // Recent: non-string / duplicate / over-cap entries are
        // dropped by the load and must not vanish silently.
        let path = temp_file("lossy-recent-bak");
        let original = br#"["/a.mcr",123,"/a.mcr","/b.mcr","/c.mcr","/d.mcr","/e.mcr","/f.mcr"]"#;
        fs::write(&path, original).unwrap();
        let files = load_recent_files_from(&path);
        assert_eq!(files, recent_paths(&["/a.mcr", "/b.mcr", "/c.mcr", "/d.mcr", "/e.mcr"]));
        save_recent_files_to(&path, &files).unwrap();
        assert_eq!(
            fs::read(path.with_file_name("data.json.bak")).unwrap(),
            original
        );
    }

    #[test]
    fn duplicate_key_store_preserved_as_bak_on_save() {
        // A shadowed duplicate key is invisible after parsing
        // (last value wins), so the lossy checks — which compare
        // the parsed document — cannot see that the first spelling
        // would be destroyed by the save. Even when the winning
        // value is perfectly valid, the original must be
        // `.bak`-preserved.
        let path = temp_file("dup-settings-bak");
        let original = br#"{"PlaybackSpeed":3,"PlaybackSpeed":9}"#;
        fs::write(&path, original).unwrap();
        let loaded = load_settings_from(&path);
        assert_eq!(loaded.playback_speed, 9);
        save_settings_to(&path, &loaded).unwrap();
        assert_eq!(
            fs::read(path.with_file_name("data.json.bak")).unwrap(),
            original
        );

        // An escaped spelling of the same key is still a duplicate.
        let path = temp_file("dup-license-bak");
        let original = br#"{"Email":"a@b.c","Em\u0061il":"x@y.z","Code":"XYZ"}"#;
        fs::write(&path, original).unwrap();
        let record = load_license_from(&path);
        assert_eq!(record.email, "x@y.z");
        save_license_to(&path, &record).unwrap();
        assert_eq!(
            fs::read(path.with_file_name("data.json.bak")).unwrap(),
            original
        );

        // Duplicates nested inside a foreign key collapse the same
        // way when the merge re-serializes the document.
        let path = temp_file("dup-nested-bak");
        let original = br#"{"ForeignKey":{"x":1,"x":2}}"#;
        fs::write(&path, original).unwrap();
        save_settings_to(&path, &load_settings_from(&path)).unwrap();
        assert_eq!(
            fs::read(path.with_file_name("data.json.bak")).unwrap(),
            original
        );

        // Array stores (scheduler list): a duplicate key inside an
        // element is preserved through the shared corrupt guard.
        let path = temp_file("dup-array-bak");
        let original = br#"[{"File":"a.mcr","File":"b.mcr"}]"#;
        fs::write(&path, original).unwrap();
        preserve_corrupt_store(&path, StoreShape::Array);
        assert_eq!(
            fs::read(path.with_file_name("data.json.bak")).unwrap(),
            original
        );

        // Same key in sibling objects, and key-like text inside a
        // string value, are not duplicates: no `.bak` litter.
        let path = temp_file("dup-siblings-no-bak");
        fs::write(
            &path,
            br#"{"A":{"x":1},"B":{"x":2},"Email":"\"},{\"Email\":1"}"#,
        )
        .unwrap();
        preserve_corrupt_store(&path, StoreShape::Object);
        assert!(!path.with_file_name("data.json.bak").exists());
    }

    #[test]
    fn clean_and_coerced_stores_not_preserved_on_save() {
        // Value-preserving spellings load as the value they denote,
        // so rewriting them loses nothing and must not litter a
        // `.bak`: integral floats, numeric bools, a stored
        // `Window*` -1 sentinel, the PausePlayKey migration, and
        // foreign keys (preserved verbatim by the merge).
        let path = temp_file("coerced-no-bak");
        fs::write(
            &path,
            br#"{"PlaybackSpeed":9.0,"EnableKeyboardRecording":0,"WindowTop":-1,"WindowWidth":-1,"PausePlayKey":19,"PausePlayKeyMod":2,"ForeignKey":"x"}"#,
        )
        .unwrap();
        save_settings_to(&path, &load_settings_from(&path)).unwrap();
        assert!(!path.with_file_name("data.json.bak").exists());

        let path = temp_file("clean-license-no-bak");
        fs::write(&path, br#"{"Email":"a@b.c","Code":"XYZ"}"#).unwrap();
        save_license_to(&path, &load_license_from(&path)).unwrap();
        assert!(!path.with_file_name("data.json.bak").exists());

        let path = temp_file("clean-recent-no-bak");
        fs::write(&path, br#"["/a.mcr","/b.mcr"]"#).unwrap();
        save_recent_files_to(&path, &load_recent_files_from(&path)).unwrap();
        assert!(!path.with_file_name("data.json.bak").exists());
    }

    #[cfg(unix)]
    #[test]
    fn non_regular_store_fails_fast_and_is_never_clobbered() {
        // A store path that is a FIFO (or a symlink repointed at a
        // device) used to block the load's read indefinitely — or
        // stream `/dev/zero` into memory without end — and the
        // preserve-before-save read hung the same way before the
        // write could refuse the node. Loads must fall back to
        // defaults immediately, saves must error, and the node
        // itself must survive untouched.
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::FileTypeExt;
        let path = temp_file("fifo-settings");
        let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o644) }, 0);
        assert_eq!(load_settings_from(&path).playback_speed, 5);
        assert!(save_settings_to(&path, &Settings::default()).is_err());
        assert!(fs::symlink_metadata(&path).unwrap().file_type().is_fifo());
        assert!(!path.with_file_name("data.json.bak").exists());

        let path = temp_file("devzero-settings");
        std::os::unix::fs::symlink("/dev/zero", &path).unwrap();
        assert_eq!(load_settings_from(&path).playback_speed, 5);
        assert!(save_settings_to(&path, &Settings::default()).is_err());
        assert!(fs::symlink_metadata(&path)
            .unwrap()
            .file_type()
            .is_symlink());
    }

    /// Regression: `read_store_bytes` judged regular-file/size
    /// from path metadata, then opened the path with a plain
    /// blocking open. A store swapped for a FIFO (or a symlink
    /// repointed at one) between that metadata check and the
    /// open — a sync tool or stray cleanup racing a load or a
    /// preserve-before-save — parked the open forever, hanging
    /// settings load/save. The open must be non-blocking and
    /// the opened fd judged regular, so every read below either
    /// returns the regular file's bytes or fails fast as
    /// not-a-regular-file, however the swap lands.
    #[cfg(unix)]
    #[test]
    fn read_store_bytes_does_not_block_on_fifo_swapped_in_after_metadata_check() {
        use std::os::unix::ffi::OsStrExt;
        let path = temp_file("fifo-swap-race-settings");
        let dir = path.parent().unwrap().to_path_buf();
        let regular = dir.join("regular.json");
        fs::write(&regular, b"{}").unwrap();
        let fifo = dir.join("fifo");
        let c_fifo = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o644) }, 0);
        std::os::unix::fs::symlink(&regular, &path).unwrap();

        // Retarget the store symlink regular <-> FIFO as fast as
        // rename allows, so swaps land inside the metadata→open
        // window; rename keeps the path itself always present.
        let stop = Arc::new(AtomicBool::new(false));
        let swapper = {
            let stop = Arc::clone(&stop);
            let path = path.clone();
            let tmp = dir.join("swap-tmp");
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    for target in [&fifo, &regular] {
                        let _ = fs::remove_file(&tmp);
                        if std::os::unix::fs::symlink(target, &tmp).is_ok() {
                            let _ = fs::rename(&tmp, &path);
                        }
                    }
                }
            })
        };
        // Read on a thread so a regression fails this test in
        // seconds instead of wedging the whole suite.
        let (tx, rx) = mpsc::channel::<Result<(usize, usize), String>>();
        {
            let path = path.clone();
            std::thread::spawn(move || {
                let (mut ok, mut refused) = (0usize, 0usize);
                for _ in 0..2000 {
                    match read_store_bytes(&path) {
                        Ok(bytes) if bytes == b"{}" => ok += 1,
                        Ok(bytes) => {
                            let _ = tx.send(Err(format!("unexpected bytes {bytes:?}")));
                            return;
                        }
                        Err(e) if e.kind() == io::ErrorKind::InvalidInput => refused += 1,
                        Err(e) => {
                            let _ = tx.send(Err(format!("unexpected error {e}")));
                            return;
                        }
                    }
                }
                let _ = tx.send(Ok((ok, refused)));
            });
        }
        let result = rx.recv_timeout(Duration::from_secs(5));
        stop.store(true, Ordering::Relaxed);
        let _ = swapper.join();
        let (ok, refused) = result
            .expect("read_store_bytes blocked on a FIFO swapped in after its metadata check")
            .unwrap();
        assert_eq!(ok + refused, 2000);
    }

    /// Regression: releasing the settings save lock read the lock
    /// path back with an unbounded `read_to_string` to check the
    /// token. If the lock file was replaced while the save ran —
    /// a sync tool or stray cleanup swapping in a FIFO (or a
    /// symlink to one, or an endless device) — the drop blocked
    /// forever opening/reading it, hanging the save (and the UI
    /// thread driving it) after the store itself was already
    /// written. The release must judge only a regular file
    /// holding exactly our token, bounded to the token's size,
    /// and leave anything else in place.
    #[cfg(unix)]
    #[test]
    fn settings_save_lock_drop_does_not_block_on_swapped_fifo() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::FileTypeExt;
        let path = temp_file("lock-drop-fifo");
        // Normal release still removes our own lock file.
        let lock = acquire_settings_save_lock(&path);
        assert!(lock.held);
        let lock_path = lock.path.clone();
        drop(lock);
        assert!(!lock_path.exists(), "own lock file not removed on drop");

        let lock = acquire_settings_save_lock(&path);
        assert!(lock.held);
        fs::remove_file(&lock_path).unwrap();
        let c_path = std::ffi::CString::new(lock_path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o644) }, 0);
        // Drop on a thread so a regression fails this test in
        // seconds instead of wedging the whole suite.
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        std::thread::spawn(move || {
            drop(lock);
            let _ = tx.send(());
        });
        rx.recv_timeout(std::time::Duration::from_secs(5))
            .expect("lock drop blocked on a swapped-in FIFO");
        assert!(
            fs::symlink_metadata(&lock_path)
                .unwrap()
                .file_type()
                .is_fifo(),
            "swapped-in FIFO must be left in place"
        );
    }

    /// Child half of
    /// [`fresh_settings_save_lock_survives_extreme_umask`]: runs
    /// only when the parent test re-execs this binary with the
    /// target directory and umask in the environment (umask is
    /// process-wide, so setting it in-process would race the
    /// parallel tests). Without the environment it is a no-op.
    #[cfg(unix)]
    #[test]
    fn extreme_umask_save_lock_child() {
        use std::os::unix::fs::PermissionsExt;
        let (Ok(dir), Ok(mask)) = (
            std::env::var("OMR_EXTREME_UMASK_SAVE_LOCK_CHILD_DIR"),
            std::env::var("OMR_EXTREME_UMASK_SAVE_LOCK_CHILD_MASK"),
        ) else {
            return;
        };
        let mask = u32::from_str_radix(&mask, 8).unwrap();
        // SAFETY: umask has no preconditions; this process runs
        // only this test (the parent passes `--exact`).
        unsafe { libc::umask(mask as libc::mode_t) };
        let path = Path::new(&dir).join("data.json");
        // Two acquire/drop rounds: the first drop must remove
        // the lock it created (a `0000` mint cannot be read back
        // for the token check, so it was left behind and the
        // next save spun until the stale threshold), and the
        // second acquire proves the path is reusable at once.
        for round in 0..2 {
            let lock = acquire_settings_save_lock(&path);
            assert!(lock.held, "save lock round {round} not held");
            let mode = fs::symlink_metadata(&lock.path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "save lock mode round {round}");
            let lock_path = lock.path.clone();
            drop(lock);
            assert!(
                fs::symlink_metadata(&lock_path).is_err(),
                "save lock round {round} left behind on drop"
            );
        }
    }

    /// The save lock's token file was created with no requested
    /// mode, so the process umask decided it outright: under an
    /// extreme umask (`0777`) a fresh lock landed `0000` — the
    /// token write still landed through the creating fd and the
    /// save reported success, but the drop's token read-back
    /// failed, the lock file was never removed, and every later
    /// save spun to the 5s stale threshold before it could
    /// proceed (`0277` minted `0400`). A lock file this call
    /// creates must land exactly `0600`, like the instance lock
    /// beside it. (Assertions are on mode bits and removal: as
    /// root the read-back succeeds regardless of mode.)
    #[cfg(unix)]
    #[test]
    fn fresh_settings_save_lock_survives_extreme_umask() {
        let root = std::env::temp_dir().join(format!(
            "openrecorder-engine-test-{}-save-lock-umask",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        for mask in [0o777u32, 0o277] {
            let dir = root.join(format!("mask-{mask:o}"));
            fs::create_dir_all(&dir).unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "settings_store::tests::extreme_umask_save_lock_child",
                    "--nocapture",
                ])
                .env("OMR_EXTREME_UMASK_SAVE_LOCK_CHILD_DIR", &dir)
                .env(
                    "OMR_EXTREME_UMASK_SAVE_LOCK_CHILD_MASK",
                    format!("{mask:o}"),
                )
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "save lock under umask {mask:o} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }

        let _ = fs::remove_dir_all(&root);
    }

    /// A save lock an older build minted `0000` under an
    /// extreme umask was left behind (its drop could not read
    /// the token back), but it does not wedge later saves
    /// forever and needs no mode healing: breaking a stale
    /// lock is a removal, which needs write access to the
    /// containing directory, not to the lock file itself, and
    /// a still-fresh `0000` lock may be a live holder's, so
    /// waiting out the stale threshold is the correct mutual
    /// exclusion. Pin that a stale unreadable lock is broken,
    /// the save lock is then held, and its drop removes it.
    #[cfg(unix)]
    #[test]
    fn stale_unreadable_save_lock_is_broken_and_removed() {
        use std::os::unix::fs::PermissionsExt;
        let path = temp_file("save-lock-stale-unreadable");
        let lock_path = path.with_extension("json.lock");
        fs::write(&lock_path, "leftover-token").unwrap();
        // Age it past the stale threshold before stripping
        // every owner bit, as the older build's mint left it.
        fs::OpenOptions::new()
            .write(true)
            .open(&lock_path)
            .unwrap()
            .set_modified(
                std::time::SystemTime::now() - std::time::Duration::from_secs(60),
            )
            .unwrap();
        fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o000)).unwrap();

        let lock = acquire_settings_save_lock(&path);
        assert!(lock.held, "stale 0000 save lock was not broken");
        assert_eq!(lock.path, lock_path);
        drop(lock);
        assert!(
            fs::symlink_metadata(&lock_path).is_err(),
            "reacquired save lock left behind on drop"
        );
    }

    /// A leftover save lock whose mtime is in the future (clock
    /// stepped back after a crash, a restored backup, a touched
    /// file) must still be breakable: `mtime.elapsed()` errors
    /// for a future mtime, and mapping that error to age zero
    /// meant the lock never went stale — every save spun the
    /// full deadline, proceeded unlocked, and left the file in
    /// place for the next save to repeat the wait.
    #[test]
    fn future_mtime_save_lock_is_broken() {
        let path = temp_file("save-lock-future-mtime");
        let lock_path = path.with_extension("json.lock");
        fs::write(&lock_path, "leftover-token").unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&lock_path)
            .unwrap()
            .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(3600))
            .unwrap();

        let started = Instant::now();
        let lock = acquire_settings_save_lock_within(
            &path,
            Duration::from_millis(200),
            Duration::from_secs(5),
        );
        assert!(
            lock.held,
            "future-mtime save lock was not broken (waited {:?})",
            started.elapsed()
        );
        // Broken only after the observed stale window, never
        // on sight: a future mtime alone is not proof the
        // holder is gone (the clock may have stepped back
        // under a live holder).
        assert!(
            started.elapsed() >= Duration::from_millis(150),
            "future-mtime save lock broken on sight after {:?}",
            started.elapsed()
        );
        drop(lock);
        assert!(
            fs::symlink_metadata(&lock_path).is_err(),
            "reacquired save lock left behind on drop"
        );
    }

    /// The future-mtime break must not weaken mutual exclusion:
    /// a lock with a future mtime whose holder is still alive
    /// and releases normally is waited on, not broken — the
    /// acquire succeeds through the release, well before the
    /// stale window would have allowed breaking it.
    #[test]
    fn future_mtime_save_lock_held_by_live_holder_is_waited_on() {
        let path = temp_file("save-lock-future-mtime-live");
        let lock_path = path.with_extension("json.lock");
        fs::write(&lock_path, "live-token").unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&lock_path)
            .unwrap()
            .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(3600))
            .unwrap();
        let releaser = {
            let lock_path = lock_path.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(150));
                let _ = fs::remove_file(&lock_path);
            })
        };

        let started = Instant::now();
        let lock = acquire_settings_save_lock_within(
            &path,
            Duration::from_millis(900),
            Duration::from_secs(5),
        );
        let waited = started.elapsed();
        releaser.join().unwrap();
        assert!(lock.held, "save lock not held after live release");
        assert!(
            waited >= Duration::from_millis(100),
            "live future-mtime lock broken on sight after {waited:?}"
        );
        assert!(
            waited < Duration::from_millis(900),
            "acquire did not succeed through the release ({waited:?})"
        );
        drop(lock);
    }

    /// The observed stale window belongs to one lock file: if
    /// the holder releases and a new holder creates a fresh
    /// lock (same future mtime) while a waiter is spinning,
    /// the window restarts for the new lock instead of the
    /// waiter breaking it when the first lock's window ends.
    #[test]
    fn replaced_save_lock_restarts_observed_stale_window() {
        let path = temp_file("save-lock-replaced");
        let lock_path = path.with_extension("json.lock");
        let future = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
        let plant = |token: &str| {
            fs::write(&lock_path, token).unwrap();
            fs::OpenOptions::new()
                .write(true)
                .open(&lock_path)
                .unwrap()
                .set_modified(future)
                .unwrap();
        };
        plant("first-token");
        let replacer = {
            let lock_path = lock_path.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(300));
                let _ = fs::remove_file(&lock_path);
                fs::write(&lock_path, "second-token").unwrap();
                if let Ok(file) = fs::OpenOptions::new().write(true).open(&lock_path) {
                    let _ = file.set_modified(future);
                }
                std::thread::sleep(Duration::from_millis(750));
                let _ = fs::remove_file(&lock_path);
            })
        };

        let started = Instant::now();
        let lock = acquire_settings_save_lock_within(
            &path,
            Duration::from_millis(900),
            Duration::from_secs(5),
        );
        let waited = started.elapsed();
        replacer.join().unwrap();
        assert!(lock.held, "save lock not held after replacement released");
        // First lock's window ends at ~900ms; the replacement
        // (planted ~300ms, released ~1050ms) must survive past
        // it and be acquired through its release.
        assert!(
            waited >= Duration::from_millis(1000),
            "replacement lock broken on first lock's window after {waited:?}"
        );
        drop(lock);
    }

    #[test]
    fn oversized_store_renamed_aside_on_save() {
        // An over-cap store (sync-duplicated into tens of MB) must
        // not be read whole at load, and the first save must not
        // silently replace bytes nobody loaded: the original is
        // renamed aside to `.bak` intact.
        let path = temp_file("oversized-settings");
        let file = fs::File::create(&path).unwrap();
        file.set_len(MAX_STORE_BYTES + 1).unwrap();
        drop(file);
        assert_eq!(load_settings_from(&path).playback_speed, 5);
        save_settings_to(&path, &Settings::default()).unwrap();
        assert_eq!(
            fs::metadata(path.with_file_name("data.json.bak"))
                .unwrap()
                .len(),
            MAX_STORE_BYTES + 1
        );
        assert_eq!(load_settings_from(&path).playback_speed, 5);
    }

    #[test]
    fn huge_recent_list_loads_first_five_unique() {
        // Regression: dedup ran over the whole list before truncating
        // (quadratic — 5k unique entries took ~14s at startup).
        let path = temp_file("recent-huge");
        let entries: Vec<String> = (0..20_000).map(|i| format!("/macros/m{i}.mcr")).collect();
        fs::write(&path, serde_json::to_string(&entries).unwrap()).unwrap();
        assert_eq!(
            load_recent_files_from(&path),
            recent_paths(&[
                "/macros/m0.mcr",
                "/macros/m1.mcr",
                "/macros/m2.mcr",
                "/macros/m3.mcr",
                "/macros/m4.mcr"])
        );
        // Duplicates before the cap still yield the first five unique.
        fs::write(
            &path,
            r#"["/a.mcr","/a.mcr","/a.mcr","/b.mcr","/c.mcr","/d.mcr","/e.mcr","/f.mcr"]"#,
        )
        .unwrap();
        assert_eq!(
            load_recent_files_from(&path),
            recent_paths(&["/a.mcr", "/b.mcr", "/c.mcr", "/d.mcr", "/e.mcr"])
        );
    }

    #[test]
    fn bom_and_utf16_stores_still_load() {
        // A store hand-edited/saved by a Windows editor may carry a
        // UTF-8 BOM or be UTF-16LE: `read_to_string` + serde rejected
        // both, so every setting silently fell back to defaults and
        // the next save overwrote the user's values for good.
        let json = br#"{"PlaybackSpeed":9}"#;
        let path = temp_file("bom-settings");
        let mut bom = vec![0xEF, 0xBB, 0xBF];
        bom.extend_from_slice(json);
        fs::write(&path, &bom).unwrap();
        assert_eq!(load_settings_from(&path).playback_speed, 9);

        let path = temp_file("utf16-settings");
        let mut utf16 = vec![0xFF, 0xFE];
        for u in std::str::from_utf8(json).unwrap().encode_utf16() {
            utf16.extend_from_slice(&u.to_le_bytes());
        }
        fs::write(&path, &utf16).unwrap();
        assert_eq!(load_settings_from(&path).playback_speed, 9);

        // Same for the sibling stores (recent / license).
        let path = temp_file("bom-recent");
        fs::write(&path, b"\xef\xbb\xbf[\"/a.mcr\"]").unwrap();
        assert_eq!(load_recent_files_from(&path), recent_paths(&["/a.mcr"]));
        let path = temp_file("bom-license");
        fs::write(&path, b"\xef\xbb\xbf{\"Email\":\"a@b.c\"}").unwrap();
        assert_eq!(load_license_from(&path).email, "a@b.c");
    }

    #[test]
    fn pause_play_key_19_migration() {
        let path = temp_file("migration");
        fs::write(&path, br#"{"PausePlayKey":19,"PausePlayKeyMod":0}"#).unwrap();
        let loaded = load_settings_from(&path);
        assert_eq!(loaded.pause_play_key, 0x50);
        assert_eq!(loaded.pause_play_key_mod, HotkeyModifiers::CONTROL);
        // Other keys untouched by the migration.
        assert_eq!(loaded.abort_play_key, 0x51);
    }

    #[test]
    fn out_of_range_values_clamp_on_load() {
        // Hand-edited extremes must not wedge playback: speed 1000
        // would make the DELAY coefficient astronomical (inf at
        // i32::MAX), negative playbacks would run zero passes.
        let path = temp_file("clamp-hi");
        fs::write(
            &path,
            br#"{"PlaybackSpeed":1000,"NumberOfPlaybacks":2147483647,"RecordKeyMod":999999,"PausePlayKeyMod":-8}"#,
        )
        .unwrap();
        let loaded = load_settings_from(&path);
        assert_eq!(loaded.playback_speed, 9);
        assert!(loaded.speed_coefficient().is_finite());
        assert_eq!(loaded.number_of_playbacks, 99_999);
        assert_eq!(loaded.record_key_mod.0, 999_999 & 0xF);
        assert_eq!(loaded.pause_play_key_mod, HotkeyModifiers::WIN);

        let path = temp_file("clamp-lo");
        fs::write(&path, br#"{"PlaybackSpeed":-1000,"NumberOfPlaybacks":-5}"#).unwrap();
        let loaded = load_settings_from(&path);
        assert_eq!(loaded.playback_speed, 0);
        // NOT 0: 0 means infinite playbacks, so clamping a garbage
        // negative to the floor would wedge Play into an endless
        // loop. It resets to the default single pass instead.
        assert_eq!(loaded.number_of_playbacks, 1);

        // A stored 0 is the deliberate infinite value, untouched.
        let path = temp_file("clamp-zero-playbacks");
        fs::write(&path, br#"{"NumberOfPlaybacks":0}"#).unwrap();
        assert_eq!(load_settings_from(&path).number_of_playbacks, 0);
    }

    #[test]
    fn beyond_i32_values_clamp_like_in_range_extremes() {
        // An integral number outside `i32` used to fail the
        // per-field probe and fall back to the field DEFAULT,
        // while a merely-large in-range value clamps: speed
        // 3000000000 loaded as 5 (not 9), playbacks as 1 (not
        // 99999), and a garbage hotkey VK resurrected the default
        // chord instead of dropping to unbound. The value must
        // clamp to the `i32` bound first so the load sanitize
        // applies the same rule as for in-range extremes.
        let path = temp_file("clamp-beyond-i32-hi");
        fs::write(
            &path,
            br#"{"PlaybackSpeed":3000000000,"NumberOfPlaybacks":3000000000,"RecordKey":3000000000,"PausePlayKey":-3000000000,"RecordKeyMod":3000000000}"#,
        )
        .unwrap();
        let loaded = load_settings_from(&path);
        assert_eq!(loaded.playback_speed, 9);
        assert_eq!(loaded.number_of_playbacks, 99_999);
        assert_eq!(loaded.record_key, 0, "garbage VK drops to unbound");
        assert_eq!(loaded.pause_play_key, 0, "garbage VK drops to unbound");
        assert_eq!(loaded.record_key_mod.0, i32::MAX & 0xF);

        let path = temp_file("clamp-beyond-i32-lo");
        fs::write(
            &path,
            br#"{"PlaybackSpeed":-3000000000,"NumberOfPlaybacks":-3000000000}"#,
        )
        .unwrap();
        let loaded = load_settings_from(&path);
        assert_eq!(loaded.playback_speed, 0);
        assert_eq!(loaded.number_of_playbacks, 1);

        // The float spelling of the same magnitude clamps too,
        // and the healed values are what the next save writes
        // (round-trip stable from then on).
        let path = temp_file("clamp-beyond-i32-float");
        fs::write(&path, br#"{"PlaybackSpeed":3000000000.0}"#).unwrap();
        let loaded = load_settings_from(&path);
        assert_eq!(loaded.playback_speed, 9);
        save_settings_to(&path, &loaded).unwrap();
        assert_eq!(load_settings_from(&path).playback_speed, 9);
    }

    #[test]
    fn f64_overflow_and_underflow_spellings_heal_exactly() {
        // A JSON number whose magnitude overflows `f64`
        // (`1e999`, a several-hundred-digit integer) is still a
        // valid stored integer far outside `i32`: it must clamp
        // like `3000000000` does, not fail the per-field probe
        // and resurrect the field default (a garbage hotkey VK
        // came back as the default chord). The mirror image
        // underflows `f64` to 0.0 (`1e-999`): that spelling is
        // a fraction, so it must fall back to the field default
        // like `0.5` does — coercing it to the integer 0 turned
        // `NumberOfPlaybacks` into the infinite-playback
        // sentinel and switched keyboard recording off.
        let path = temp_file("clamp-f64-overflow");
        fs::write(
            &path,
            br#"{"PlaybackSpeed":1e999,"NumberOfPlaybacks":1e999,"RecordKey":1e999,"PausePlayKey":-1e999,"RecordKeyMod":1e999,"SpyMode":1e999,"UiScalePercent":1e999}"#,
        )
        .unwrap();
        let loaded = load_settings_from(&path);
        assert_eq!(loaded.playback_speed, 9);
        assert_eq!(loaded.number_of_playbacks, 99_999);
        assert_eq!(loaded.record_key, 0, "garbage VK drops to unbound");
        assert_eq!(loaded.pause_play_key, 0, "garbage VK drops to unbound");
        assert_eq!(loaded.record_key_mod.0, i32::MAX & 0xF);
        assert!(loaded.spy_mode);
        assert_eq!(loaded.ui_scale_percent, 300);

        let path = temp_file("clamp-f64-overflow-digits");
        fs::write(
            &path,
            format!(
                "{{\"PlaybackSpeed\":{},\"RecordKey\":{}}}",
                "9".repeat(400),
                "9".repeat(400)
            ),
        )
        .unwrap();
        let loaded = load_settings_from(&path);
        assert_eq!(loaded.playback_speed, 9);
        assert_eq!(loaded.record_key, 0, "garbage VK drops to unbound");

        // The same spelling in a document that needs syntax
        // salvage (trailing comma) heals identically — repair
        // must not null a valid JSON number token merely
        // because its magnitude overflows `f64`.
        let path = temp_file("clamp-f64-overflow-salvage");
        fs::write(&path, br#"{"PlaybackSpeed":1e999,"NumberOfPlaybacks":7,}"#).unwrap();
        let loaded = load_settings_from(&path);
        assert_eq!(loaded.playback_speed, 9);
        assert_eq!(loaded.number_of_playbacks, 7);

        let path = temp_file("clamp-f64-underflow");
        fs::write(
            &path,
            br#"{"NumberOfPlaybacks":1e-999,"EnableKeyboardRecording":1e-999,"RecordKey":82.000000000000000001,"UiScalePercent":-1e999}"#,
        )
        .unwrap();
        let loaded = load_settings_from(&path);
        // NOT 0: 0 is the deliberate infinite-playback sentinel,
        // and a fraction must not mint it through underflow.
        assert_eq!(loaded.number_of_playbacks, 1);
        assert!(loaded.enable_keyboard_recording);
        // A fraction that merely rounds onto a nonzero integer
        // through `f64` keeps loading as that integer (the
        // precision-distinct original is `.bak`-preserved on
        // the healing save).
        assert_eq!(loaded.record_key, 82);
        assert_eq!(loaded.ui_scale_percent, 50);
    }

    #[test]
    fn recent_files_dedupe_on_load() {
        let path = temp_file("recent-dedupe");
        fs::write(&path, br#"["/a.mcr","/a.mcr","/b.mcr","/a.mcr"]"#).unwrap();
        assert_eq!(
            load_recent_files_from(&path),
            recent_paths(&["/a.mcr", "/b.mcr"])
        );
    }

    #[test]
    fn recent_files_whitespace_only_entries_skipped() {
        // A hand-edited/imported store can carry whitespace-only
        // entries; they render as blank Recent/Welcome rows that
        // dead-click (resolve to a nonexistent relative path) and
        // waste one of the five slots. Stored entries are absolute
        // paths, so a whitespace-only string is never a real file.
        let path = temp_file("recent-whitespace");
        fs::write(&path, "[\"   \",\"/a.mcr\",\"\\t\",\"/b.mcr\"]").unwrap();
        assert_eq!(
            load_recent_files_from(&path),
            recent_paths(&["/a.mcr", "/b.mcr"])
        );
    }

    #[test]
    fn recent_files_nul_entries_skipped() {
        // A hand-edited/imported store can carry an entry with an
        // embedded NUL. No filesystem allows NUL in a path, so the
        // row can never open — and the missing-file prune only
        // drops `NotFound`, while probing a NUL path fails with an
        // invalid-name error, so the dead row would occupy one of
        // the five slots forever (until Clear-all). Drop it at the
        // same boundaries that drop blank phantom rows: load,
        // save, and record.
        let path = temp_file("recent-nul");
        fs::write(
            &path,
            "[\"/macros/a\\u0000b.mcr\",\"/a.mcr\",\"\\u0000\",\"/b.mcr\"]",
        )
        .unwrap();
        assert_eq!(
            load_recent_files_from(&path),
            recent_paths(&["/a.mcr", "/b.mcr"])
        );

        let saved = temp_file("recent-nul-save");
        save_recent_files_to(
            &saved,
            &["/macros/a\0b.mcr".into(), "/a.mcr".into()],
        )
        .unwrap();
        assert_eq!(load_recent_files_from(&saved), recent_paths(&["/a.mcr"]));

        // Recording a NUL spelling records nothing, and recording
        // a real file drops a NUL entry already in the list.
        let mut files = vec!["/macros/a\0b.mcr".into(), "/a.mcr".into()];
        add_recent_file(&mut files, Path::new("/macros/c\0d.mcr"));
        assert_eq!(files, recent_paths(&["/macros/a\0b.mcr", "/a.mcr"]));
        add_recent_file(&mut files, Path::new("/b.mcr"));
        assert_eq!(files, recent_paths(&["/a.mcr", "/b.mcr"]));
    }

    #[test]
    fn sibling_store_lossy_predicates_judge_numbers_exactly() {
        // The launcher/scheduler loads coerce an integral float
        // spelling to the integer it denotes, so a respelled but
        // exactly equal number (`88.00`, `1e2`, `-0`) is
        // value-preserving and must not earn a `.bak`. A number
        // that only rounds onto an integer through `f64`
        // (`88.000000000000000001`, `1e-400`) denotes a distinct
        // value the healing save destroys, so it is lossy and
        // earns the backup — the same exact-decimal judgement
        // the settings store already makes, never `f64`.
        assert!(!launcher_document_is_lossy(
            r#"{"Hotkeys":[{"Key":88.00,"Modifier":3.00,"Path":"/a.mcr","Enabled":1.00}],"StartLauncherMinimized":0.00}"#
        ));
        assert!(!launcher_document_is_lossy(
            r#"{"Hotkeys":[{"Key":1e2,"Modifier":-0,"Path":"/a.mcr","Enabled":-0}]}"#
        ));
        assert!(launcher_document_is_lossy(
            r#"{"Hotkeys":[{"Key":88.000000000000000001,"Modifier":2,"Path":"/a.mcr","Enabled":true}]}"#
        ));
        assert!(launcher_document_is_lossy(
            r#"{"Hotkeys":[{"Key":88,"Modifier":3.000000000000000001,"Path":"/a.mcr","Enabled":true}]}"#
        ));
        assert!(launcher_document_is_lossy(
            r#"{"Hotkeys":[{"Key":88,"Modifier":2,"Path":"/a.mcr","Enabled":1.000000000000000001}]}"#
        ));
        assert!(launcher_document_is_lossy(
            r#"{"Hotkeys":[{"Key":88,"Modifier":2,"Path":"/a.mcr","Enabled":1e-400}]}"#
        ));
        assert!(launcher_document_is_lossy(
            r#"{"Hotkeys":[],"StartLauncherMinimized":1e-400}"#
        ));

        assert!(!launcher_settings_document_is_lossy(
            r#"{"AutoStart":1.00}"#
        ));
        assert!(!launcher_settings_document_is_lossy(r#"{"AutoStart":-0}"#));
        assert!(launcher_settings_document_is_lossy(
            r#"{"AutoStart":1.000000000000000001}"#
        ));
        assert!(launcher_settings_document_is_lossy(
            r#"{"AutoStart":1e-400}"#
        ));

        assert!(!scheduled_document_is_lossy(
            r#"[{"File":"/tmp/a.mcr","DayOfMonth":7.00,"DayOfWeek":3.0,"IntervalHours":1e1,"IntervalMinutes":-0}]"#
        ));
        assert!(scheduled_document_is_lossy(
            r#"[{"File":"/tmp/a.mcr","DayOfMonth":7.000000000000000001}]"#
        ));
        assert!(scheduled_document_is_lossy(
            r#"[{"File":"/tmp/a.mcr","IntervalHours":1e-400}]"#
        ));
        assert!(scheduled_document_is_lossy(
            r#"[{"File":"/tmp/a.mcr","DayOfMonth":2147483647.0000000001}]"#
        ));
        // A non-UTF-8 scheduled path in this platform's exact
        // tagged unit array is canonical (the save re-emits it
        // verbatim), so it must not count as lossy; a foreign
        // tag, a padded tag, garbage units, or units spelling
        // a UTF-8 path (healed to the plain string) all do.
        #[cfg(unix)]
        {
            assert!(!scheduled_document_is_lossy(
                r#"[{"File":{"unix":[47,116,109,112,47,99,97,102,233,46,109,99,114]}}]"#
            ));
            assert!(scheduled_document_is_lossy(
                r#"[{"File":{"windows":[47,233]}}]"#
            ));
            assert!(scheduled_document_is_lossy(
                r#"[{"File":{" unix ":[47,233]}}]"#
            ));
            assert!(scheduled_document_is_lossy(
                r#"[{"File":{"unix":[47,256]}}]"#
            ));
            assert!(scheduled_document_is_lossy(
                r#"[{"File":{"unix":[47,97]}}]"#
            ));
        }
        #[cfg(windows)]
        {
            assert!(!scheduled_document_is_lossy(
                r#"[{"File":{"windows":[67,58,92,55296,46,109,99,114]}}]"#
            ));
            assert!(scheduled_document_is_lossy(
                r#"[{"File":{"unix":[47,233]}}]"#
            ));
            assert!(scheduled_document_is_lossy(
                r#"[{"File":{"windows":[67,58,92,97]}}]"#
            ));
        }
    }

    #[test]
    fn launcher_nul_path_document_is_lossy() {
        // The ui load heals a NUL-bearing entry path to empty
        // (no filesystem allows NUL in a path, so the row could
        // never replay); the document must count as lossy so the
        // healing save `.bak`-preserves the original store,
        // exactly like an undecodable path. Both spellings: the
        // plain string and this platform's tagged unit array
        // with a 0 unit. A clean entry is not lossy.
        let doc = |path: &str| {
            format!(
                "{{\"Hotkeys\":[{{\"Key\":88,\"Modifier\":2,\"Path\":{path},\
                 \"Enabled\":true}}],\"StartLauncherMinimized\":false}}"
            )
        };
        assert!(!launcher_document_is_lossy(&doc("\"/a.mcr\"")));
        assert!(!launcher_document_is_lossy(&doc("\"\"")));
        assert!(launcher_document_is_lossy(&doc("\"/a\\u0000b.mcr\"")));
        assert!(launcher_document_is_lossy(&doc("\"\\u0000\"")));
        #[cfg(unix)]
        {
            assert!(!launcher_document_is_lossy(&doc("{\"unix\":[47,97]}")));
            assert!(launcher_document_is_lossy(&doc("{\"unix\":[47,0,97]}")));
        }
        #[cfg(windows)]
        {
            assert!(!launcher_document_is_lossy(&doc("{\"windows\":[47,97]}")));
            assert!(launcher_document_is_lossy(&doc("{\"windows\":[47,0,97]}")));
        }
    }

    #[test]
    fn recent_files_dedupe_equivalent_spellings() {
        // The same file reached via a `./` or doubled-separator
        // spelling (CLI arg, hand-edited/imported store) must not
        // occupy two of the five Recent slots next to the clean
        // spelling the file picker produces.
        let path = temp_file("recent-dedupe-equiv");
        fs::write(
            &path,
            br#"["/macros/./a.mcr","/macros/a.mcr","/macros//b.mcr","/macros/b.mcr"]"#,
        )
        .unwrap();
        assert_eq!(
            load_recent_files_from(&path),
            recent_paths(&["/macros/./a.mcr", "/macros//b.mcr"])
        );
        // Recording the clean spelling swaps the existing entry to
        // the front instead of appending a duplicate.
        let mut files = vec!["/macros/x.mcr".into(), "/macros/./a.mcr".into()];
        add_recent_file(&mut files, Path::new("/macros/a.mcr"));
        assert_eq!(files, recent_paths(&["/macros/./a.mcr", "/macros/x.mcr"]));
    }

    #[cfg(unix)]
    #[test]
    fn recent_files_dedupe_symlink_and_dotdot_spellings() {
        // The same existing file reached through a symlinked
        // directory, a symlinked file name, or a `..` segment is
        // still one file: it must not hold two of the five Recent
        // slots, and re-opening it under another spelling swaps the
        // existing entry to the front instead of appending a
        // duplicate (which also left a second dead entry behind
        // when the file was later deleted and one spelling pruned).
        let store = temp_file("recent-dedupe-symlink");
        let dir = store.parent().unwrap().to_path_buf();
        let real_dir = dir.join("real");
        fs::create_dir_all(&real_dir).unwrap();
        let real = real_dir.join("a.mcr");
        fs::write(&real, "DELAY : 1\n").unwrap();
        fs::create_dir_all(real_dir.join("sub")).unwrap();
        let link_dir = dir.join("linkdir");
        std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();
        let link_file = dir.join("alias.mcr");
        std::os::unix::fs::symlink(&real, &link_file).unwrap();
        let via_link_dir = link_dir.join("a.mcr").to_string_lossy().into_owned();
        let via_link_file = link_file.to_string_lossy().into_owned();
        let via_dotdot = real_dir
            .join("sub")
            .join("..")
            .join("a.mcr")
            .to_string_lossy()
            .into_owned();
        let real_s = real.to_string_lossy().into_owned();

        // Load-time cleaning keeps only the first spelling.
        let json = serde_json::to_string(&vec![
            via_link_dir.clone(),
            real_s.clone(),
            via_link_file.clone(),
            via_dotdot.clone(),
        ])
        .unwrap();
        fs::write(&store, json).unwrap();
        assert_eq!(load_recent_files_from(&store), [PathBuf::from(via_link_dir.clone())]);

        // Recording another spelling swaps the existing entry.
        let mut files = vec!["/macros/x.mcr".into(), PathBuf::from(via_link_dir.clone())];
        add_recent_file(&mut files, Path::new(&real_s));
        assert_eq!(files, vec![PathBuf::from(via_link_dir), PathBuf::from("/macros/x.mcr")]);
    }

    #[cfg(unix)]
    #[test]
    fn recent_files_dedupe_hardlink_names() {
        // Two hard-link names of one macro have different canonical
        // paths, so canonical-path keying alone let the same file
        // hold two of the five Recent slots (and evict a distinct
        // entry). Identity keying must dedupe them on load, swap
        // on record, and make a stored hard-link pair lossy so a
        // save preserves it before dropping one name — while a
        // distinct file keeps its own slot.
        let store = temp_file("recent-dedupe-hardlink");
        let dir = store.parent().unwrap().to_path_buf();
        let real = dir.join("a.mcr");
        fs::write(&real, "DELAY : 1\n").unwrap();
        let link = dir.join("b.mcr");
        fs::hard_link(&real, &link).unwrap();
        let other = dir.join("other.mcr");
        fs::write(&other, "DELAY : 2\n").unwrap();
        let real_s = real.to_string_lossy().into_owned();
        let link_s = link.to_string_lossy().into_owned();
        let other_s = other.to_string_lossy().into_owned();

        let json =
            serde_json::to_string(&vec![link_s.clone(), real_s.clone(), other_s.clone()]).unwrap();
        fs::write(&store, json).unwrap();
        assert_eq!(
            load_recent_files_from(&store),
            [link_s.clone(), other_s.clone()]
        );

        // Recording the other name swaps the existing entry to the
        // front instead of appending a second slot for one file.
        let mut files = vec![PathBuf::from(other_s.clone()), PathBuf::from(link_s.clone())];
        add_recent_file(&mut files, Path::new(&real_s));
        assert_eq!(files, vec![PathBuf::from(link_s.clone()), PathBuf::from(other_s)]);

        // The stored pair is lossy: saving the cleaned list first
        // preserves the original document as `.bak`.
        let pair = serde_json::to_string(&vec![link_s.clone(), real_s]).unwrap();
        fs::write(&store, &pair).unwrap();
        save_recent_files_to(&store, &[PathBuf::from(link_s)]).unwrap();
        let bak = PathBuf::from(format!("{}.bak", store.display()));
        assert_eq!(fs::read_to_string(&bak).unwrap(), pair);
    }

    #[test]
    fn recent_files_heal_trailing_separator_spellings() {
        // A stored `a.mcr/` (or `a.mcr/.`) spelling names the same
        // file, but opening it fails with ENOTDIR where the file
        // exists — a permanently dead Recent row that the missing-
        // file prune (NotFound only) never drops. It also keyed
        // lexically (canonicalise fails on the trailing separator)
        // while the clean spelling keyed canonically, so the pair
        // held two slots. Load/record must heal the spelling to
        // the openable form and dedupe the pair.
        let store = temp_file("recent-heal-trailing-sep");
        let dir = store.parent().unwrap().to_path_buf();
        let real = dir.join("a.mcr");
        fs::write(&real, "DELAY : 1\n").unwrap();
        let other = dir.join("other.mcr");
        fs::write(&other, "DELAY : 2\n").unwrap();
        let real_s = real.to_string_lossy().into_owned();
        let other_s = other.to_string_lossy().into_owned();

        let json = serde_json::to_string(&vec![
            format!("{real_s}/"),
            real_s.clone(),
            format!("{other_s}/."),
        ])
        .unwrap();
        fs::write(&store, json).unwrap();
        assert_eq!(
            load_recent_files_from(&store),
            [real_s.clone(), other_s.clone()]
        );

        // Recording the clean spelling swaps the healed entry to
        // the front instead of appending a duplicate slot.
        let mut files = vec![PathBuf::from(other_s.clone()), PathBuf::from(format!("{real_s}//"))];
        add_recent_file(&mut files, Path::new(&real_s));
        assert_eq!(files, vec![PathBuf::from(real_s.clone()), PathBuf::from(other_s)]);

        // Recording a trailing-separator spelling stores the
        // healed, openable form.
        let mut files: Vec<PathBuf> = Vec::new();
        add_recent_file(&mut files, Path::new(&format!("{real_s}/")));
        assert_eq!(files, [PathBuf::from(real_s)]);
    }

    #[test]
    fn recent_files_save_heals_trailing_separator_spellings() {
        // A direct save bypassing load/record must not persist an
        // unopenable trailing-separator spelling verbatim for the
        // next reader (another process, the registry peer) to
        // surface as a dead row. Assert the raw stored JSON, not
        // just the load result — load healing would mask a
        // verbatim write. Roots keep their separator.
        let store = temp_file("recent-save-heal-trailing-sep");
        save_recent_files_to(
            &store,
            &[
                "/macros/a.mcr/".into(),
                "/macros/b.mcr/.".into(),
                "/macros/c.mcr//".into(),
                "/".into(),
                "C:\\".into(),
            ],
        )
        .unwrap();
        let raw: Vec<String> = serde_json::from_str(&fs::read_to_string(&store).unwrap()).unwrap();
        assert_eq!(
            raw,
            [
                "/macros/a.mcr",
                "/macros/b.mcr",
                "/macros/c.mcr",
                "/",
                "C:\\"
            ]
        );
    }

    #[test]
    fn recent_files_save_dedupes_direct_caller_duplicates() {
        // Healing at the save boundary must not manufacture a
        // duplicate slot: `a.mcr/` next to `a.mcr` (or an exact
        // repeat handed in by a direct caller) collapses to the
        // first occurrence, order preserved, exactly as load and
        // record keep the first spelling. Blank phantoms and the
        // over-cap tail go with it — the persisted list is the
        // list the next load would surface. Assert the raw
        // stored JSON: load cleaning would mask a verbatim write.
        let store = temp_file("recent-save-dedupe");
        save_recent_files_to(
            &store,
            &[
                "/macros/a.mcr/".into(),
                "/macros/b.mcr".into(),
                "/macros/a.mcr".into(),
                "   ".into(),
                "/macros/b.mcr/.".into(),
                "/macros/c.mcr".into(),
                "/macros/d.mcr".into(),
                "/macros/e.mcr".into(),
                "/macros/f.mcr".into(),
            ],
        )
        .unwrap();
        let raw: Vec<String> = serde_json::from_str(&fs::read_to_string(&store).unwrap()).unwrap();
        assert_eq!(
            raw,
            [
                "/macros/a.mcr",
                "/macros/b.mcr",
                "/macros/c.mcr",
                "/macros/d.mcr",
                "/macros/e.mcr",
            ]
        );

        // Equivalent spellings of an existing file count as
        // repeats at save too, not only exact/healed ones: an
        // alias pair that keyed lexically apart while the file
        // was missing at load (and reaches save via the
        // prune-on-missing path) must not persist as two slots
        // once the file exists.
        let store = temp_file("recent-save-dedupe-alias");
        let dir = store.parent().unwrap().to_path_buf();
        let real = dir.join("a.mcr");
        fs::write(&real, "DELAY : 1\n").unwrap();
        fs::create_dir_all(dir.join("sub")).unwrap();
        let real_s = real.to_string_lossy().into_owned();
        let alias_s = dir
            .join("sub")
            .join("..")
            .join("a.mcr")
            .to_string_lossy()
            .into_owned();
        save_recent_files_to(&store, &[PathBuf::from(alias_s.clone()), PathBuf::from(real_s)]).unwrap();
        let raw: Vec<String> = serde_json::from_str(&fs::read_to_string(&store).unwrap()).unwrap();
        assert_eq!(raw, [alias_s]);
    }

    #[test]
    fn recent_save_merges_foreign_entries_added_since_load() {
        // The recent store is the one JSON store whose save was a
        // blind whole-list replace: settings, launcher and
        // scheduler saves all three-way merge against the load
        // snapshot under a cross-process lock, but a recent entry
        // another writer (a second copy, a sync tool, a hand edit)
        // added after this process loaded was silently dropped by
        // the next record/prune/clear save, which rewrote the
        // stale in-memory list over it. The save must replay only
        // this session's delta (reorder, removal, clear) onto the
        // list currently on disk.
        let store = temp_file("recent-save-merge-foreign");
        fs::write(&store, r#"["/macros/a.mcr","/macros/b.mcr"]"#).unwrap();
        let loaded = load_recent_files_from(&store);
        assert_eq!(loaded, recent_paths(&["/macros/a.mcr", "/macros/b.mcr"]));
        // A foreign writer adds an entry after our load.
        fs::write(
            &store,
            r#"["/macros/a.mcr","/macros/b.mcr","/macros/c.mcr"]"#,
        )
        .unwrap();
        // Our session only reorders (the AddRecent swap): the
        // foreign entry survives, after our list.
        save_recent_files_to(
            &store,
            &recent_paths(&["/macros/b.mcr", "/macros/a.mcr"]),
        )
        .unwrap();
        let raw: Vec<String> = serde_json::from_str(&fs::read_to_string(&store).unwrap()).unwrap();
        assert_eq!(raw, ["/macros/b.mcr", "/macros/a.mcr", "/macros/c.mcr"]);
        // Clearing removes the entries this session knew, not the
        // foreign one it never saw.
        save_recent_files_to(&store, &[]).unwrap();
        let raw: Vec<String> = serde_json::from_str(&fs::read_to_string(&store).unwrap()).unwrap();
        assert_eq!(raw, ["/macros/c.mcr"]);
    }

    #[test]
    fn clear_recent_files_wipes_foreign_entries_too() {
        // "Clear recent items" wipes the WHOLE list, unlike a
        // record/prune save's three-way merge: an entry another
        // writer added after this session loaded (and that a
        // merge save already kept on disk, invisible in this
        // session's menu) must not survive the clear and
        // resurrect on the next launch — repeated clears could
        // never remove it, since it never entered the load
        // snapshot the merge diffs removals against.
        let store = temp_file("recent-clear-foreign");
        fs::write(&store, r#"["/macros/a.mcr","/macros/b.mcr"]"#).unwrap();
        let _loaded = load_recent_files_from(&store);
        // A foreign writer adds an entry after our load, and a
        // merge save keeps it on disk.
        fs::write(
            &store,
            r#"["/macros/a.mcr","/macros/b.mcr","/macros/c.mcr"]"#,
        )
        .unwrap();
        save_recent_files_to(&store, &recent_paths(&["/macros/b.mcr", "/macros/a.mcr"])).unwrap();
        clear_recent_files_to(&store).unwrap();
        let raw: Vec<String> = serde_json::from_str(&fs::read_to_string(&store).unwrap()).unwrap();
        assert_eq!(raw, Vec::<String>::new());
        // A later record must not resurrect the cleared entries
        // from the merge snapshot either.
        save_recent_files_to(&store, &recent_paths(&["/macros/d.mcr"])).unwrap();
        let raw: Vec<String> = serde_json::from_str(&fs::read_to_string(&store).unwrap()).unwrap();
        assert_eq!(raw, ["/macros/d.mcr"]);
    }

    #[test]
    fn recent_save_removal_stays_removed_against_foreign_list() {
        // The merge's other half: an entry this session removed
        // (the missing-file prune) must not be resurrected from
        // the foreign list that still carries it, while a foreign
        // addition in the same list survives.
        let store = temp_file("recent-save-merge-prune");
        fs::write(&store, r#"["/macros/a.mcr","/macros/b.mcr"]"#).unwrap();
        let _loaded = load_recent_files_from(&store);
        fs::write(
            &store,
            r#"["/macros/a.mcr","/macros/b.mcr","/macros/c.mcr"]"#,
        )
        .unwrap();
        save_recent_files_to(&store, &recent_paths(&["/macros/a.mcr"])).unwrap();
        let raw: Vec<String> = serde_json::from_str(&fs::read_to_string(&store).unwrap()).unwrap();
        assert_eq!(raw, ["/macros/a.mcr", "/macros/c.mcr"]);
    }

    #[test]
    fn add_recent_file_ignores_blank_and_enforces_cap() {
        // A blank path must never become a phantom menu row, and the
        // list invariant (at most MAX_RECENT_FILES entries) holds
        // even if the caller hands over an over-cap list.
        let mut files: Vec<PathBuf> = (0..MAX_RECENT_FILES + 2)
            .map(|i| PathBuf::from(format!("/m{i}.mcr")))
            .collect();
        add_recent_file(&mut files, Path::new("   "));
        assert_eq!(files.len(), MAX_RECENT_FILES + 2);
        add_recent_file(&mut files, Path::new("/new.mcr"));
        assert_eq!(files.len(), MAX_RECENT_FILES);
        assert_eq!(files[0].as_path(), Path::new("/new.mcr"));

        // An over-cap entry past the cap is not a visible Recent
        // row, so recording it must behave like recording a new
        // path (drop the last visible entry, insert at the front)
        // — swapping it with slot 0 and only then truncating
        // evicted the most recent entry (`/m0.mcr`) instead.
        let mut files: Vec<PathBuf> = (0..MAX_RECENT_FILES + 2)
            .map(|i| PathBuf::from(format!("/m{i}.mcr")))
            .collect();
        add_recent_file(&mut files, Path::new("/m6.mcr"));
        assert_eq!(
            files,
            recent_paths(&["/m6.mcr", "/m0.mcr", "/m1.mcr", "/m2.mcr", "/m3.mcr"])
        );

        // A visible entry in an over-cap list still swaps with
        // slot 0 exactly as in a capped list.
        let mut files: Vec<PathBuf> = (0..MAX_RECENT_FILES + 2)
            .map(|i| PathBuf::from(format!("/m{i}.mcr")))
            .collect();
        add_recent_file(&mut files, Path::new("/m2.mcr"));
        assert_eq!(
            files,
            recent_paths(&["/m2.mcr", "/m1.mcr", "/m0.mcr", "/m3.mcr", "/m4.mcr"])
        );
    }

    #[test]
    fn add_recent_file_drops_existing_blank_and_duplicate_entries() {
        // The in-memory list can carry a blank phantom row and two
        // spellings of one file (both keyed lexically while the
        // file was missing at load). Recording anything must clean
        // them out instead of persisting them again — and the
        // swap-to-front quirk then applies to the cleaned list.
        let mut files = vec![
            "/macros/a.mcr".into(),
            "/macros/./a.mcr".into(),
            "   ".into(),
            "/macros/b.mcr".into(),
        ];
        add_recent_file(&mut files, Path::new("/macros/b.mcr"));
        assert_eq!(files, recent_paths(&["/macros/b.mcr", "/macros/a.mcr"]));

        // A trailing separator is the same spelling, not a second
        // entry; recording an unrelated file still cleans up, and
        // the kept entry is healed to the openable form.
        let mut files = vec!["/macros/a.mcr/".into(), "/macros/a.mcr".into()];
        add_recent_file(&mut files, Path::new("/macros/c.mcr"));
        assert_eq!(files, recent_paths(&["/macros/a.mcr", "/macros/c.mcr"]));
    }

    #[cfg(unix)]
    #[test]
    fn add_recent_file_drops_alias_duplicate_once_file_exists() {
        // Both spellings survived load cleaning while the file was
        // missing (lexical keys differ across `..`). Once the file
        // exists, the next record keys them canonically and must
        // drop the duplicate slot even when recording a third file.
        let store = temp_file("recent-add-alias-dup");
        let dir = store.parent().unwrap().to_path_buf();
        let real_dir = dir.join("real");
        fs::create_dir_all(real_dir.join("sub")).unwrap();
        let real = real_dir.join("a.mcr");
        fs::write(&real, "DELAY : 1\n").unwrap();
        let via_dotdot = real_dir
            .join("sub")
            .join("..")
            .join("a.mcr")
            .to_string_lossy()
            .into_owned();
        let real_s = real.to_string_lossy().into_owned();
        let mut files = vec![
            PathBuf::from(via_dotdot.clone()),
            PathBuf::from(real_s),
            "/macros/x.mcr".into(),
        ];
        add_recent_file(&mut files, Path::new("/macros/x.mcr"));
        assert_eq!(files, vec![PathBuf::from("/macros/x.mcr"), PathBuf::from(via_dotdot)]);
    }

    #[test]
    fn same_recent_path_normalises_spellings_without_probing() {
        assert!(same_recent_path(
            Path::new("/macros/sub/../a.mcr"),
            Path::new("/macros/a.mcr")
        ));
        assert!(same_recent_path(
            Path::new("/macros//./a.mcr/"),
            Path::new("/macros/a.mcr")
        ));
        assert!(!same_recent_path(
            Path::new("/macros/a.mcr"),
            Path::new("/macros/b.mcr")
        ));
        // A `..` that escapes a relative path is kept, so it cannot
        // collapse onto a sibling spelling.
        assert!(!same_recent_path(Path::new("../a.mcr"), Path::new("a.mcr")));
    }

    #[test]
    fn recent_canonicalize_timeout_falls_back_lexically_and_is_remembered() {
        // A stored entry on a dead network share: canonicalising it
        // blocks for the filesystem's own timeout (unbounded on a
        // hard mount), and the load/record paths run synchronously
        // at startup / on file open. The batch must give up at the
        // budget, keep canonical keys already resolved, key the
        // stuck spelling (and the unattempted ones behind it)
        // lexically, and remember ONLY the stuck spelling so the
        // next call neither pays the budget again nor parks
        // another worker thread in the dead filesystem.
        let registry: RecentCanonicalizeRegistry = Mutex::new(None);
        let spellings: Vec<PathBuf> = recent_paths(&["fast-a", "slow", "fast-b"]);
        let started = Instant::now();
        let keys = recent_path_keys_bounded(
            &spellings,
            Duration::from_millis(250),
            &registry,
            Arc::new(|p| {
                if p == Path::new("slow") {
                    std::thread::sleep(Duration::from_secs(3));
                }
                Some(PathBuf::from(format!("/canonical/{}", p.display())))
            }),
            false,
        );
        assert!(
            started.elapsed() < Duration::from_millis(1500),
            "batch must not wait out the stuck canonicalise: {:?}",
            started.elapsed()
        );
        assert_eq!(
            keys[0],
            RecentPathKey::Canonical(PathBuf::from("/canonical/fast-a"), None)
        );
        assert_eq!(keys[1], lexical_recent_key(Path::new("slow")));
        // Behind the stuck spelling: never attempted, lexical for
        // now — but not poisoned in the registry.
        assert_eq!(keys[2], lexical_recent_key(Path::new("fast-b")));
        {
            let registry = registry.lock().unwrap();
            let registry = registry.as_ref().unwrap();
            assert!(registry.timed_out.contains_key(Path::new("slow")));
            assert!(!registry.timed_out.contains_key(Path::new("fast-b")));
            assert!(!registry.timed_out.contains_key(Path::new("fast-a")));
        }

        // Next call: the stuck spelling is skipped without probing
        // (the canonicaliser must not even be called for it), and
        // the previously unattempted spelling now resolves.
        let probed: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let probed_in_worker = Arc::clone(&probed);
        let keys = recent_path_keys_bounded(
            &spellings,
            Duration::from_secs(5),
            &registry,
            Arc::new(move |p| {
                probed_in_worker.lock().unwrap().push(p.to_string_lossy().into_owned());
                Some(PathBuf::from(format!("/canonical/{}", p.display())))
            }),
            false,
        );
        assert_eq!(
            *probed.lock().unwrap(),
            ["fast-a".to_string(), "fast-b".to_string()]
        );
        assert_eq!(keys[1], lexical_recent_key(Path::new("slow")));
        assert_eq!(
            keys[2],
            RecentPathKey::Canonical(PathBuf::from("/canonical/fast-b"), None)
        );
    }

    #[test]
    fn recent_canonicalize_skip_expires_and_zero_budget_never_probes() {
        // An expired skip entry is probed again (the share may be
        // back), a missing file (canonicalise fails) keys lexically
        // exactly as before, identical spellings probe once, and a
        // zero budget probes nothing at all.
        let registry: RecentCanonicalizeRegistry = Mutex::new(Some(RecentCanonicalizeState {
            timed_out: HashMap::from([(
                PathBuf::from("back"),
                RecentCanonicalizeSkip {
                    retry_at: Instant::now() - Duration::from_secs(1),
                    worker_done: Arc::new(AtomicBool::new(true)),
                },
            )]),
            canonical: HashMap::new(),
        }));
        let spellings: Vec<PathBuf> = recent_paths(&["back", "missing", "missing", "/macros/./missing"]);
        let probed: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let probed_in_worker = Arc::clone(&probed);
        let keys = recent_path_keys_bounded(
            &spellings,
            Duration::from_secs(5),
            &registry,
            Arc::new(move |p| {
                probed_in_worker.lock().unwrap().push(p.to_string_lossy().into_owned());
                (p == Path::new("back")).then(|| PathBuf::from("/canonical/back"))
            }),
            false,
        );
        assert_eq!(
            *probed.lock().unwrap(),
            [
                "back".to_string(),
                "missing".to_string(),
                "/macros/./missing".to_string()
            ]
        );
        assert_eq!(
            keys[0],
            RecentPathKey::Canonical(PathBuf::from("/canonical/back"), None)
        );
        assert_eq!(keys[1], lexical_recent_key(Path::new("missing")));
        assert_eq!(keys[1], keys[2]);

        let keys = recent_path_keys_bounded(
            &spellings,
            Duration::ZERO,
            &registry,
            Arc::new(|_| panic!("zero budget must not probe")),
            false,
        );
        assert!(keys.iter().all(|k| matches!(k, RecentPathKey::Lexical(_))));
    }

    #[test]
    fn recent_canonicalize_skip_outlives_ttl_while_worker_still_parked() {
        // The skip TTL expiring must not re-probe a spelling whose
        // timed-out worker is STILL parked inside the filesystem
        // call (a hard-mounted share can hold it indefinitely):
        // each such re-probe would park one more worker thread on
        // the same dead spelling, accumulating for the whole
        // session. The spelling is probed again only after the
        // parked call finally returns.
        use std::sync::Condvar;
        let gate: Arc<(Mutex<bool>, Condvar)> = Arc::new((Mutex::new(false), Condvar::new()));
        let registry: RecentCanonicalizeRegistry = Mutex::new(None);
        let spellings: Vec<PathBuf> = recent_paths(&["slow"]);

        // First probe parks on the gate and times out.
        let gate_in_worker = Arc::clone(&gate);
        let keys = recent_path_keys_bounded(
            &spellings,
            Duration::from_millis(200),
            &registry,
            Arc::new(move |p| {
                let (lock, cvar) = &*gate_in_worker;
                let mut released = lock.lock().unwrap();
                while !*released {
                    released = cvar.wait(released).unwrap();
                }
                Some(PathBuf::from(format!("/canonical/{}", p.display())))
            }),
            false,
        );
        assert_eq!(keys[0], lexical_recent_key(Path::new("slow")));

        // Expire the skip TTL while the worker is still parked.
        let worker_done = {
            let mut registry = registry.lock().unwrap();
            let skip = registry
                .as_mut()
                .unwrap()
                .timed_out
                .get_mut(Path::new("slow"))
                .expect("timed-out spelling recorded");
            skip.retry_at = Instant::now() - Duration::from_secs(1);
            Arc::clone(&skip.worker_done)
        };
        assert!(!worker_done.load(Ordering::Relaxed));

        // Past the TTL but worker still parked: no re-probe (the
        // canonicaliser must not be called for "slow" at all),
        // while other spellings still resolve normally.
        let probed: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let probed_in_worker = Arc::clone(&probed);
        let spellings: Vec<PathBuf> = recent_paths(&["slow", "fast"]);
        let keys = recent_path_keys_bounded(
            &spellings,
            Duration::from_secs(5),
            &registry,
            Arc::new(move |p| {
                probed_in_worker.lock().unwrap().push(p.to_string_lossy().into_owned());
                Some(PathBuf::from(format!("/canonical/{}", p.display())))
            }),
            false,
        );
        assert_eq!(*probed.lock().unwrap(), ["fast".to_string()]);
        assert_eq!(keys[0], lexical_recent_key(Path::new("slow")));
        assert_eq!(
            keys[1],
            RecentPathKey::Canonical(PathBuf::from("/canonical/fast"), None)
        );

        // Release the parked call; once it has returned, the
        // expired skip lifts and the spelling probes again.
        {
            let (lock, cvar) = &*gate;
            *lock.lock().unwrap() = true;
            cvar.notify_all();
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while !worker_done.load(Ordering::Relaxed) {
            assert!(Instant::now() < deadline, "parked worker never returned");
            std::thread::sleep(Duration::from_millis(5));
        }
        let keys = recent_path_keys_bounded(
            &spellings,
            Duration::from_secs(5),
            &registry,
            Arc::new(|p| Some(PathBuf::from(format!("/canonical/{}", p.display())))),
            false,
        );
        assert_eq!(
            keys[0],
            RecentPathKey::Canonical(PathBuf::from("/canonical/slow"), None)
        );
    }

    #[test]
    fn recent_record_add_and_save_share_one_canonicalize_budget() {
        // One record = add + save. With TWO dead-share spellings
        // stored, separate budgets let the add spend its 500ms on
        // the first dead spelling (registering it in the skip
        // registry) and the save's preserve/lossy check spend a
        // second 500ms probing the next one — ~1s blocking the
        // UI per file open while dead entries first enter the
        // registry. A shared deadline caps the whole record at
        // one budget: the second dead spelling is not probed at
        // all (no extra parked worker), and the record still
        // lands lexically.
        let registry: RecentCanonicalizeRegistry = Mutex::new(None);
        let probed: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let probed_in_worker = Arc::clone(&probed);
        let canonicalize: RecentCanonicalizer = Arc::new(move |p: &Path| {
            probed_in_worker.lock().unwrap().push(p.to_string_lossy().into_owned());
            if p.to_str().is_some_and(|s| s.starts_with("dead")) {
                std::thread::sleep(Duration::from_secs(3));
            }
            Some(PathBuf::from(format!("/canonical/{}", p.display())))
        });
        // On-disk store the save's lossy check will re-read.
        let store = temp_file("recent-record-budget");
        fs::write(&store, r#"["dead-a","dead-b"]"#).unwrap();

        let mut files: Vec<PathBuf> = vec!["dead-a".into(), "dead-b".into()];
        let deadline = Instant::now() + Duration::from_millis(300);
        let started = Instant::now();
        add_recent_file_within(&mut files, Path::new("new"), deadline, &registry, &canonicalize);
        save_recent_files_to_within(&store, &files, deadline, &registry, &canonicalize).unwrap();
        assert!(
            started.elapsed() < Duration::from_millis(900),
            "add+save must share one budget, not spend one each: {:?}",
            started.elapsed()
        );
        // Only the first dead spelling was ever probed (by the
        // add); the save probed nothing once the deadline passed.
        assert_eq!(
            *probed.lock().unwrap(),
            ["new".to_string(), "dead-a".to_string()]
        );
        {
            let registry = registry.lock().unwrap();
            let registry = registry.as_ref().unwrap();
            assert!(registry.timed_out.contains_key(Path::new("dead-a")));
            assert!(!registry.timed_out.contains_key(Path::new("dead-b")));
        }
        // Persist semantics unchanged: new entry recorded, both
        // dead entries kept, store round-trips.
        assert_eq!(files, recent_paths(&["dead-a", "dead-b", "new"]));
        assert_eq!(
            fs::read_to_string(&store).unwrap(),
            r#"["dead-a","dead-b","new"]"#
        );

        // The load phase shares the same way: a load that ate
        // the budget leaves the add nothing to probe with.
        let probed_before = probed.lock().unwrap().len();
        let deadline = Instant::now() + Duration::from_millis(300);
        let started = Instant::now();
        let mut files = load_recent_files_from_within(&store, deadline, &registry, &canonicalize);
        add_recent_file_within(&mut files, Path::new("newer"), deadline, &registry, &canonicalize);
        assert!(
            started.elapsed() < Duration::from_millis(900),
            "load+add must share one budget: {:?}",
            started.elapsed()
        );
        // dead-a is skip-registered; dead-b is the load's one
        // probe; the add probes nothing past the deadline.
        assert_eq!(
            probed.lock().unwrap()[probed_before..],
            ["dead-b".to_string()]
        );
        assert_eq!(files, recent_paths(&["dead-a", "dead-b", "new", "newer"]));
    }

    #[test]
    fn recent_save_past_deadline_preserves_alias_duplicate_from_canonical_cache() {
        // The on-disk store holds an alias-duplicate pair (two
        // spellings of one file). An earlier load resolved both
        // spellings and dropped the duplicate from the in-memory
        // list; a later record then spends its whole shared
        // budget on a newly dead spelling, so the save's
        // preserve/lossy check runs past the deadline. Keying
        // lexically there misses the alias pair and overwrites
        // the duplicate spelling with no `.bak` trace. The check
        // must instead reuse the canonical results the load
        // already paid for — recognising the pair and preserving
        // the original, without probing anything past the
        // deadline (no second budget, no extra parked worker).
        let registry: RecentCanonicalizeRegistry = Mutex::new(None);
        let probed: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let probed_in_worker = Arc::clone(&probed);
        let canonicalize: RecentCanonicalizer = Arc::new(move |p: &Path| {
            probed_in_worker.lock().unwrap().push(p.to_string_lossy().into_owned());
            if p.to_str().is_some_and(|s| s.starts_with("dead")) {
                std::thread::sleep(Duration::from_secs(3));
            }
            if p.to_str().is_some_and(|s| s.starts_with("alias")) {
                Some(PathBuf::from("/canonical/same"))
            } else {
                Some(PathBuf::from(format!("/canonical/{}", p.display())))
            }
        });
        let store = temp_file("recent-alias-preserve");
        let original = r#"["alias-a","alias-b"]"#;
        fs::write(&store, original).unwrap();

        // Earlier load: resolves the pair, keeps one spelling.
        let mut files = load_recent_files_from_within(
            &store,
            Instant::now() + Duration::from_secs(5),
            &registry,
            &canonicalize,
        );
        assert_eq!(files, recent_paths(&["alias-a"]));

        // Record a spelling on a share that has just died: the
        // add eats the shared budget, the save runs past it.
        probed.lock().unwrap().clear();
        let deadline = Instant::now() + Duration::from_millis(300);
        let started = Instant::now();
        add_recent_file_within(&mut files, Path::new("dead-new"), deadline, &registry, &canonicalize);
        save_recent_files_to_within(&store, &files, deadline, &registry, &canonicalize).unwrap();
        assert!(
            started.elapsed() < Duration::from_millis(900),
            "record must stay within one budget: {:?}",
            started.elapsed()
        );
        // The save probed nothing past the deadline...
        assert_eq!(*probed.lock().unwrap(), ["dead-new".to_string()]);
        // ...yet the alias-duplicate original was preserved
        // before being overwritten.
        let bak = PathBuf::from(format!("{}.bak", store.display()));
        assert_eq!(fs::read_to_string(&bak).unwrap(), original);
        assert_eq!(files, recent_paths(&["alias-a", "dead-new"]));
        assert_eq!(
            fs::read_to_string(&store).unwrap(),
            r#"["alias-a","dead-new"]"#
        );
    }

    #[test]
    fn recent_writer_recheck_shares_deadline_on_canonical_store_name() {
        // The writer's own preserve re-check judges a store
        // carrying its canonical `recent.json` name. It must run
        // under the record's shared deadline like the caller's
        // preserve step: with a fresh budget it re-probes the
        // next dead spelling behind the one the add just
        // registered, spending a second budget on one file open.
        let registry: RecentCanonicalizeRegistry = Mutex::new(None);
        let probed: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let probed_in_worker = Arc::clone(&probed);
        let canonicalize: RecentCanonicalizer = Arc::new(move |p: &Path| {
            probed_in_worker.lock().unwrap().push(p.to_string_lossy().into_owned());
            if p.to_str().is_some_and(|s| s.starts_with("dead")) {
                std::thread::sleep(Duration::from_secs(3));
            }
            Some(PathBuf::from(format!("/canonical/{}", p.display())))
        });
        let store = temp_file("recent-writer-budget")
            .parent()
            .unwrap()
            .join(RECENT_FILE);
        fs::write(&store, r#"["dead-a","dead-b"]"#).unwrap();

        let mut files: Vec<PathBuf> = vec!["dead-a".into(), "dead-b".into()];
        let deadline = Instant::now() + Duration::from_millis(300);
        let started = Instant::now();
        add_recent_file_within(&mut files, Path::new("new"), deadline, &registry, &canonicalize);
        save_recent_files_to_within(&store, &files, deadline, &registry, &canonicalize).unwrap();
        assert!(
            started.elapsed() < Duration::from_millis(900),
            "add+save+writer re-check must share one budget: {:?}",
            started.elapsed()
        );
        // dead-b was never probed: neither the save's preserve
        // step nor the writer's re-check opened a second budget.
        assert_eq!(
            *probed.lock().unwrap(),
            ["new".to_string(), "dead-a".to_string()]
        );
        {
            let state = registry.lock().unwrap();
            let state = state.as_ref().unwrap();
            assert!(state.timed_out.contains_key(Path::new("dead-a")));
            assert!(!state.timed_out.contains_key(Path::new("dead-b")));
        }
        assert_eq!(
            fs::read_to_string(&store).unwrap(),
            r#"["dead-a","dead-b","new"]"#
        );
    }

    #[test]
    fn recent_alias_cache_scope_and_unresolved_residual() {
        // Pin the cache's scope and the remaining residual:
        // - an alias pair NEVER resolved in this process, with
        //   distinct file names and no `..` detour for the
        //   lexical fallback to collapse, is still missed past
        //   the deadline (nothing paid for its identity yet, and
        //   probing it is exactly the hang the budget exists to
        //   avoid);
        // - once resolved, the lossy check recognises the pair
        //   past the deadline from the cache;
        // - load dedupe never uses the cache, so a stale entry
        //   cannot drop a now-distinct menu entry;
        // - a fresh "missing" answer beats the cache in the
        //   lossy check.
        let registry: RecentCanonicalizeRegistry = Mutex::new(None);
        let probed: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let probed_in_worker = Arc::clone(&probed);
        let alias_b_gone = Arc::new(AtomicBool::new(false));
        let alias_b_gone_in_worker = Arc::clone(&alias_b_gone);
        let canonicalize: RecentCanonicalizer = Arc::new(move |p: &Path| {
            probed_in_worker.lock().unwrap().push(p.to_string_lossy().into_owned());
            if p == "alias-b" && alias_b_gone_in_worker.load(Ordering::Relaxed) {
                return None;
            }
            if p.to_str().is_some_and(|s| s.starts_with("alias")) {
                Some(PathBuf::from("/canonical/same"))
            } else {
                Some(PathBuf::from(format!("/canonical/{}", p.display())))
            }
        });
        let text = r#"["alias-a","alias-b"]"#;
        let past_deadline = Instant::now() - Duration::from_secs(1);

        // Never resolved: missed past the deadline, nothing probed.
        assert!(!recent_document_is_lossy_within(
            text,
            past_deadline,
            &registry,
            &canonicalize
        ));
        assert!(probed.lock().unwrap().is_empty());

        // Within budget the pair is recognised (and cached)...
        assert!(recent_document_is_lossy_within(
            text,
            Instant::now() + Duration::from_secs(5),
            &registry,
            &canonicalize
        ));
        // ...so past the deadline it is recognised from cache,
        // still probing nothing.
        probed.lock().unwrap().clear();
        assert!(recent_document_is_lossy_within(
            text,
            past_deadline,
            &registry,
            &canonicalize
        ));
        assert!(probed.lock().unwrap().is_empty());

        // Load dedupe past the deadline stays lexical: both
        // spellings survive, cache notwithstanding.
        let store = temp_file("recent-alias-cache-scope");
        fs::write(&store, text).unwrap();
        let files = load_recent_files_from_within(&store, past_deadline, &registry, &canonicalize);
        assert_eq!(files, recent_paths(&["alias-a", "alias-b"]));

        // A fresh resolution wins over the cache: alias-b now
        // missing means no alias pair, however the cache reads.
        alias_b_gone.store(true, Ordering::Relaxed);
        assert!(!recent_document_is_lossy_within(
            text,
            Instant::now() + Duration::from_secs(5),
            &registry,
            &canonicalize
        ));
    }

    #[test]
    fn recent_lossy_check_reaches_alias_pair_behind_dead_spelling() {
        // An alias pair never resolved in this process, sitting
        // behind a dead spelling, used to miss the preserve: the
        // lossy check probed in document order, the dead spelling
        // ate the whole budget, and the pair keyed lexically as
        // two distinct entries. Two cheap, probe-free/order-only
        // defences, scoped to the lossy check alone:
        // - spellings sharing a file name with another entry (the
        //   alias candidates) probe before unique-name spellings,
        //   so a fast local pair resolves before a dead unique
        //   entry can eat the budget — same budget, same single
        //   worker, no extra probes;
        // - a spelling still unresolved past the deadline keys by
        //   its lexically normalised form (`..` collapsed), so a
        //   `..` alias pair is recognised with no probe at all.
        //   A fresh resolution proving the pair distinct still
        //   wins, and load dedupe never sees either defence.
        let registry: RecentCanonicalizeRegistry = Mutex::new(None);
        let probed: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let probed_in_worker = Arc::clone(&probed);
        let canonicalize: RecentCanonicalizer = Arc::new(move |p: &Path| {
            probed_in_worker.lock().unwrap().push(p.to_string_lossy().into_owned());
            if p.to_str().is_some_and(|s| s.starts_with("dead")) {
                std::thread::sleep(Duration::from_secs(3));
            }
            if p.to_str().is_some_and(|s| s.contains("same.mcr")) {
                Some(PathBuf::from("/canonical/same.mcr"))
            } else {
                Some(PathBuf::from(format!("/canonical/{}", p.display())))
            }
        });

        // Symlink-style alias pair behind a dead spelling, budget
        // intact when the check starts: candidates probe first.
        let text = r#"["dead/other.mcr","link/same.mcr","real/same.mcr"]"#;
        let started = Instant::now();
        assert!(recent_document_is_lossy_within(
            text,
            Instant::now() + Duration::from_millis(300),
            &registry,
            &canonicalize
        ));
        assert!(
            started.elapsed() < Duration::from_millis(900),
            "candidate-first probing must stay in budget: {:?}",
            started.elapsed()
        );
        assert_eq!(
            *probed.lock().unwrap(),
            [
                "link/same.mcr".to_string(),
                "real/same.mcr".to_string(),
                "dead/other.mcr".to_string()
            ]
        );

        // `..` alias pair with the deadline already past (an
        // earlier phase ate it): recognised lexically, probing
        // nothing, even though neither spelling ever resolved.
        let registry: RecentCanonicalizeRegistry = Mutex::new(None);
        probed.lock().unwrap().clear();
        let text = r#"["dead/other.mcr","/macros/sub/../same.mcr","/macros/same.mcr"]"#;
        assert!(recent_document_is_lossy_within(
            text,
            Instant::now() - Duration::from_secs(1),
            &registry,
            &canonicalize
        ));
        assert!(probed.lock().unwrap().is_empty());

        // Load dedupe is untouched: past the deadline both `..`
        // spellings survive (collapsing `..` lexically would be
        // wrong across symlinks, so only the preserve check —
        // where a false positive costs one `.bak` — may do it).
        let store = temp_file("recent-alias-behind-dead");
        fs::write(&store, text).unwrap();
        let files = load_recent_files_from_within(
            &store,
            Instant::now() - Duration::from_secs(1),
            &registry,
            &canonicalize,
        );
        assert_eq!(
            files,
            recent_paths(&[
                "dead/other.mcr",
                "/macros/sub/../same.mcr",
                "/macros/same.mcr"])
        );

        // A fresh resolution proving a `..` pair distinct (the
        // `..` crosses a symlink to elsewhere) beats the lexical
        // fallback: no preserve for two genuinely distinct files.
        let registry: RecentCanonicalizeRegistry = Mutex::new(None);
        let distinct: RecentCanonicalizer = Arc::new(|p: &Path| {
            if p.to_str().is_some_and(|s| s.contains("sub")) {
                Some(PathBuf::from("/elsewhere/same.mcr"))
            } else {
                Some(PathBuf::from("/macros/same.mcr"))
            }
        });
        assert!(!recent_document_is_lossy_within(
            r#"["/macros/sub/../same.mcr","/macros/same.mcr"]"#,
            Instant::now() + Duration::from_secs(5),
            &registry,
            &distinct
        ));
    }

    #[test]
    fn json_round_trip_persists_window_geometry() {
        let s = Settings {
            playback_speed: 9,
            window_top: 100,
            window_width: 800,
            ..Default::default()
        };
        let path = temp_file("roundtrip");
        save_settings_to(&path, &s).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"WindowTop\":100"));
        assert!(text.contains("\"WindowWidth\":800"));
        assert!(text.contains("\"PlaybackSpeed\":9"));

        let loaded = load_settings_from(&path);
        assert_eq!(loaded.playback_speed, 9);
        assert_eq!(loaded.window_top, 100);
        assert_eq!(loaded.window_width, 800);
    }

    #[test]
    fn serde_default_keeps_window_defaults_on_empty_object() {
        let s: Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(s.window_top, -1);
        assert_eq!(s.window_height, -1);
        assert_eq!(s.number_of_playbacks, 1);
    }

    #[test]
    fn stored_window_origin_minus_one_clamps_to_zero() {
        // audit F1: a stored -1 is NOT the unset sentinel — the specified
        // WindowTop/WindowLeft getters clamp any stored <0 to 0.
        let path = temp_file("win-origin-neg1");
        fs::write(&path, br#"{"WindowTop":-1,"WindowLeft":-1}"#).unwrap();
        let loaded = load_settings_from(&path);
        assert_eq!(loaded.window_top, 0);
        assert_eq!(loaded.window_left, 0);
    }

    /// audit w4 §4.8: [`stored_window_origin`] is the SINGLE rule both
    /// persistence paths use — the JSON path above (via
    /// `normalize_stored_window_origin`, exercised end-to-end by
    /// `stored_window_origin_minus_one_clamps_to_zero`) and the HKCU
    /// `import_windows_registry_settings` path (cfg(windows), verified
    /// manually against the real registry). Pin the truth table here so
    /// the Windows-only call site can't silently diverge.
    #[test]
    fn stored_window_origin_truth_table_both_paths() {
        assert_eq!(stored_window_origin(None), -1); // missing -> unset sentinel
        assert_eq!(stored_window_origin(Some(-1)), 0); // stored -1 -> C# clamp
        assert_eq!(stored_window_origin(Some(-5)), -5); // other negatives raw
        assert_eq!(stored_window_origin(Some(0)), 0);
        assert_eq!(stored_window_origin(Some(640)), 640);
    }

    #[test]
    fn missing_window_origin_keys_keep_unset_sentinel() {
        // Absent keys keep -1 (the centred `GetValue` default path);
        // other negatives normalize to 0 at load — apply-identical to
        // the specified getters clamping every stored <0 to 0, and it
        // lets the garbage-heal merge rewrite the stored value.
        let path = temp_file("win-origin-missing");
        fs::write(&path, br#"{"PlaybackSpeed":7}"#).unwrap();
        let loaded = load_settings_from(&path);
        assert_eq!(loaded.window_top, -1);
        assert_eq!(loaded.window_left, -1);

        let path = temp_file("win-origin-neg5");
        fs::write(&path, br#"{"WindowTop":-5,"WindowLeft":-2}"#).unwrap();
        let loaded = load_settings_from(&path);
        assert_eq!(loaded.window_top, 0);
        assert_eq!(loaded.window_left, 0);
    }

    #[test]
    fn unset_window_geometry_keys_are_omitted_on_save() {
        // The -1 unset sentinel must never reach the file: an absent
        // key reloads as unset (centred default), while a stored -1
        // would clamp to 0 (audit F1).
        let path = temp_file("win-origin-omit");
        save_settings_to(&path, &Settings::default()).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        for key in [
            "\"WindowTop\"",
            "\"WindowLeft\"",
            "\"WindowWidth\"",
            "\"WindowHeight\"",
        ] {
            assert!(!text.contains(key), "{key} should be absent: {text}");
        }
        let loaded = load_settings_from(&path);
        assert_eq!(loaded.window_top, -1);
        assert_eq!(loaded.window_height, -1);
    }

    /// W4-M8: one wrong-typed field falls back to ITS default while the
    /// other fields still load — the specified per-value `GetValue` analogue.
    /// Previously `unwrap_or_default()` reset all 37 settings.
    #[test]
    fn bad_typed_field_falls_back_per_field() {
        let path = temp_file("lenient-field");
        fs::write(
            &path,
            br#"{"PlaybackSpeed":"fast","NumberOfPlaybacks":42,"PauseOnMouse":true,"WindowTop":"soon"}"#,
        )
        .unwrap();
        let s = load_settings_from(&path);
        // Bad fields -> their own defaults...
        assert_eq!(s.playback_speed, Settings::default().playback_speed);
        assert_eq!(s.window_top, -1);
        // ...good fields survive.
        assert_eq!(s.number_of_playbacks, 42);
        assert!(s.pause_on_mouse);
    }

    /// Unambiguous numeric spellings a hand editor or sync tool can
    /// emit must load as the value they denote, not the field
    /// default: an integral float for an integer field (`0.0` for an
    /// unbound hotkey used to re-arm the default chord, `7.0`
    /// playbacks reset to 1) and a numeric 0/1 for a boolean field
    /// (`EnableKeyboardRecording: 0` used to load as the `true`
    /// default, recording the keyboard the user turned off). The
    /// launcher store already coerces the same spellings. Genuinely
    /// ambiguous values keep the per-field fallback: non-integral
    /// floats, non-decimal strings, and booleans in numeric
    /// fields (the string spellings are pinned separately below).
    #[test]
    fn numeric_spellings_coerce_instead_of_defaulting() {
        let path = temp_file("lenient-numeric-spellings");
        fs::write(
            &path,
            br#"{"EnableKeyboardRecording":0,"BlockInputOnPlayback":1,"SpyMode":0.0,"PauseOnMouse":2,"RecordKey":0.0,"NumberOfPlaybacks":7.0,"PlaybackSpeed":9.0,"PausePlayKeyMod":0.0,"WindowWidth":900.0,"WindowTop":-1.0}"#,
        )
        .unwrap();
        let mut s = load_settings_from(&path);
        assert!(!s.enable_keyboard_recording);
        assert!(s.block_input_on_playback);
        assert!(!s.spy_mode);
        assert!(s.pause_on_mouse);
        assert_eq!(s.record_key, 0);
        assert_eq!(s.number_of_playbacks, 7);
        assert_eq!(s.playback_speed, 9);
        assert_eq!(s.pause_play_key_mod, HotkeyModifiers::NONE);
        assert_eq!(s.window_width, 900);
        // A stored -1.0 origin is a stored -1, not the unset
        // sentinel: it normalizes to 0 like the integer spelling.
        assert_eq!(s.window_top, 0);

        // The next save heals the wrong-typed spellings to
        // canonical JSON types (numeric booleans, the stored
        // -1.0 origin); a numeric spelling of exactly the
        // loaded value is not garbage and keeps its spelling.
        s.hide_play_wnd = true;
        save_settings_to(&path, &s).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        let doc: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(doc["EnableKeyboardRecording"], serde_json::json!(false));
        assert_eq!(doc["BlockInputOnPlayback"], serde_json::json!(true));
        assert!(text.contains(r#""RecordKey":0.0"#), "{text}");
        assert!(text.contains(r#""NumberOfPlaybacks":7.0"#), "{text}");
        assert!(text.contains(r#""WindowWidth":900.0"#), "{text}");
        assert_eq!(doc["WindowTop"], serde_json::json!(0));

        // Ambiguous spellings still fall back per field.
        fs::write(
            &path,
            br#"{"PlaybackSpeed":5.5,"SpyMode":"maybe","WindowHeight":"700px","AbortPlayKeyMod":true,"NumberOfPlaybacks":42}"#,
        )
        .unwrap();
        let s = load_settings_from(&path);
        assert_eq!(s.playback_speed, 5);
        assert!(!s.spy_mode);
        assert_eq!(s.window_height, -1);
        assert_eq!(s.abort_play_key_mod, HotkeyModifiers::CONTROL);
        assert_eq!(s.number_of_playbacks, 42);
    }

    /// The string spellings of the same unambiguous values load
    /// too, like the launcher and scheduler stores: a hand-edited
    /// `EnableKeyboardRecording: "false"` must not load as the
    /// `true` default (recording what the user turned off), a
    /// decimal-string hotkey/count must not resurrect defaults,
    /// and a stored `WindowTop: "-1"` is a stored -1 (clamps to
    /// 0), not the unset sentinel. Value-preserving spellings
    /// heal on save without a `.bak`; an oversize spelling
    /// clamps like its numeric form and stays lossy, so the
    /// original is preserved. Ambiguous strings keep the
    /// per-field fallback.
    #[test]
    fn string_spellings_coerce_instead_of_defaulting() {
        let path = temp_file("lenient-string-spellings");
        fs::write(
            &path,
            br#"{"EnableKeyboardRecording":"false","BlockInputOnPlayback":" True ","SpyMode":"0","PauseOnMouse":"1","RecordKey":"0","NumberOfPlaybacks":" 7 ","PlaybackSpeed":"9","PausePlayKeyMod":"0.0","WindowWidth":"900","WindowTop":"-1","UiScalePercent":"150"}"#,
        )
        .unwrap();
        let s = load_settings_from(&path);
        assert!(!s.enable_keyboard_recording);
        assert!(s.block_input_on_playback);
        assert!(!s.spy_mode);
        assert!(s.pause_on_mouse);
        assert_eq!(s.record_key, 0);
        assert_eq!(s.number_of_playbacks, 7);
        assert_eq!(s.playback_speed, 9);
        assert_eq!(s.pause_play_key_mod, HotkeyModifiers::NONE);
        assert_eq!(s.window_width, 900);
        assert_eq!(s.window_top, 0);
        assert_eq!(s.ui_scale_percent, 150);
        save_settings_to(&path, &s).unwrap();
        let doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(doc["EnableKeyboardRecording"], serde_json::json!(false));
        assert_eq!(doc["NumberOfPlaybacks"], serde_json::json!(7));
        assert_eq!(doc["WindowWidth"], serde_json::json!(900));
        assert_eq!(doc["UiScalePercent"], serde_json::json!(150));
        assert!(
            !path.with_file_name("data.json.bak").exists(),
            "value-preserving spellings need no backup"
        );

        // Oversize decimal string clamps like the numeric
        // spelling, and the clamped original is `.bak`-kept.
        let path = temp_file("lenient-string-oversize");
        let original = br#"{"PlaybackSpeed":"3000000000"}"#;
        fs::write(&path, original).unwrap();
        let s = load_settings_from(&path);
        assert_eq!(s.playback_speed, 9);
        save_settings_to(&path, &s).unwrap();
        assert_eq!(
            fs::read(path.with_file_name("data.json.bak")).unwrap(),
            original
        );

        // Ambiguous strings still fall back per field.
        fs::write(
            &path,
            br#"{"PlaybackSpeed":"5.5","SpyMode":"maybe","WindowHeight":"700px","AbortPlayKeyMod":"ctrl+banana","NumberOfPlaybacks":42}"#,
        )
        .unwrap();
        let s = load_settings_from(&path);
        assert_eq!(s.playback_speed, 5);
        assert!(!s.spy_mode);
        assert_eq!(s.window_height, -1);
        assert_eq!(s.abort_play_key_mod, HotkeyModifiers::CONTROL);
        assert_eq!(s.number_of_playbacks, 42);
    }

    /// The word spellings of a boolean a hand editor writes
    /// (`"yes"`/`"no"`, `"on"`/`"off"`, `"enabled"`/
    /// `"disabled"`) load as the value they denote, like the
    /// `"true"`/`"false"` and integer strings: previously
    /// `EnableKeyboardRecording: "no"` fell back to the `true`
    /// default and recorded the keyboard the user turned off,
    /// and `SpyMode: "yes"` silently stayed off. The same words
    /// are the boolean grammar the macro flag slots and the
    /// compile CLI already accept. Value-preserving on save
    /// (no `.bak`), like `"false"`; a non-word string still
    /// keeps the per-field fallback.
    #[test]
    fn word_bool_spellings_load_as_denoted() {
        let path = temp_file("lenient-word-bools");
        fs::write(
            &path,
            br#"{"EnableKeyboardRecording":"no","SpyMode":" YES ","PauseOnMouse":"on","BlockInputOnPlayback":"Off","HidePlayWnd":"enabled","RecordMouseMoves":"disabled","NumberOfPlaybacks":7}"#,
        )
        .unwrap();
        let s = load_settings_from(&path);
        assert!(!s.enable_keyboard_recording);
        assert!(s.spy_mode);
        assert!(s.pause_on_mouse);
        assert!(!s.block_input_on_playback);
        assert!(s.hide_play_wnd);
        assert!(!s.record_mouse_moves);
        assert_eq!(s.number_of_playbacks, 7);
        save_settings_to(&path, &s).unwrap();
        let doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(doc["EnableKeyboardRecording"], serde_json::json!(false));
        assert_eq!(doc["SpyMode"], serde_json::json!(true));
        assert!(
            !path.with_file_name("data.json.bak").exists(),
            "value-preserving spellings need no backup"
        );

        // A non-word string still falls back per field.
        fs::write(&path, br#"{"SpyMode":"maybe","PauseOnMouse":"y"}"#).unwrap();
        let s = load_settings_from(&path);
        assert!(!s.spy_mode);
        assert!(!s.pause_on_mouse);
    }

    /// The same word spellings in the launcher stores
    /// (`Enabled`/`StartLauncherMinimized`/`AutoStart`) are
    /// value-preserving there too: the ui load coerces them
    /// (see `launcher::coerce_bool`), so the lossy predicates
    /// must not `.bak`-preserve a document whose only offence
    /// is `Enabled: "no"`. A non-word string stays lossy.
    #[test]
    fn word_bool_spellings_are_value_preserving_in_launcher_stores() {
        for spelling in ["yes", "no", "on", "off", "enabled", "disabled", " YES "] {
            assert!(
                !launcher_document_is_lossy(&format!(
                    r#"{{"Hotkeys":[{{"Key":88,"Modifier":2,"Path":"a.mcr","Enabled":"{spelling}"}}],"StartLauncherMinimized":"{spelling}"}}"#
                )),
                "Enabled/StartLauncherMinimized {spelling:?}"
            );
            assert!(
                !launcher_settings_document_is_lossy(&format!(
                    r#"{{"AutoStart":"{spelling}"}}"#
                )),
                "AutoStart {spelling:?}"
            );
        }
        assert!(launcher_document_is_lossy(
            r#"{"Hotkeys":[{"Key":88,"Enabled":"y"}]}"#
        ));
        assert!(launcher_settings_document_is_lossy(
            r#"{"AutoStart":"maybe"}"#
        ));
    }

    /// The modifier names the UI itself shows (`Ctrl+Q`,
    /// `Shift+Ctrl+Alt+Windows+P` — `keys_representation`) load
    /// as the flags they name instead of falling back to the
    /// field default: a hand-edited `StepByStepPlayKeyMod:
    /// "Ctrl"` used to arm Ctrl+Alt (the default), and
    /// `RecordKeyMod: "Shift"` armed Ctrl. `"None"` is the
    /// unbound label the UI shows for no modifiers. A name
    /// list with an unknown token stays ambiguous and keeps
    /// the per-field fallback.
    #[test]
    fn modifier_name_spellings_load_as_named() {
        let path = temp_file("lenient-modifier-names");
        fs::write(
            &path,
            br#"{"StepByStepPlayKeyMod":"Ctrl","RecordKeyMod":"Shift","AbortPlayKeyMod":"ctrl+alt","PausePlayKeyMod":"Windows","AbortRecKeyMod":"None"}"#,
        )
        .unwrap();
        let s = load_settings_from(&path);
        assert_eq!(s.step_by_step_play_key_mod, HotkeyModifiers::CONTROL);
        assert_eq!(s.record_key_mod, HotkeyModifiers::SHIFT);
        assert_eq!(
            s.abort_play_key_mod,
            HotkeyModifiers::CONTROL | HotkeyModifiers::ALT
        );
        assert_eq!(s.pause_play_key_mod, HotkeyModifiers::WIN);
        assert_eq!(s.abort_rec_key_mod, HotkeyModifiers::NONE);

        // Unknown tokens keep the fallback, never a partial chord.
        fs::write(
            &path,
            br#"{"StepByStepPlayKeyMod":"Ctrl+Banana","RecordKeyMod":"oops"}"#,
        )
        .unwrap();
        let s = load_settings_from(&path);
        assert_eq!(
            s.step_by_step_play_key_mod,
            HotkeyModifiers::CONTROL | HotkeyModifiers::ALT
        );
        assert_eq!(s.record_key_mod, HotkeyModifiers::CONTROL);
    }

    /// The key names the UI itself shows (`Ctrl+F9`, `Space`,
    /// `PageUp` — `keys_representation`) load as the VK they name
    /// instead of falling back to the field default: a hand-edited
    /// `RecordKey: "F9"` used to arm the default R, and
    /// `AbortRecKey: "None"` (the unbound label) armed Q. Unknown
    /// names keep the per-field fallback, and a numeric string
    /// stays the numeric VK it already denoted (`"5"` is VK 5,
    /// not the D5 row the bare digit displays as).
    #[test]
    fn key_name_spellings_load_as_named() {
        let path = temp_file("lenient-key-names");
        fs::write(
            &path,
            br#"{"RecordKey":"F9","AbortPlayKey":"space","PausePlayKey":"PageUp","StepByStepPlayKey":"q","AbortRecKey":"None"}"#,
        )
        .unwrap();
        let s = load_settings_from(&path);
        assert_eq!(s.record_key, 120);
        assert_eq!(s.abort_play_key, 32);
        assert_eq!(s.pause_play_key, 33);
        assert_eq!(s.step_by_step_play_key, 81);
        assert_eq!(s.abort_rec_key, 0);

        // Unknown names keep the fallback; numeric strings are
        // unchanged.
        fs::write(
            &path,
            br#"{"RecordKey":"Banana","AbortPlayKey":"F25","PausePlayKey":"5"}"#,
        )
        .unwrap();
        let s = load_settings_from(&path);
        assert_eq!(s.record_key, 82);
        assert_eq!(s.abort_play_key, 81);
        assert_eq!(s.pause_play_key, 5);
    }

    /// W4-M8: `null` and wrong-typed bools/modifiers are per-field too;
    /// non-object documents still yield pure defaults.
    #[test]
    fn lenient_parse_still_defaults_whole_non_object() {
        let path = temp_file("lenient-nonobject");
        fs::write(&path, b"[1,2,3]").unwrap();
        assert_eq!(
            serde_json::to_string(&load_settings_from(&path)).unwrap(),
            serde_json::to_string(&Settings::default()).unwrap()
        );
        let path = temp_file("lenient-nulls");
        fs::write(
            &path,
            br#"{"PlaybackSpeed":null,"SpyMode":"maybe","AbortPlayKeyMod":true,"NumberOfPlaybacks":7}"#,
        )
        .unwrap();
        let s = load_settings_from(&path);
        assert_eq!(s.playback_speed, 5);
        assert!(!s.spy_mode);
        assert_eq!(s.abort_play_key_mod, HotkeyModifiers::CONTROL);
        assert_eq!(s.number_of_playbacks, 7);
    }

    /// W4-H1: a save after load must NOT revert keys another process
    /// wrote since our load — only keys this process actually changed
    /// are overlaid. Simulates: we load, the "launcher" rewrites
    /// `PlaybackSpeed`, we change `PauseOnMouse` and save.
    #[test]
    fn save_merges_per_key_preserving_foreign_writes() {
        let path = temp_file("merge-foreign");
        fs::write(&path, br#"{"PlaybackSpeed":5,"PauseOnMouse":false}"#).unwrap();
        let mut ours = load_settings_from(&path);
        assert_eq!(ours.playback_speed, 5);

        // "Other process" edits the file directly.
        fs::write(
            &path,
            br#"{"PlaybackSpeed":9,"PauseOnMouse":false,"FutureKey":"keep"}"#,
        )
        .unwrap();

        // We change ONE key and save our (stale) in-memory copy.
        ours.pause_on_mouse = true;
        save_settings_to(&path, &ours).unwrap();

        let text = fs::read_to_string(&path).unwrap();
        let doc: serde_json::Value = serde_json::from_str(&text).unwrap();
        // Our change landed...
        assert_eq!(doc["PauseOnMouse"], serde_json::json!(true));
        // ...the foreign PlaybackSpeed edit survived (would have been
        // reverted to 5 by the old whole-file write)...
        assert_eq!(doc["PlaybackSpeed"], serde_json::json!(9));
        // ...and the foreign unknown key is preserved (SetValue never
        // deletes sibling values).
        assert_eq!(doc["FutureKey"], serde_json::json!("keep"));
    }

    /// Foreign/future keys are preserved verbatim — including
    /// numbers this build's numeric types cannot represent: an
    /// integer past `u64`, a negative past `i64`, and a decimal
    /// with more precision than `f64` must survive a save
    /// digit-for-digit, not be rounded through `f64` (a newer
    /// version's id/counter would silently change value).
    #[test]
    fn save_preserves_foreign_numbers_beyond_f64_precision() {
        let path = temp_file("merge-foreign-big-numbers");
        fs::write(
            &path,
            br#"{"PlaybackSpeed":5,"FutureId":123456789012345678901234567890,"FutureNeg":-123456789012345678901234567890,"FutureDecimal":1.000000000000000001,"Nested":{"Counter":340282366920938463463374607431768211456}}"#,
        )
        .unwrap();
        let mut ours = load_settings_from(&path);
        ours.pause_on_mouse = true;
        save_settings_to(&path, &ours).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        for token in [
            "123456789012345678901234567890",
            "-123456789012345678901234567890",
            "1.000000000000000001",
            "340282366920938463463374607431768211456",
        ] {
            assert!(text.contains(token), "{token} lost in {text}");
        }
    }

    /// A number's spelling is not its value: known keys stored as
    /// `7.00` / `1e2` / `-0` / `900.0` load as exactly those
    /// values, so a load + save with NO user change must not
    /// churn them to the canonical integer spelling (the garbage
    /// heal judged them altered because number equality is
    /// spelling-sensitive), must not earn a `.bak`, and must be
    /// stable across a second cycle. Foreign numbers in the
    /// same spellings ride along digit-for-digit either way.
    #[test]
    fn save_preserves_numeric_spellings_without_user_change() {
        let path = temp_file("merge-numeric-spellings");
        fs::write(
            &path,
            br#"{"NumberOfPlaybacks":7.00,"UiScalePercent":1e2,"PlaybackSpeed":-0,"WindowWidth":900.0,"FutureA":7.00,"FutureB":1e2,"FutureC":-0,"FutureD":1.0,"FutureNested":[1.00,-0.0]}"#,
        )
        .unwrap();
        let ours = load_settings_from(&path);
        assert_eq!(ours.number_of_playbacks, 7);
        assert_eq!(ours.ui_scale_percent, 100);
        assert_eq!(ours.playback_speed, 0);
        assert_eq!(ours.window_width, 900);
        save_settings_to(&path, &ours).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        // (`1e2` alone respells to `1e+2`: the JSON parser
        // normalizes the exponent sign, once and stably.)
        for token in [
            r#""NumberOfPlaybacks":7.00"#,
            r#""UiScalePercent":1e+2"#,
            r#""PlaybackSpeed":-0"#,
            r#""WindowWidth":900.0"#,
            r#""FutureA":7.00"#,
            r#""FutureB":1e+2"#,
            r#""FutureC":-0"#,
            r#""FutureD":1.0"#,
            "[1.00,-0.0]",
        ] {
            assert!(text.contains(token), "{token} churned in {text}");
        }
        assert!(
            !bak_candidate(&path, 0).exists(),
            "value-preserving spellings earned a backup"
        );
        // A second load + save cycle is byte-stable.
        let ours = load_settings_from(&path);
        save_settings_to(&path, &ours).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
    }

    /// The mirror image: a known-key number that only LOOKS
    /// equal through `f64` (`7.000000000000000001` loads as 7)
    /// denotes a distinct value the heal destroys, so the
    /// original earns a `.bak` like any other clamped value
    /// instead of being judged value-preserving.
    #[test]
    fn precision_distinct_known_number_is_backed_up_before_heal() {
        let path = temp_file("merge-precision-distinct");
        fs::write(&path, br#"{"NumberOfPlaybacks":7.000000000000000001}"#).unwrap();
        let ours = load_settings_from(&path);
        assert_eq!(ours.number_of_playbacks, 7);
        save_settings_to(&path, &ours).unwrap();
        let bak = fs::read_to_string(bak_candidate(&path, 0))
            .expect("precision-distinct original was not backed up");
        assert!(bak.contains("7.000000000000000001"), "{bak}");
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains(r#""NumberOfPlaybacks":7"#), "{text}");
    }

    /// Respelled is not rewritten: a foreign writer changing
    /// only a garbage value's spelling (`1000` -> `1e3`, same
    /// value) between load and save must not block the heal,
    /// and a payload carrying a value in a respelled-but-equal
    /// numeric form has not lost it (no spurious `.bak`).
    #[test]
    fn numeric_respelling_is_not_a_value_change() {
        let path = temp_file("merge-numeric-respelling");
        fs::write(&path, br#"{"PlaybackSpeed":1000}"#).unwrap();
        let mut ours = load_settings_from(&path);
        assert_eq!(ours.playback_speed, 9);
        fs::write(&path, br#"{"PlaybackSpeed":1e3}"#).unwrap();
        ours.pause_on_mouse = true;
        save_settings_to(&path, &ours).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains(r#""PlaybackSpeed":9"#), "{text}");

        assert!(!settings_payload_would_lose(
            r#"{"Email":"a@example.com","Code":"X","PlaybackSpeed":1.000e3}"#,
            r#"{"Email":"a@example.com","Code":"X","PlaybackSpeed":1000}"#,
        ));
        assert!(!license_payload_would_lose(
            r#"{"Email":"a@example.com","Code":"X","Future":{"Counter":1.00}}"#,
            r#"{"Email":"a@example.com","Code":"X","Future":{"Counter":1.0}}"#,
        ));
    }

    /// W4-H1: when THIS process changes a key, our value wins even if
    /// the file holds a different (foreign) value — per-key
    /// last-writer-wins.
    #[test]
    fn save_overwrites_only_changed_keys() {
        let path = temp_file("merge-changed");
        fs::write(&path, br#"{"PlaybackSpeed":5,"NumberOfPlaybacks":1}"#).unwrap();
        let mut ours = load_settings_from(&path);
        // Foreign process bumps NumberOfPlaybacks after our load.
        fs::write(&path, br#"{"PlaybackSpeed":5,"NumberOfPlaybacks":3}"#).unwrap();
        // We change PlaybackSpeed only.
        ours.playback_speed = 7;
        save_settings_to(&path, &ours).unwrap();
        let doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(doc["PlaybackSpeed"], serde_json::json!(7));
        assert_eq!(doc["NumberOfPlaybacks"], serde_json::json!(3));
    }

    /// W4-H1: unsetting a `Window*` geometry field (back to the `-1`
    /// sentinel) removes the key from the document — the JSON encoding
    /// of "not stored" — while a foreign Window value written after our
    /// load for an UNCHANGED field is preserved.
    #[test]
    fn save_removes_unset_window_keys_only_when_changed() {
        let path = temp_file("merge-window");
        fs::write(&path, br#"{"WindowTop":100,"WindowLeft":50}"#).unwrap();
        let mut ours = load_settings_from(&path);
        assert_eq!(ours.window_top, 100);

        // We unset WindowTop; foreign process sets WindowWidth.
        ours.window_top = -1;
        fs::write(
            &path,
            br#"{"WindowTop":100,"WindowLeft":50,"WindowWidth":640}"#,
        )
        .unwrap();
        save_settings_to(&path, &ours).unwrap();

        let text = fs::read_to_string(&path).unwrap();
        let doc: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert!(doc.get("WindowTop").is_none(), "{text}");
        // WindowLeft unchanged by us -> foreign file value kept (50 ==
        // what we loaded anyway; WindowWidth we never touched survives).
        assert_eq!(doc["WindowLeft"], serde_json::json!(50));
        assert_eq!(doc["WindowWidth"], serde_json::json!(640));
    }

    /// W4-H1: a save with NO prior load in this process writes the full
    /// settings document (minus unset Window keys) — the pre-merge
    /// coverage — while still preserving foreign keys on disk.
    #[test]
    fn save_without_prior_load_writes_full_document() {
        let path = temp_file("merge-noload");
        fs::write(&path, br#"{"PlaybackSpeed":2,"Email":"a@b.c"}"#).unwrap();
        let mut s = Settings::default();
        s.playback_speed = 8;
        save_settings_to(&path, &s).unwrap();
        let doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        // All known keys present (default PlaybackSpeed overridden)...
        assert_eq!(doc["PlaybackSpeed"], serde_json::json!(8));
        assert_eq!(doc["NumberOfPlaybacks"], serde_json::json!(1));
        assert_eq!(doc["StandartToolbar"], serde_json::json!(true));
        // ...foreign key preserved, unset Window keys absent.
        assert_eq!(doc["Email"], serde_json::json!("a@b.c"));
        assert!(doc.get("WindowTop").is_none());
    }

    /// W4-H1: save -> revert -> save writes the reverted value — the
    /// post-save snapshot must reflect OUR serialization so the second
    /// diff sees the revert as a change.
    #[test]
    fn save_revert_save_writes_reverted_value() {
        let path = temp_file("merge-revert");
        fs::write(&path, br#"{"PlaybackSpeed":5}"#).unwrap();
        let mut s = load_settings_from(&path);
        s.playback_speed = 9;
        save_settings_to(&path, &s).unwrap();
        s.playback_speed = 5; // back to the loaded value
        save_settings_to(&path, &s).unwrap();
        let doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(doc["PlaybackSpeed"], serde_json::json!(5));
    }

    /// U3 (audit pivot 2026-12-13): first run — `settings.json` does
    /// not exist when this process loads, the launcher creates it with
    /// its own edits, then this process saves a stale in-memory copy.
    /// The per-key merge must still find the load snapshot: the
    /// snapshot key used to be the raw path while the file was absent
    /// and the canonicalized path once it existed, so the lookup
    /// missed and the save fell back to a whole-document overwrite,
    /// silently reverting the launcher's `AbortPlayKey`/`HidePlayWnd`.
    /// A symlinked config dir reproduces the raw-vs-canonical split
    /// on unix (on Windows `canonicalize` always adds the `\\?\`
    /// prefix, so the split happens for every first-run load there).
    #[cfg(unix)]
    #[test]
    fn save_after_foreign_create_preserves_foreign_keys_first_run() {
        let real = temp_file("merge-first-run").parent().unwrap().to_path_buf();
        let link = real.with_file_name(format!(
            "{}-link",
            real.file_name().unwrap().to_string_lossy()
        ));
        let _ = fs::remove_file(&link);
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let path = link.join("data.json");
        assert!(!path.exists());

        // Recorder first run: load defaults, snapshot recorded.
        let mut ours = load_settings_from(&path);
        assert_eq!(ours.abort_play_key, Settings::default().abort_play_key);

        // Launcher creates the file with its trio edits.
        fs::write(&path, br#"{"AbortPlayKey":999,"HidePlayWnd":true}"#).unwrap();

        // Recorder changes ONE unrelated key and saves its stale copy
        // (Settings OK / window-geometry close both take this path).
        ours.pause_on_mouse = true;
        save_settings_to(&path, &ours).unwrap();

        let doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(doc["PauseOnMouse"], serde_json::json!(true));
        assert_eq!(doc["AbortPlayKey"], serde_json::json!(999));
        assert_eq!(doc["HidePlayWnd"], serde_json::json!(true));
        let _ = fs::remove_file(&link);
    }

    /// Deleting `settings.json` (or individual keys) while the app is
    /// running is how a user resets settings to defaults. The per-key
    /// merge must respect that deletion: an unrelated save (toolbar
    /// toggle, window geometry on close) writes only the keys this
    /// process changed, never resurrecting the stale in-memory values
    /// for keys that are simply absent from the file now.
    #[test]
    fn save_does_not_resurrect_externally_deleted_settings() {
        let path = temp_file("merge-deleted");
        fs::write(&path, br#"{"PlaybackSpeed":9,"WindowTop":100}"#).unwrap();
        let mut ours = load_settings_from(&path);
        assert_eq!(ours.playback_speed, 9);

        // User deletes the whole store to reset, then this process
        // saves one unrelated change.
        fs::remove_file(&path).unwrap();
        ours.pause_on_mouse = true;
        save_settings_to(&path, &ours).unwrap();

        let doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(doc["PauseOnMouse"], serde_json::json!(true));
        assert!(doc.get("PlaybackSpeed").is_none(), "{doc}");
        assert!(doc.get("WindowTop").is_none(), "{doc}");
        // Reload sees the reset: default speed, unset geometry.
        let reloaded = load_settings_from(&path);
        assert_eq!(reloaded.playback_speed, Settings::default().playback_speed);
        assert_eq!(reloaded.window_top, -1);
        assert!(reloaded.pause_on_mouse);

        // Same for a single key deleted from an otherwise intact file.
        fs::write(&path, br#"{"PlaybackSpeed":9,"PauseOnMouse":true}"#).unwrap();
        let mut ours = load_settings_from(&path);
        fs::write(&path, br#"{"PauseOnMouse":true}"#).unwrap();
        ours.hide_play_wnd = true;
        save_settings_to(&path, &ours).unwrap();
        let doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(doc["HidePlayWnd"], serde_json::json!(true));
        assert!(doc.get("PlaybackSpeed").is_none(), "{doc}");
    }

    #[test]
    fn license_record_round_trip() {
        let path = temp_file("license");
        assert_eq!(load_license_from(&path), LicenseRecord::default());
        let rec = LicenseRecord {
            email: "jane@example.com".to_string(),
            code: "QUJD-REVGRw==".to_string(),
        };
        save_license_to(&path, &rec).unwrap();
        // JSON keys mirror the specified registry value names.
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"Email\":\"jane@example.com\""));
        assert!(text.contains("\"Code\":\"QUJD-REVGRw==\""));
        assert_eq!(load_license_from(&path), rec);
        // Corrupt -> empty.
        fs::write(&path, b"garbage").unwrap();
        assert_eq!(load_license_from(&path), LicenseRecord::default());
    }

    /// w10-settings-lenient-siblings-ftx: a wrong-typed field drops only
    /// THAT field — the sibling field still loads (previously the whole
    /// document fell back to default).
    #[test]
    fn license_record_lenient_per_field() {
        let path = temp_file("license-lenient");
        fs::write(
            &path,
            br#"{"Email":"jane@example.com","Code":12345,"Extra":"ignored"}"#,
        )
        .unwrap();
        let rec = load_license_from(&path);
        assert_eq!(rec.email, "jane@example.com");
        assert_eq!(rec.code, "");
        // Non-object top level -> pure defaults, same as corrupt.
        fs::write(&path, br#"["Email"]"#).unwrap();
        assert_eq!(load_license_from(&path), LicenseRecord::default());
    }

    #[test]
    fn license_case_variant_keys_load_and_foreign_keys_survive_save() {
        // The store mirrors a registry key (value names look up
        // case-insensitively), so a hand-edited `email`/`CODE`
        // spelling must load as that credential instead of being
        // silently ignored as a foreign key — and genuinely
        // unknown/future keys must survive a save verbatim, not
        // only in the `.bak`. The variant spelling itself heals
        // to the canonical key on save, with the original
        // document `.bak`-preserved like other lossy spellings.
        let path = temp_file("license-case-variant");
        let original = br#"{"email":"jane@example.com","CODE":"XYZ","FutureKey":{"nested":[1,true]},"FutureNum":7}"#;
        fs::write(&path, original).unwrap();
        let loaded = load_license_from(&path);
        assert_eq!(loaded.email, "jane@example.com");
        assert_eq!(loaded.code, "XYZ");
        save_license_to(&path, &loaded).unwrap();
        assert_eq!(
            fs::read(path.with_file_name("data.json.bak")).unwrap(),
            original
        );
        let doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(doc["Email"], serde_json::json!("jane@example.com"));
        assert_eq!(doc["Code"], serde_json::json!("XYZ"));
        assert!(doc.get("email").is_none(), "{doc}");
        assert!(doc.get("CODE").is_none(), "{doc}");
        assert_eq!(doc["FutureKey"], serde_json::json!({"nested": [1, true]}));
        assert_eq!(doc["FutureNum"], serde_json::json!(7));

        // An exact canonical key is authoritative over a variant
        // shadow in the same document, even when the exact value
        // is wrong-typed: the shadow never supplies a credential
        // the canonical key did not, and a wrong-typed variant
        // is dropped per-field, never coerced into a credential.
        let path = temp_file("license-case-variant-shadowed");
        fs::write(
            &path,
            br#"{"Email":"exact@example.com","email":"shadow@example.com","Code":"XYZ"}"#,
        )
        .unwrap();
        assert_eq!(load_license_from(&path).email, "exact@example.com");
        fs::write(
            &path,
            br#"{"Email":123,"email":"shadow@example.com","Code":"XYZ"}"#,
        )
        .unwrap();
        let loaded = load_license_from(&path);
        assert_eq!(loaded.email, "");
        assert_eq!(loaded.code, "XYZ");
        fs::write(&path, br#"{"email":123,"Code":"XYZ"}"#).unwrap();
        let loaded = load_license_from(&path);
        assert_eq!(loaded.email, "");
        assert_eq!(loaded.code, "XYZ");

        // Foreign keys added after load survive a register-style
        // save of a new credential pair and a clear, verbatim;
        // a clean canonical-plus-foreign document needs no
        // `.bak` at all now that the save preserves the foreign
        // keys itself. Non-case aliases stay foreign: they are
        // preserved, never read as credentials.
        let path = temp_file("license-foreign-preserved");
        fs::write(
            &path,
            br#"{"Email":"old@example.com","Code":"OLD","username":"not-a-credential"}"#,
        )
        .unwrap();
        let _loaded = load_license_from(&path);
        fs::write(
            &path,
            br#"{"Email":"old@example.com","Code":"OLD","username":"not-a-credential","FutureKey":"keep"}"#,
        )
        .unwrap();
        save_license_to(
            &path,
            &LicenseRecord {
                email: "new@example.com".to_string(),
                code: "NEW".to_string(),
            },
        )
        .unwrap();
        assert!(!path.with_file_name("data.json.bak").exists());
        let doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(doc["Email"], serde_json::json!("new@example.com"));
        assert_eq!(doc["Code"], serde_json::json!("NEW"));
        assert_eq!(doc["FutureKey"], serde_json::json!("keep"));
        assert_eq!(doc["username"], serde_json::json!("not-a-credential"));
        save_license_to(&path, &LicenseRecord::default()).unwrap();
        let doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(doc["Email"], serde_json::json!(""));
        assert_eq!(doc["Code"], serde_json::json!(""));
        assert_eq!(doc["FutureKey"], serde_json::json!("keep"));
        assert!(!path.with_file_name("data.json.bak").exists());

        // A torn (partial) document still salvages its intact
        // fields on load, and the save that heals it keeps the
        // salvaged foreign key while `.bak`-preserving the torn
        // original.
        let path = temp_file("license-partial-foreign");
        let original = br#"{"Email":"a@b.c","Code":"XYZ","FutureKey":1"#;
        fs::write(&path, original).unwrap();
        let loaded = load_license_from(&path);
        assert_eq!(loaded.email, "a@b.c");
        save_license_to(&path, &loaded).unwrap();
        assert_eq!(
            fs::read(path.with_file_name("data.json.bak")).unwrap(),
            original
        );
        let doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(doc["FutureKey"], serde_json::json!(1));
    }

    #[test]
    fn license_settings_spelled_foreign_keys_do_not_misjudge_writer_check() {
        // Foreign keys that happen to spell several settings
        // keys (exact and case-variant) are still foreign to
        // the license store: the save preserves them verbatim,
        // so their settings-garbage values must not make the
        // writer's race check demand a `.bak` (and refuse the
        // register/clear outright when every slot is blocked)
        // for content nothing would lose. The renamed
        // `data.json` path is the case filename identity cannot
        // settle; the save itself knows which store it is.
        let path = temp_file("license-settings-foreign");
        fs::write(
            &path,
            br#"{"Email":"old@example.com","Code":"OLD","PlaybackSpeed":"fast","NumberOfPlaybacks":"many","PauseOnMouse":"yes","HidePlayWnd":{"nested":true},"uiscalpercent":"wide"}"#,
        )
        .unwrap();
        block_bak_slots(&path, 0..MAX_BAK_SLOTS);
        save_license_to(
            &path,
            &LicenseRecord {
                email: "new@example.com".to_string(),
                code: "NEW".to_string(),
            },
        )
        .unwrap();
        let doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(doc["Email"], serde_json::json!("new@example.com"));
        assert_eq!(doc["Code"], serde_json::json!("NEW"));
        assert_eq!(doc["PlaybackSpeed"], serde_json::json!("fast"));
        assert_eq!(doc["NumberOfPlaybacks"], serde_json::json!("many"));
        assert_eq!(doc["PauseOnMouse"], serde_json::json!("yes"));
        assert_eq!(doc["HidePlayWnd"], serde_json::json!({"nested": true}));
        assert_eq!(doc["uiscalpercent"], serde_json::json!("wide"));
        // A clear under the same blocked slots likewise loses
        // nothing foreign and must not be refused.
        save_license_to(&path, &LicenseRecord::default()).unwrap();
        assert_eq!(load_license_from(&path), LicenseRecord::default());
        let doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(doc["PlaybackSpeed"], serde_json::json!("fast"));
        assert_eq!(doc["uiscalpercent"], serde_json::json!("wide"));
    }

    #[test]
    fn license_writer_race_check_judges_foreign_keys_by_identity() {
        // The other direction: the merged payload (pair plus
        // well-typed settings-spelled foreign keys verbatim)
        // must not be judged as a settings document when the
        // file changed between the merge read and the writer
        // check. A foreign key added in that window, a
        // case-variant credential spelling, or a wrong-typed
        // credential is content the payload does not carry:
        // preserve-or-refuse, never silently overwrite it
        // because the settings predicate saw nothing lossy.
        // (An exact string pair changed in the window is the
        // register/clear unit overwrite by design and is not
        // in this table.)
        let payload = "{\"Email\":\"new@example.com\",\"Code\":\"NEW\",\
            \"PlaybackSpeed\":5,\"NumberOfPlaybacks\":7,\
            \"PauseOnMouse\":false,\"HidePlayWnd\":false}";
        for (tag, raced) in [
            (
                "license-settings-foreign-race-added",
                br#"{"Email":"old@example.com","Code":"OLD","PlaybackSpeed":5,"NumberOfPlaybacks":7,"PauseOnMouse":false,"HidePlayWnd":false,"FutureKey":"keep"}"#.as_slice(),
            ),
            (
                "license-settings-foreign-race-variant",
                br#"{"Email":"old@example.com","Code":"OLD","PlaybackSpeed":5,"NumberOfPlaybacks":7,"PauseOnMouse":false,"HidePlayWnd":false,"email":"raced@example.com"}"#.as_slice(),
            ),
            (
                "license-settings-foreign-race-wrong-typed",
                br#"{"Email":"old@example.com","Code":123,"PlaybackSpeed":5,"NumberOfPlaybacks":7,"PauseOnMouse":false,"HidePlayWnd":false}"#.as_slice(),
            ),
            (
                "license-settings-foreign-race-changed",
                br#"{"Email":"old@example.com","Code":"OLD","PlaybackSpeed":9,"NumberOfPlaybacks":7,"PauseOnMouse":false,"HidePlayWnd":false}"#.as_slice(),
            ),
        ] {
            let path = temp_file(tag);
            fs::write(&path, raced).unwrap();
            block_bak_slots(&path, 0..MAX_BAK_SLOTS);
            let err = preserve_existing_store_before_overwrite(
                &path,
                &path,
                payload,
                Some(WriterStoreContext::License),
            )
            .unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{tag}");
            assert_eq!(fs::read(&path).unwrap(), raced, "{tag}: original destroyed");
        }
    }

    #[test]
    fn recent_files_swap_to_front_quirk() {
        let mut files = vec![
            "a".into(),
            "b".into(),
            "c".into(),
            "d".into(),
            "e".into(),
        ];
        // Present at idx>0: swap slots 0 and idx — not a true move-to-front.
        add_recent_file(&mut files, Path::new("d"));
        assert_eq!(files, recent_paths(&["d", "b", "c", "a", "e"]));
        // Already first: no-op.
        add_recent_file(&mut files, Path::new("d"));
        assert_eq!(files[0].as_path(), Path::new("d"));
        // Full list + new path: last entry ("e") dropped, insert at 0.
        add_recent_file(&mut files, Path::new("new"));
        assert_eq!(files, recent_paths(&["new", "d", "b", "c", "a"]));
        // Not full + new path: appended at END.
        let mut short = recent_paths(&["x", "y"]);
        add_recent_file(&mut short, Path::new("z"));
        assert_eq!(short, recent_paths(&["x", "y", "z"]));
    }

    #[test]
    fn recent_files_round_trip_and_corrupt() {
        let path = temp_file("recent");
        assert!(load_recent_files_from(&path).is_empty());
        let files = recent_paths(&["/a.mcr", "/b.mcr"]);
        save_recent_files_to(&path, &files).unwrap();
        assert_eq!(load_recent_files_from(&path), files);
        // Corrupt -> empty.
        let mut f = fs::File::create(&path).unwrap();
        f.write_all(b"garbage").unwrap();
        assert!(load_recent_files_from(&path).is_empty());
        // Over-cap lists are truncated to 5.
        let many: Vec<PathBuf> = (0..8).map(|i| PathBuf::from(format!("f{i}"))).collect();
        save_recent_files_to(&path, &many).unwrap();
        assert_eq!(load_recent_files_from(&path).len(), MAX_RECENT_FILES);
    }

    /// A non-UTF-8 macro path (legal on Unix) records, persists
    /// and reloads verbatim — never as its U+FFFD-mangled
    /// namesake, and never silently skipped. UTF-8 entries keep
    /// the historical plain-string JSON form; the non-UTF-8 one
    /// uses the platform-tagged unit array (the launcher
    /// store's encoding). A foreign platform tag does not
    /// decode here and counts as lossy, so a save preserves
    /// the original instead of destroying it.
    #[cfg(unix)]
    #[test]
    fn recent_files_non_utf8_path_round_trips_verbatim() {
        use std::os::unix::ffi::OsStringExt;
        let store = temp_file("recent-nonutf8");
        let dir = store.parent().unwrap().to_path_buf();
        let bad = dir.join(std::ffi::OsString::from_vec(b"bad-\xff-name.mcr".to_vec()));
        let mangled = dir.join("bad-\u{fffd}-name.mcr");
        fs::write(&bad, "DELAY : 5\n").unwrap();
        fs::write(&mangled, "DELAY : 9\n").unwrap();

        let mut files = Vec::new();
        add_recent_file(&mut files, &bad);
        add_recent_file(&mut files, Path::new("/plain.mcr"));
        assert_eq!(files, vec![bad.clone(), PathBuf::from("/plain.mcr")]);
        save_recent_files_to(&store, &files).unwrap();

        // On disk: plain string for the UTF-8 entry, tagged
        // unit array for the non-UTF-8 one, no U+FFFD anywhere.
        let raw = fs::read_to_string(&store).unwrap();
        assert!(raw.contains("\"/plain.mcr\""), "raw store: {raw}");
        assert!(raw.contains("{\"unix\":["), "raw store: {raw}");
        assert!(!raw.contains('\u{fffd}'), "raw store: {raw}");

        // Reload names the verbatim file, not the namesake.
        assert_eq!(load_recent_files_from(&store), files);

        // A foreign tag is undecodable here: dropped on load,
        // and lossy so the next save `.bak`-preserves it.
        fs::write(&store, r#"[{"windows":[47,97]},"/b.mcr"]"#).unwrap();
        assert_eq!(load_recent_files_from(&store), recent_paths(&["/b.mcr"]));
        assert!(recent_document_is_lossy(
            r#"[{"windows":[47,97]},"/b.mcr"]"#
        ));
        // This platform's tag with garbage units is likewise
        // undecodable/lossy, never a mangled entry.
        assert!(recent_document_is_lossy(r#"[{"unix":[47,999]}]"#));
        assert!(recent_document_is_lossy(r#"[{"unix":"/a.mcr"}]"#));
    }

    /// w10-settings-lenient-siblings-ftx: one undecodable element
    /// must not drop the whole list — decodable elements survive,
    /// the rest are filtered out per element.
    #[test]
    fn recent_files_lenient_per_element() {
        let path = temp_file("recent-lenient");
        fs::write(&path, br#"["/a.mcr", 42, null, "/b.mcr", {"x":1}, ""]"#).unwrap();
        // `42`/`null`/`{...}` dropped per element; `""` dropped by the
        // C# IsNullOrEmpty skip; strings keep order.
        assert_eq!(
            load_recent_files_from(&path),
            recent_paths(&["/a.mcr", "/b.mcr"])
        );
        // Non-array top level -> empty (same as before).
        fs::write(&path, br#"{"not":"an array"}"#).unwrap();
        assert!(load_recent_files_from(&path).is_empty());
    }

    #[test]
    fn window_size_extremes_reset_to_unset_on_load() {
        // Hand-edited/corrupt WindowWidth/Height pass raw into
        // `apply_startup_geometry`'s set_size today: 0/negative (other
        // than the -1 unset sentinel) collapses the client to 1px,
        // and i32::MAX asks the WM/renderer for a gigantic surface.
        // Same sanitize class as PlaybackSpeed 1000: unusable sizes
        // reset to the -1 unset sentinel (900x700 default at apply),
        // plausible sizes pass through untouched.
        let path = temp_file("win-size-extremes");
        fs::write(&path, br#"{"WindowWidth":0,"WindowHeight":-5}"#).unwrap();
        let loaded = load_settings_from(&path);
        assert_eq!(loaded.window_width, -1);
        assert_eq!(loaded.window_height, -1);

        let path = temp_file("win-size-huge");
        fs::write(
            &path,
            br#"{"WindowWidth":2147483647,"WindowHeight":100000}"#,
        )
        .unwrap();
        let loaded = load_settings_from(&path);
        assert_eq!(loaded.window_width, -1);
        assert_eq!(loaded.window_height, -1);

        // Plausible stored sizes (incl. a wide multi-monitor span and
        // the -1 unset sentinel itself) are untouched.
        let path = temp_file("win-size-ok");
        fs::write(&path, br#"{"WindowWidth":7680,"WindowHeight":700}"#).unwrap();
        let loaded = load_settings_from(&path);
        assert_eq!(loaded.window_width, 7680);
        assert_eq!(loaded.window_height, 700);
    }

    #[test]
    fn garbage_values_heal_on_next_save() {
        // Load sanitizes hand-edited garbage in memory (WindowWidth 0
        // -> unset, PlaybackSpeed 1000 -> 9, UiScalePercent 10000 ->
        // 300, wrong-typed NumberOfPlaybacks -> default), but the
        // per-key merge used to keep the file's raw garbage verbatim
        // forever: the sanitized value equals the load snapshot, so
        // no save ever rewrote the key. The garbage key must heal on
        // the next save — while foreign keys stay untouched and an
        // in-range PlaybackSpeed 0 (the clamp's deliberate floor)
        // round-trips as 0.
        let path = temp_file("garbage-heal");
        fs::write(
            &path,
            br#"{"WindowWidth":0,"PlaybackSpeed":1000,"UiScalePercent":10000,"NumberOfPlaybacks":"many","FutureKey":"keep"}"#,
        )
        .unwrap();
        let mut ours = load_settings_from(&path);
        assert_eq!(ours.window_width, -1);
        assert_eq!(ours.playback_speed, 9);
        assert_eq!(ours.ui_scale_percent, 300);
        assert_eq!(ours.number_of_playbacks, 1);

        ours.pause_on_mouse = true;
        save_settings_to(&path, &ours).unwrap();
        let doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert!(doc.get("WindowWidth").is_none(), "{doc}");
        assert_eq!(doc["PlaybackSpeed"], serde_json::json!(9));
        assert_eq!(doc["UiScalePercent"], serde_json::json!(300));
        assert_eq!(doc["NumberOfPlaybacks"], serde_json::json!(1));
        assert_eq!(doc["FutureKey"], serde_json::json!("keep"));
        assert_eq!(doc["PauseOnMouse"], serde_json::json!(true));

        // UiScalePercent below the floor clamps up on load too, and
        // PlaybackSpeed 0 is in range: neither is rewritten away.
        fs::write(&path, br#"{"UiScalePercent":-5,"PlaybackSpeed":0}"#).unwrap();
        let mut ours = load_settings_from(&path);
        assert_eq!(ours.ui_scale_percent, 50);
        assert_eq!(ours.playback_speed, 0);
        ours.pause_on_mouse = true;
        save_settings_to(&path, &ours).unwrap();
        let doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(doc["UiScalePercent"], serde_json::json!(50));
        assert_eq!(doc["PlaybackSpeed"], serde_json::json!(0));
    }

    #[test]
    fn padded_known_keys_load_heal_and_ambiguous_stay_foreign() {
        // A hand-edited key with surrounding whitespace
        // (`" EnableKeyboardRecording "`) was treated as foreign:
        // the value silently defaulted (keyboard recording back
        // ON) and the padded spelling rode along forever. One
        // unambiguous padded spelling of a known key — no exact
        // key, no case-variant, no second padded spelling — now
        // loads as that key and heals to the canonical spelling
        // on save; a value-preserving heal needs no `.bak`, a
        // clamped one keeps it. Ambiguous padded spellings stay
        // foreign verbatim: never guessed, never dropped.
        let path = temp_file("padded-keys");
        fs::write(
            &path,
            br#"{" EnableKeyboardRecording ":false,"PlaybackSpeed ":9," WindowTop":-1,"FutureKey":"keep"}"#,
        )
        .unwrap();
        let loaded = load_settings_from(&path);
        assert!(!loaded.enable_keyboard_recording);
        assert_eq!(loaded.playback_speed, 9);
        assert_eq!(loaded.window_top, 0);
        save_settings_to(&path, &loaded).unwrap();
        assert!(
            !path.with_file_name("data.json.bak").exists(),
            "value-preserving padded heal needs no backup"
        );
        let doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(doc["EnableKeyboardRecording"], serde_json::json!(false));
        assert_eq!(doc["PlaybackSpeed"], serde_json::json!(9));
        assert_eq!(doc["WindowTop"], serde_json::json!(0));
        assert!(doc.get(" EnableKeyboardRecording ").is_none(), "{doc}");
        assert!(doc.get("PlaybackSpeed ").is_none(), "{doc}");
        assert_eq!(doc["FutureKey"], serde_json::json!("keep"));

        // A padded value load must clamp is lossy like its exact
        // spelling: the original is `.bak`-preserved.
        let path = temp_file("padded-keys-clamped");
        let original = br#"{" PlaybackSpeed ":1000}"#;
        fs::write(&path, original).unwrap();
        let loaded = load_settings_from(&path);
        assert_eq!(loaded.playback_speed, 9);
        save_settings_to(&path, &loaded).unwrap();
        assert_eq!(
            fs::read(path.with_file_name("data.json.bak")).unwrap(),
            original
        );

        // Exact key present: the padded spelling is ambiguous
        // shadow, stays foreign verbatim, exact value wins.
        let path = temp_file("padded-keys-exact-shadow");
        fs::write(&path, br#"{"PlaybackSpeed":3," PlaybackSpeed ":9}"#).unwrap();
        let loaded = load_settings_from(&path);
        assert_eq!(loaded.playback_speed, 3);
        save_settings_to(&path, &loaded).unwrap();
        let doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(doc["PlaybackSpeed"], serde_json::json!(3));
        assert_eq!(doc[" PlaybackSpeed "], serde_json::json!(9), "{doc}");
        assert!(!path.with_file_name("data.json.bak").exists());

        // Two padded spellings conflict: neither is guessed,
        // both stay verbatim, the field defaults.
        let path = temp_file("padded-keys-conflict");
        fs::write(
            &path,
            br#"{" NumberOfPlaybacks":7,"NumberOfPlaybacks ":42}"#,
        )
        .unwrap();
        let loaded = load_settings_from(&path);
        assert_eq!(loaded.number_of_playbacks, 1);
        save_settings_to(&path, &loaded).unwrap();
        let doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(doc[" NumberOfPlaybacks"], serde_json::json!(7), "{doc}");
        assert_eq!(doc["NumberOfPlaybacks "], serde_json::json!(42), "{doc}");

        // A case-variant claim also makes the padded spelling
        // ambiguous: the variant loads as before, the padded
        // spelling stays foreign.
        let path = temp_file("padded-keys-case-claim");
        fs::write(&path, br#"{"playbackspeed":9," PlaybackSpeed ":3}"#).unwrap();
        let loaded = load_settings_from(&path);
        assert_eq!(loaded.playback_speed, 9);
        save_settings_to(&path, &loaded).unwrap();
        let doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(doc["PlaybackSpeed"], serde_json::json!(9));
        assert_eq!(doc[" PlaybackSpeed "], serde_json::json!(3), "{doc}");

        // License pair: unambiguous padded spellings load and
        // heal with no `.bak`; an exact key makes the padded
        // spelling foreign verbatim.
        let path = temp_file("padded-license");
        fs::write(
            &path,
            br#"{" Email ":"jane@example.com","Code ":"XYZ","FutureKey":1}"#,
        )
        .unwrap();
        let loaded = load_license_from(&path);
        assert_eq!(loaded.email, "jane@example.com");
        assert_eq!(loaded.code, "XYZ");
        save_license_to(&path, &loaded).unwrap();
        assert!(!path.with_file_name("data.json.bak").exists());
        let doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(doc["Email"], serde_json::json!("jane@example.com"));
        assert!(doc.get(" Email ").is_none(), "{doc}");
        assert_eq!(doc["FutureKey"], serde_json::json!(1));

        let path = temp_file("padded-license-shadow");
        fs::write(
            &path,
            br#"{"Email":"exact@example.com"," Email ":"shadow@example.com","Code":"XYZ"}"#,
        )
        .unwrap();
        let loaded = load_license_from(&path);
        assert_eq!(loaded.email, "exact@example.com");
        save_license_to(&path, &loaded).unwrap();
        let doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            doc[" Email "],
            serde_json::json!("shadow@example.com"),
            "{doc}"
        );
        assert!(!path.with_file_name("data.json.bak").exists());

        // Sibling-store lossy predicates judge padded keys by
        // the same rule: value-preserving recognized spellings
        // are not lossy, clamped/wrong-typed ones are, and
        // ambiguous spellings (preserved verbatim) are not.
        assert!(!launcher_document_is_lossy(
            r#"{" Hotkeys ":[{"Key":88," Enabled ":false}]," StartLauncherMinimized ":false}"#
        ));
        assert!(launcher_document_is_lossy(
            r#"{"Hotkeys":[{"Key":88," Modifier ":"3000000000"}]}"#
        ));
        assert!(!launcher_document_is_lossy(
            r#"{"Hotkeys":[{"Key":88,"Enabled":false," Enabled ":true}]}"#
        ));
        assert!(!launcher_settings_document_is_lossy(
            r#"{" AutoStart ":true}"#
        ));
        assert!(launcher_settings_document_is_lossy(
            r#"{" AutoStart ":"yes-please"}"#
        ));
        assert!(!launcher_settings_document_is_lossy(
            r#"{"AutoStart":false," AutoStart ":true}"#
        ));
        assert!(!scheduled_document_is_lossy(
            r#"[{" File ":"/tmp/a.mcr"," Frequency ":"Weekly"," DayOfWeek ":3}]"#
        ));
        assert!(scheduled_document_is_lossy(
            r#"[{"File":"/tmp/a.mcr"," DayOfMonth ":3000000000}]"#
        ));
        assert!(!scheduled_document_is_lossy(
            r#"[{"File":"/tmp/a.mcr"," File ":"/tmp/b.mcr"}]"#
        ));
    }

    #[test]
    fn case_variant_known_keys_load_and_heal_to_canonical() {
        // The store mirrors a registry key (value names look up
        // case-insensitively) and some settings are hand-edit-only,
        // so a case-variant spelling of a known key must load as
        // that setting instead of being silently ignored as a
        // foreign key. The next save heals it to the canonical
        // spelling — the original document is `.bak`-preserved,
        // like other lossy spellings — and genuinely foreign keys
        // stay verbatim.
        let path = temp_file("case-variant-keys");
        let original =
            br#"{"playbackspeed":9,"UISCALEPERCENT":150,"windowtop":-1,"FutureKey":"keep"}"#;
        fs::write(&path, original).unwrap();
        let loaded = load_settings_from(&path);
        assert_eq!(loaded.playback_speed, 9);
        assert_eq!(loaded.ui_scale_percent, 150);
        // Stored -1 origin normalizes to the clamped 0, variant
        // spelling included.
        assert_eq!(loaded.window_top, 0);

        save_settings_to(&path, &loaded).unwrap();
        assert_eq!(
            fs::read(path.with_file_name("data.json.bak")).unwrap(),
            original
        );
        let doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(doc["PlaybackSpeed"], serde_json::json!(9));
        assert_eq!(doc["UiScalePercent"], serde_json::json!(150));
        assert_eq!(doc["WindowTop"], serde_json::json!(0));
        assert!(doc.get("playbackspeed").is_none(), "{doc}");
        assert!(doc.get("UISCALEPERCENT").is_none(), "{doc}");
        assert!(doc.get("windowtop").is_none(), "{doc}");
        assert_eq!(doc["FutureKey"], serde_json::json!("keep"));

        // An exact canonical key is authoritative over a variant
        // shadow in the same document; the shadow is removed on
        // save and the canonical value is untouched.
        let path = temp_file("case-variant-shadowed");
        fs::write(&path, br#"{"PlaybackSpeed":3,"playbackspeed":9}"#).unwrap();
        let loaded = load_settings_from(&path);
        assert_eq!(loaded.playback_speed, 3);
        save_settings_to(&path, &loaded).unwrap();
        let doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(doc["PlaybackSpeed"], serde_json::json!(3));
        assert!(doc.get("playbackspeed").is_none(), "{doc}");

        // A wrong-typed variant value falls back per-field like
        // the canonical spelling, without poisoning siblings.
        let path = temp_file("case-variant-wrong-type");
        fs::write(
            &path,
            br#"{"playbackspeed":"fast","NumberOfPlaybacks":7}"#,
        )
        .unwrap();
        let loaded = load_settings_from(&path);
        assert_eq!(loaded.playback_speed, 5);
        assert_eq!(loaded.number_of_playbacks, 7);
        save_settings_to(&path, &loaded).unwrap();
        let doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(doc["PlaybackSpeed"], serde_json::json!(5));
        assert!(doc.get("playbackspeed").is_none(), "{doc}");

        // A foreign edit of the variant spelling after load wins
        // over the heal, like other garbage values.
        let path = temp_file("case-variant-foreign-edit");
        fs::write(&path, br#"{"playbackspeed":9}"#).unwrap();
        let loaded = load_settings_from(&path);
        fs::write(&path, br#"{"playbackspeed":4}"#).unwrap();
        save_settings_to(&path, &loaded).unwrap();
        let doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(doc["playbackspeed"], serde_json::json!(4), "{doc}");
    }

    #[test]
    fn garbage_geometry_and_wrong_types_do_not_poison_other_settings() {
        // Remaining settings-minors matrix: extreme window origins,
        // float/string window sizes, string-for-number/bool fields
        // and a negative playback count in ONE document. Each bad
        // field falls back on its own; valid siblings and foreign
        // keys survive load AND the healing save. A huge positive
        // origin passes raw (only the apply-time getter knows the
        // working area it clamps against), but a negative origin
        // normalizes to 0 — the exact value that getter yields for
        // every stored `<0` — so the file heals instead of carrying
        // `-99999` forever.
        let path = temp_file("garbage-matrix");
        fs::write(
            &path,
            br#"{"WindowTop":2147483647,"WindowLeft":-99999,"WindowWidth":900.5,"WindowHeight":"700px","UiScalePercent":0,"PlaybackSpeed":"fast","SpyMode":"maybe","NumberOfPlaybacks":-5,"PauseOnMouse":true,"FutureKey":{"x":1}}"#,
        )
        .unwrap();
        let mut ours = load_settings_from(&path);
        assert_eq!(ours.window_top, i32::MAX);
        assert_eq!(ours.window_left, 0);
        assert_eq!(ours.window_width, -1);
        assert_eq!(ours.window_height, -1);
        assert_eq!(ours.ui_scale_percent, 50);
        assert_eq!(ours.playback_speed, 5);
        assert!(!ours.spy_mode);
        assert_eq!(ours.number_of_playbacks, 1);
        assert!(ours.pause_on_mouse);

        ours.block_input_on_playback = true;
        save_settings_to(&path, &ours).unwrap();
        let doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        // Wrong-typed sizes heal to absent (unset -> 900x700), the
        // negative count heals to 1 (never 0/infinite), foreign and
        // valid keys are preserved verbatim.
        assert!(doc.get("WindowWidth").is_none(), "{doc}");
        assert!(doc.get("WindowHeight").is_none(), "{doc}");
        assert_eq!(doc["NumberOfPlaybacks"], serde_json::json!(1));
        assert_eq!(doc["UiScalePercent"], serde_json::json!(50));
        assert_eq!(doc["PlaybackSpeed"], serde_json::json!(5));
        assert_eq!(doc["SpyMode"], serde_json::json!(false));
        assert_eq!(doc["PauseOnMouse"], serde_json::json!(true));
        assert_eq!(doc["BlockInputOnPlayback"], serde_json::json!(true));
        assert_eq!(doc["FutureKey"], serde_json::json!({"x": 1}));
        // The negative origin healed to the getter's 0; the huge
        // positive one is not garbage (its validity is
        // working-area-dependent) and stays verbatim.
        assert_eq!(doc["WindowLeft"], serde_json::json!(0));
        assert_eq!(doc["WindowTop"], serde_json::json!(i32::MAX));
    }

    #[test]
    fn ui_scale_percent_numeric_garbage_clamps_wrong_types_default() {
        // Any JSON number is a percent the hand-editor meant: float
        // and beyond-i32 values clamp/truncate into 50..=300 like
        // the in-i32 10000 -> 300 case, instead of dropping to the
        // 100 default. Wrong types keep the generic per-field
        // fallback (string-for-number drops, as pinned for
        // WindowHeight/"700" in the garbage matrix above), and the
        // healed integer is what the next save writes — except a
        // spelling denoting exactly the loaded value (`150.0`),
        // which is not garbage and keeps its spelling.
        for (raw, want) in [
            ("150.0", 150),
            ("150.9", 150),
            ("49.9", 50),
            ("3000000000", 300),
            ("-3000000000", 50),
            ("1e3", 300),
            ("\"150\"", 150),
            ("\"150.9\"", 150),
            ("\" 150 \"", 150),
            ("\"150%\"", 100),
            ("true", 100),
            ("null", 100),
        ] {
            let path = temp_file("ui-scale-garbage");
            fs::write(&path, format!("{{\"UiScalePercent\":{raw}}}")).unwrap();
            let mut ours = load_settings_from(&path);
            assert_eq!(ours.ui_scale_percent, want, "stored {raw}");
            ours.pause_on_mouse = true;
            save_settings_to(&path, &ours).unwrap();
            let text = fs::read_to_string(&path).unwrap();
            let doc: serde_json::Value = serde_json::from_str(&text).unwrap();
            assert!(
                json_values_equal(&doc["UiScalePercent"], &serde_json::json!(want)),
                "stored {raw}: {text}"
            );
            if raw == "150.0" {
                assert!(text.contains(r#""UiScalePercent":150.0"#), "{text}");
            }
        }
    }

    #[test]
    fn garbage_numeric_keys_never_written_on_save() {
        // Load sanitizes hand-edited garbage, but the save path used
        // to serialize in-memory values verbatim — so a degenerate
        // geometry write-back or an out-of-range draft field made
        // the APP mint `WindowWidth: 0` / `PlaybackSpeed: 1000`
        // keys that only the next load+save would heal. Saving must
        // clamp to the same representable ranges load enforces,
        // while deliberate edge values round-trip untouched:
        // PlaybackSpeed 0 is the slowest speed (not "off"),
        // NumberOfPlaybacks 0 is infinite, VK 0 is unbound, and a
        // -1 window origin/size is the unset sentinel (omitted).
        let path = temp_file("save-sanitizes");
        let garbage = Settings {
            window_width: 0,
            window_height: -5,
            window_left: -99_999,
            playback_speed: 1000,
            number_of_playbacks: -5,
            ui_scale_percent: 0,
            abort_play_key: 999_999,
            record_key_mod: HotkeyModifiers(999_999),
            ..Settings::default()
        };
        save_settings_to(&path, &garbage).unwrap();
        let doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert!(doc.get("WindowWidth").is_none(), "{doc}");
        assert!(doc.get("WindowHeight").is_none(), "{doc}");
        assert_eq!(doc["WindowLeft"], serde_json::json!(0));
        assert_eq!(doc["PlaybackSpeed"], serde_json::json!(9));
        // Negative playbacks reset to 1, never clamp to 0/infinite.
        assert_eq!(doc["NumberOfPlaybacks"], serde_json::json!(1));
        assert_eq!(doc["UiScalePercent"], serde_json::json!(50));
        assert_eq!(doc["AbortPlayKey"], serde_json::json!(0));
        assert_eq!(doc["RecordKeyMod"], serde_json::json!(999_999 & 0xF));
        // The caller's in-memory copy is not mutated by saving.
        assert_eq!(garbage.window_width, 0);
        assert_eq!(garbage.playback_speed, 1000);

        let deliberate = Settings {
            playback_speed: 0,
            number_of_playbacks: 0,
            abort_play_key: 0,
            ..Settings::default()
        };
        save_settings_to(&path, &deliberate).unwrap();
        let doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(doc["PlaybackSpeed"], serde_json::json!(0));
        assert_eq!(doc["NumberOfPlaybacks"], serde_json::json!(0));
        assert_eq!(doc["AbortPlayKey"], serde_json::json!(0));
        // Default -1 geometry stays omitted (unset), not written.
        for key in ["WindowTop", "WindowLeft", "WindowWidth", "WindowHeight"] {
            assert!(doc.get(key).is_none(), "{key} in {doc}");
        }
    }

    #[test]
    fn garbage_hotkey_vks_load_unbound_and_heal_on_save() {
        // A hand-edited VK outside the byte range a virtual-key code
        // can occupy (999999, negative, 256) can never register and
        // renders as a truncated chord ("Ctrl+"). Load must drop it
        // to unbound (0 = "(none)", registration skips it) instead
        // of carrying the garbage into the UI, and the garbage-heal
        // merge must rewrite it on the next save. In-range VKs —
        // including OEM codes like 0xE2 — pass through untouched.
        let path = temp_file("garbage-hotkey-vks");
        fs::write(
            &path,
            br#"{"AbortPlayKey":999999,"PausePlayKey":-1,"RecordKey":256,"StepByStepPlayKey":1000,"AbortRecKey":-999}"#,
        )
        .unwrap();
        let mut ours = load_settings_from(&path);
        assert_eq!(ours.abort_play_key, 0);
        assert_eq!(ours.pause_play_key, 0);
        assert_eq!(ours.record_key, 0);
        assert_eq!(ours.step_by_step_play_key, 0);
        assert_eq!(ours.abort_rec_key, 0);

        ours.pause_on_mouse = true;
        save_settings_to(&path, &ours).unwrap();
        let doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        for key in [
            "AbortPlayKey",
            "PausePlayKey",
            "RecordKey",
            "StepByStepPlayKey",
            "AbortRecKey",
        ] {
            assert_eq!(doc[key], serde_json::json!(0), "{key} in {doc}");
        }

        fs::write(&path, br#"{"AbortPlayKey":226,"RecordKey":0}"#).unwrap();
        let loaded = load_settings_from(&path);
        assert_eq!(loaded.abort_play_key, 226);
        assert_eq!(loaded.record_key, 0);
    }

    #[test]
    fn win_key_hotkey_vks_load_unbound_and_heal_on_save() {
        // A stored LWin/RWin VK (91/92, hand-edited or imported)
        // renders as "None" in the Settings capture control,
        // modifiers included, and capture can never produce it (a
        // bare Win/Super/Command press is the Win modifier), yet
        // it armed the Win key itself at runtime — an invisible
        // binding for every Settings action. Like out-of-range
        // garbage it must load (and save) as unbound, with the
        // healing save preserving the original store as `.bak`;
        // modifiers and representable VKs (incl. the Apps/Menu
        // key 93) survive per-field.
        let path = temp_file("win-key-hotkey-vks");
        let original = br#"{"AbortPlayKey":91,"AbortPlayKeyMod":2,"PausePlayKey":92,"RecordKey":91,"StepByStepPlayKey":92,"AbortRecKey":91,"PauseOnMouse":false}"#;
        fs::write(&path, original).unwrap();
        let mut ours = load_settings_from(&path);
        assert_eq!(ours.abort_play_key, 0);
        assert_eq!(ours.pause_play_key, 0);
        assert_eq!(ours.record_key, 0);
        assert_eq!(ours.step_by_step_play_key, 0);
        assert_eq!(ours.abort_rec_key, 0);
        assert_eq!(ours.abort_play_key_mod, HotkeyModifiers::CONTROL);

        ours.pause_on_mouse = true;
        save_settings_to(&path, &ours).unwrap();
        let doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        for key in [
            "AbortPlayKey",
            "PausePlayKey",
            "RecordKey",
            "StepByStepPlayKey",
            "AbortRecKey",
        ] {
            assert_eq!(doc[key], serde_json::json!(0), "{key} in {doc}");
        }
        assert_eq!(
            fs::read(path.with_file_name("data.json.bak")).unwrap(),
            original,
            "healing save preserves the original store"
        );

        // An in-memory 91/92 minted after load is likewise never
        // written back by a save.
        let minted = Settings {
            record_key: 92,
            step_by_step_play_key: 91,
            ..Settings::default()
        };
        let path2 = temp_file("win-key-hotkey-vks-minted");
        save_settings_to(&path2, &minted).unwrap();
        let doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path2).unwrap()).unwrap();
        assert_eq!(doc["RecordKey"], serde_json::json!(0));
        assert_eq!(doc["StepByStepPlayKey"], serde_json::json!(0));

        fs::write(&path, br#"{"AbortPlayKey":93,"RecordKey":226}"#).unwrap();
        let loaded = load_settings_from(&path);
        assert_eq!(loaded.abort_play_key, 93);
        assert_eq!(loaded.record_key, 226);
    }

    #[test]
    fn foreign_edit_after_load_wins_over_garbage_healing() {
        // Healing only replaces the exact garbage raw value seen at
        // load. If another process (or the user) rewrites or deletes
        // the key after our load, that newer state wins — same
        // per-key last-writer rule as every other merge case.
        let path = temp_file("garbage-heal-foreign");
        fs::write(&path, br#"{"PlaybackSpeed":1000,"WindowWidth":0}"#).unwrap();
        let mut ours = load_settings_from(&path);
        assert_eq!(ours.playback_speed, 9);
        fs::write(&path, br#"{"PlaybackSpeed":3}"#).unwrap();
        ours.pause_on_mouse = true;
        save_settings_to(&path, &ours).unwrap();
        let doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(doc["PlaybackSpeed"], serde_json::json!(3));
        assert!(doc.get("WindowWidth").is_none(), "{doc}");
        assert_eq!(doc["PauseOnMouse"], serde_json::json!(true));
    }

    #[test]
    fn settings_save_waits_for_concurrent_writer_lock() {
        // Recorder and launcher both write settings.json. The
        // read-merge-rename in save_settings_to is not atomic across
        // processes: two saves landing together let the last rename
        // win the WHOLE file, losing the other process's changed
        // keys (registry SetValue per key had no such race). A save
        // must wait while another writer holds the store lock.
        let path = temp_file("save-lock");
        save_settings_to(&path, &Settings::default()).unwrap();
        let lock = path.with_extension("json.lock");
        fs::write(&lock, "other-process").unwrap();

        let path2 = path.clone();
        let saver = std::thread::spawn(move || {
            let s = Settings {
                playback_speed: 9,
                ..Settings::default()
            };
            save_settings_to(&path2, &s)
        });
        std::thread::sleep(std::time::Duration::from_millis(400));
        assert!(
            !saver.is_finished(),
            "save completed while another writer held the lock"
        );
        // The other writer finishes: its changed key lands, then it
        // releases the lock. Our save must merge against THAT
        // document, not the one from before the wait.
        let mut doc = read_settings_document(&path);
        doc.insert("PauseOnMouse".into(), serde_json::json!(true));
        write_json_atomic(
            &path,
            &serde_json::to_string(&serde_json::Value::Object(doc)).unwrap(),
        )
        .unwrap();
        fs::remove_file(&lock).unwrap();
        saver.join().unwrap().unwrap();
        let loaded = load_settings_from(&path);
        assert_eq!(loaded.playback_speed, 9);
        assert!(loaded.pause_on_mouse, "concurrent writer's key was lost");
        assert!(!lock.exists(), "lock file must be cleaned up after save");
    }

    #[test]
    fn settings_save_does_not_hang_on_non_regular_lock_entry() {
        // A directory (or FIFO, or dangling symlink) sitting at the
        // lock path can never be a live writer — holders create a
        // regular file — so it must not block the save. The old
        // acquire loop waited for it to go stale, failed to remove
        // it, and retried without ever checking its deadline: once
        // stale, the save spun forever instead of proceeding
        // unlocked like every other lock failure.
        let path = temp_file("save-lock-non-regular");
        save_settings_to(&path, &Settings::default()).unwrap();
        let lock = path.with_extension("json.lock");
        fs::create_dir(&lock).unwrap();
        let started = std::time::Instant::now();
        let s = Settings {
            playback_speed: 9,
            ..Settings::default()
        };
        save_settings_to(&path, &s).unwrap();
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "save blocked on a non-regular lock entry for {:?}",
            started.elapsed()
        );
        assert_eq!(load_settings_from(&path).playback_speed, 9);
        assert!(lock.is_dir(), "the foreign lock entry must be left alone");
    }

    #[test]
    fn atomic_write_leaves_no_tmp_files() {
        let path = temp_file("atomic");
        save_settings_to(&path, &Settings::default()).unwrap();
        save_settings_to(&path, &Settings::default()).unwrap();
        // Unique per-writer tmp names are renamed away — no `.tmp*`
        // siblings may linger in the store dir.
        let leftovers = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
            .count();
        assert_eq!(leftovers, 0);
        // Target is still valid JSON after repeated saves.
        assert_eq!(
            load_settings_from(&path).playback_speed,
            Settings::default().playback_speed
        );
    }

    #[cfg(unix)]
    #[test]
    fn json_stores_are_owner_only_on_unix() {
        use std::os::unix::fs::PermissionsExt;
        let settings = temp_file("mode-settings");
        save_settings_to(&settings, &Settings::default()).unwrap();
        let license = temp_file("mode-license");
        save_license_to(&license, &LicenseRecord::default()).unwrap();
        for p in [settings, license] {
            let mode = fs::metadata(&p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{} mode {:o}", p.display(), mode);
        }
    }

    /// Owner-only must hold even when the previous store carried a
    /// POSIX ACL granting a named user read: the attribute copy
    /// onto the replacement tmp sets the ACL mask (the group mode
    /// bits) from the old file, so without re-applying the mode
    /// the new store lands 0640 with the named grant effective —
    /// credential bytes readable by that user despite the 0600
    /// tmp creation. The hard-link and rename-denied branches
    /// already tighten the mask to 0; the rename path must too.
    /// (User files keep their ACL grant across a save — see
    /// `atomic_writes_preserve_xattrs_and_acl`; only the private
    /// JSON stores are owner-only.)
    #[cfg(target_os = "linux")]
    #[test]
    fn json_store_save_revokes_acl_grant() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::PermissionsExt;
        let store = temp_file("mode-acl-store");
        fs::write(&store, "{}").unwrap();
        // POSIX ACL granting uid 1000 read, mask read, in the
        // kernel's system.posix_acl_access xattr encoding.
        let mut acl = 2u32.to_le_bytes().to_vec();
        for (tag, perm, id) in [
            (1u16, 6u16, u32::MAX),
            (2, 4, 1000),
            (4, 4, u32::MAX),
            (16, 4, u32::MAX),
            (32, 0, u32::MAX),
        ] {
            acl.extend(tag.to_le_bytes());
            acl.extend(perm.to_le_bytes());
            acl.extend(id.to_le_bytes());
        }
        let cpath = CString::new(store.as_os_str().as_bytes()).unwrap();
        let cname = CString::new("system.posix_acl_access").unwrap();
        let rc = unsafe {
            libc::setxattr(
                cpath.as_ptr(),
                cname.as_ptr(),
                acl.as_ptr() as *const libc::c_void,
                acl.len(),
                0,
            )
        };
        assert_eq!(rc, 0, "setxattr ACL: {}", io::Error::last_os_error());
        assert_eq!(
            fs::metadata(&store).unwrap().permissions().mode() & 0o777,
            0o640,
            "setup: ACL mask should show as group-read"
        );
        write_json_atomic(&store, "{\"a\":1}").unwrap();
        assert_eq!(fs::read_to_string(&store).unwrap(), "{\"a\":1}");
        let mode = fs::metadata(&store).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "store mode {:o} after ACL-carrying save", mode);
        // The named entry may remain, but with mask 0 it grants
        // nothing (same end state as the hard-link tighten).
        assert_eq!(posix_acl_access_mask(&store), Some(0));
    }

    /// Deliberate pin, unlike compiled output: saving a macro over
    /// a world-writable file preserves its mode exactly. The save
    /// widens nothing (a truncating writer would keep the mode
    /// too, and anyone could already patch the file before the
    /// save); dropping other-write here would silently change a
    /// mode the user chose for a shared folder. Compile-to-EXE is
    /// different because it ADDS execute bits, turning 0666 into
    /// a world-writable executable.
    #[cfg(unix)]
    #[test]
    fn write_file_atomic_preserves_world_writable_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_file("atomic-world-writable")
            .parent()
            .unwrap()
            .to_path_buf();
        let mcr = dir.join("shared.mcr");
        fs::write(&mcr, "old").unwrap();
        fs::set_permissions(&mcr, fs::Permissions::from_mode(0o666)).unwrap();
        write_file_atomic(&mcr, b"new").unwrap();
        assert_eq!(fs::read_to_string(&mcr).unwrap(), "new");
        assert_eq!(
            fs::metadata(&mcr).unwrap().permissions().mode() & 0o777,
            0o666
        );
    }

    /// The `StartLauncherMinimized` registry round-trip can't touch HKCU
    /// in tests, so this asserts the cross-platform stub contract only:
    /// off Windows import is `None` (callers keep the JSON/default
    /// `start_minimized`) and export is a no-op that never fails.
    /// Windows-runtime verification needs a real HKCU key.
    #[test]
    fn launcher_minimized_import_export_stub_contract() {
        #[cfg(not(windows))]
        {
            assert_eq!(import_windows_launcher_minimized(), None);
            export_windows_launcher_minimized(false);
            export_windows_launcher_minimized(true);
        }
        // On Windows the functions exist with the same signatures; the
        // registry path itself is verified manually (HKCU writes are
        // process-global and unsafe to scribble on in unit tests).
    }

    fn hotkey_value_names(rows: std::ops::RangeInclusive<usize>) -> Vec<String> {
        rows.flat_map(|n| {
            ["key", "modifier", "path", "enabled"]
                .into_iter()
                .map(move |suffix| format!("Hotkey{n}{suffix}"))
        })
        .collect()
    }

    /// Regression: the export used to delete only rows 1..=255
    /// before writing, while the store cap (and therefore the
    /// rows written, and the rows the import reads back) runs
    /// to [`MAX_LAUNCHER_ENTRIES`]. Shrinking from 300 rows to
    /// 2 left rows 256..=300 in the key; a later export growing
    /// back past 255 made those stale rows contiguous again and
    /// the import resurrected deleted hotkeys. The plan must
    /// delete every stale row actually present, however large
    /// its index, and must write the current rows before
    /// deleting anything so a failed/interrupted export never
    /// destroys the peer copy first.
    #[test]
    fn hotkey_export_plan_deletes_stale_rows_beyond_255_after_writing() {
        let existing = hotkey_value_names(1..=300);
        let ops = hotkey_export_plan(&existing, 2);
        let writes: Vec<usize> = ops
            .iter()
            .filter_map(|op| match op {
                HotkeyExportOp::WriteRow(n) => Some(*n),
                _ => None,
            })
            .collect();
        assert_eq!(writes, vec![1, 2]);
        let first_delete = ops
            .iter()
            .position(|op| matches!(op, HotkeyExportOp::DeleteValue(_)))
            .expect("stale rows must be deleted");
        assert!(
            ops[..first_delete]
                .iter()
                .all(|op| matches!(op, HotkeyExportOp::WriteRow(_))),
            "every write must precede every delete: {ops:?}"
        );
        let deleted: Vec<&str> = ops
            .iter()
            .filter_map(|op| match op {
                HotkeyExportOp::DeleteValue(name) => Some(name.as_str()),
                _ => None,
            })
            .collect();
        for name in hotkey_value_names(3..=300) {
            assert!(deleted.contains(&name.as_str()), "{name} not deleted");
        }
        for name in hotkey_value_names(1..=2) {
            assert!(!deleted.contains(&name.as_str()), "{name} wrongly deleted");
        }
    }

    #[test]
    fn hotkey_export_plan_clear_grow_and_foreign_names() {
        // Clear: every present row is stale, nothing is written.
        let existing = hotkey_value_names(1..=5);
        let ops = hotkey_export_plan(&existing, 0);
        assert_eq!(ops.len(), 20);
        assert!(ops
            .iter()
            .all(|op| matches!(op, HotkeyExportOp::DeleteValue(_))));
        // Grow: no present row is stale, nothing is deleted.
        let ops = hotkey_export_plan(&existing, 8);
        assert_eq!(
            ops,
            (1..=8).map(HotkeyExportOp::WriteRow).collect::<Vec<_>>()
        );
        // Foreign values in the shared key are never deleted;
        // case-variant spellings of stale rows are (registry
        // names are case-insensitive, so the import would read
        // them), under their original spelling. Row 0 is never
        // imported and counts as stale.
        let existing: Vec<String> = [
            "Email",
            "Code",
            "RecentFile1",
            "StartLauncherMinimized",
            "csFormPosition",
            "HotkeyXkey",
            "Hotkey3foo",
            "Hotkey3",
            "HOTKEY9KEY",
            "Hotkey0path",
            "Hotkey1key",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        let ops = hotkey_export_plan(&existing, 1);
        let deleted: Vec<&str> = ops
            .iter()
            .filter_map(|op| match op {
                HotkeyExportOp::DeleteValue(name) => Some(name.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(deleted, vec!["Hotkey0path", "HOTKEY9KEY"]);
    }

    /// In-memory peer value store with injectable failures, so
    /// the registry export executors can be exercised off
    /// Windows. `imported_*` mirror what the import side reads
    /// back (recent slots in order with empties skipped; the
    /// license pair through [`license_record_from_peer`]).
    struct FakePeer {
        values: HashMap<String, PeerValue>,
        /// `(name, value to match (None = any), failures left)`.
        set_failures: Vec<(String, Option<PeerValue>, usize)>,
        delete_failures: Vec<(String, usize)>,
        log: Vec<String>,
    }

    impl FakePeer {
        fn new(pairs: &[(&str, PeerValue)]) -> Self {
            FakePeer {
                values: pairs
                    .iter()
                    .map(|(name, value)| (name.to_string(), value.clone()))
                    .collect(),
                set_failures: Vec::new(),
                delete_failures: Vec::new(),
                log: Vec::new(),
            }
        }

        fn fail_set(&mut self, name: &str, value: Option<PeerValue>, times: usize) {
            self.set_failures.push((name.to_string(), value, times));
        }

        fn fail_delete(&mut self, name: &str, times: usize) {
            self.delete_failures.push((name.to_string(), times));
        }

        fn imported_recent(&self) -> Vec<PathBuf> {
            (1..=MAX_RECENT_FILES)
                .filter_map(|i| match self.values.get(&format!("RecentFile{i}")) {
                    Some(PeerValue::Path(path)) if !path.as_os_str().is_empty() => {
                        Some(path.clone())
                    }
                    _ => None,
                })
                .collect()
        }

        fn imported_license(&self) -> Option<LicenseRecord> {
            let text = |name: &str| match self.values.get(name) {
                Some(PeerValue::Text(text)) => text.clone(),
                _ => String::new(),
            };
            license_record_from_peer(text("Email"), text("Code"))
        }
    }

    impl PeerValueStore for FakePeer {
        fn set_value(&mut self, name: &str, value: &PeerValue) -> bool {
            self.log.push(format!("set {name}"));
            for (fail_name, fail_value, left) in &mut self.set_failures {
                if fail_name == name
                    && *left > 0
                    && fail_value.as_ref().is_none_or(|v| v == value)
                {
                    *left = left.saturating_sub(1);
                    return false;
                }
            }
            self.values.insert(name.to_string(), value.clone());
            true
        }

        fn delete_value(&mut self, name: &str) -> bool {
            self.log.push(format!("delete {name}"));
            for (fail_name, left) in &mut self.delete_failures {
                if fail_name == name && *left > 0 {
                    *left = left.saturating_sub(1);
                    return false;
                }
            }
            self.values.remove(name);
            true
        }

        fn text_value(&mut self, name: &str) -> Option<String> {
            match self.values.get(name) {
                Some(PeerValue::Text(text)) => Some(text.clone()),
                _ => None,
            }
        }
    }

    fn peer_recent(paths: &[&str]) -> Vec<(&'static str, PeerValue)> {
        // Slot names are leaked to keep the helper terse; the
        // five names are fixed strings.
        const NAMES: [&str; MAX_RECENT_FILES] = [
            "RecentFile1",
            "RecentFile2",
            "RecentFile3",
            "RecentFile4",
            "RecentFile5",
        ];
        paths
            .iter()
            .enumerate()
            .map(|(i, path)| (NAMES[i], PeerValue::Path(PathBuf::from(path))))
            .collect()
    }

    /// Regression: the recent export used to delete every slot
    /// first and swallow each error, so a failed delete on a
    /// shrink (or a clear) left the tail in the key for a later
    /// import to resurrect. Current slots must be written
    /// first, and a stale slot whose delete fails must still
    /// be neutralised by an empty tombstone the import skips.
    #[test]
    fn recent_peer_export_shrink_and_clear_survive_failed_deletes() {
        let mut peer = FakePeer::new(&peer_recent(&["a.mcr", "b.mcr", "c.mcr", "d.mcr", "e.mcr"]));
        for i in 1..=MAX_RECENT_FILES {
            peer.fail_delete(&format!("RecentFile{i}"), usize::MAX);
        }
        export_recent_files_to_peer(&mut peer, &recent_paths(&["a.mcr", "b.mcr"]));
        assert_eq!(peer.imported_recent(), recent_paths(&["a.mcr", "b.mcr"]));
        // Writes precede any stale-slot cleanup.
        let first_cleanup = peer
            .log
            .iter()
            .position(|op| op == "set RecentFile3" || op == "delete RecentFile3")
            .expect("stale slots must be cleaned up");
        assert!(
            peer.log[..first_cleanup]
                .iter()
                .all(|op| op == "set RecentFile1" || op == "set RecentFile2"),
            "current slots must be written before cleanup: {:?}",
            peer.log
        );

        // Clear with every delete failing: nothing resurrects.
        let mut peer = FakePeer::new(&peer_recent(&["a.mcr", "b.mcr", "c.mcr"]));
        for i in 1..=MAX_RECENT_FILES {
            peer.fail_delete(&format!("RecentFile{i}"), usize::MAX);
        }
        export_recent_files_to_peer(&mut peer, &[]);
        assert_eq!(peer.imported_recent(), Vec::<PathBuf>::new());
    }

    /// A current slot whose write keeps failing must not keep
    /// its previous entry: the import would resurrect a file
    /// the new list replaced. The slot is tombstoned instead,
    /// and a one-off transient failure is retried.
    #[test]
    fn recent_peer_export_failed_current_write_does_not_resurrect_old_entry() {
        let mut peer = FakePeer::new(&peer_recent(&["old1.mcr", "old2.mcr"]));
        peer.fail_set(
            "RecentFile1",
            Some(PeerValue::Path(PathBuf::from("new1.mcr"))),
            usize::MAX,
        );
        export_recent_files_to_peer(&mut peer, &recent_paths(&["new1.mcr"]));
        assert_eq!(peer.imported_recent(), Vec::<PathBuf>::new());

        let mut peer = FakePeer::new(&peer_recent(&["old1.mcr"]));
        peer.fail_set("RecentFile1", None, 1);
        export_recent_files_to_peer(&mut peer, &recent_paths(&["new1.mcr"]));
        assert_eq!(peer.imported_recent(), recent_paths(&["new1.mcr"]));
    }

    fn peer_license(email: &str, code: &str) -> Vec<(&'static str, PeerValue)> {
        vec![
            ("Email", PeerValue::Text(email.to_string())),
            ("Code", PeerValue::Text(code.to_string())),
        ]
    }

    /// Regression: the license export wrote `Email` then
    /// `Code` and swallowed both errors, so one failed write
    /// left a mismatched pair (new email, old code) for a
    /// later import. A failed overwrite of a complete pair
    /// rolls back to the previous complete pair.
    #[test]
    fn license_peer_export_failed_overwrite_rolls_back_to_previous_pair() {
        let mut peer = FakePeer::new(&peer_license("old@example.com", "OLD-CODE"));
        peer.fail_set(
            "Code",
            Some(PeerValue::Text("NEW-CODE".to_string())),
            usize::MAX,
        );
        export_license_to_peer(
            &mut peer,
            &LicenseRecord {
                email: "new@example.com".to_string(),
                code: "NEW-CODE".to_string(),
            },
        );
        assert_eq!(
            peer.imported_license(),
            Some(LicenseRecord {
                email: "old@example.com".to_string(),
                code: "OLD-CODE".to_string(),
            })
        );

        // A one-off transient failure is retried, not rolled back.
        let mut peer = FakePeer::new(&peer_license("old@example.com", "OLD-CODE"));
        peer.fail_set("Code", None, 1);
        export_license_to_peer(
            &mut peer,
            &LicenseRecord {
                email: "new@example.com".to_string(),
                code: "NEW-CODE".to_string(),
            },
        );
        assert_eq!(
            peer.imported_license(),
            Some(LicenseRecord {
                email: "new@example.com".to_string(),
                code: "NEW-CODE".to_string(),
            })
        );
    }

    /// Clearing (or first registering) has no previous pair to
    /// roll back to: a failed write must neutralise both
    /// values so neither a removed code nor a lone half of a
    /// new pair can be imported later.
    #[test]
    fn license_peer_export_failed_clear_or_first_write_neutralises_both() {
        // Clear: the empty `Code` write keeps failing, so the
        // old code must be deleted instead of resurrecting.
        let mut peer = FakePeer::new(&peer_license("old@example.com", "OLD-CODE"));
        peer.fail_set("Code", Some(PeerValue::Text(String::new())), usize::MAX);
        export_license_to_peer(&mut peer, &LicenseRecord::default());
        assert_eq!(peer.imported_license(), None);

        // First registration: `Email` keeps failing after
        // `Code` landed; no lone code may remain importable.
        let mut peer = FakePeer::new(&[]);
        peer.fail_set(
            "Email",
            Some(PeerValue::Text("new@example.com".to_string())),
            usize::MAX,
        );
        export_license_to_peer(
            &mut peer,
            &LicenseRecord {
                email: "new@example.com".to_string(),
                code: "NEW-CODE".to_string(),
            },
        );
        assert_eq!(peer.imported_license(), None);
    }

    /// A lone half of a pair is never a usable credential:
    /// importing it would persist the partial pair into the
    /// JSON store and shadow a complete pair written to the
    /// peer later. Only a complete pair imports.
    #[test]
    fn license_peer_import_requires_a_complete_pair() {
        assert_eq!(license_record_from_peer(String::new(), String::new()), None);
        assert_eq!(
            license_record_from_peer("a@example.com".to_string(), String::new()),
            None
        );
        assert_eq!(
            license_record_from_peer(String::new(), "CODE".to_string()),
            None
        );
        assert_eq!(
            license_record_from_peer("  ".to_string(), "CODE".to_string()),
            None
        );
        assert_eq!(
            license_record_from_peer("a@example.com".to_string(), "CODE".to_string()),
            Some(LicenseRecord {
                email: "a@example.com".to_string(),
                code: "CODE".to_string(),
            })
        );
    }

    /// Same stub contract for the `csFormPosition` write-through
    /// (`EditCSharpForm_FormClosed`'s `SetValue`): off Windows the
    /// export is a no-op that never fails; on Windows it exists with
    /// the same signature and the HKCU write is verified manually.
    #[test]
    fn csharp_form_size_export_stub_contract() {
        #[cfg(not(windows))]
        {
            export_windows_csharp_form_size(800, 600);
            export_windows_csharp_form_size(-1, -1);
        }
        #[cfg(windows)]
        {
            export_windows_csharp_form_size(800, 600);
        }
    }

    /// `write_json_atomic` uses `create_new` on a unique tmp sibling —
    /// a SECOND write to the same path must still succeed (tmp names
    /// never collide with the just-renamed-away first tmp) and the
    /// target must hold the latest payload.
    #[test]
    fn atomic_second_write_to_same_path_succeeds() {
        let path = temp_file("atomic-second");
        write_json_atomic(&path, "{\"a\":1}").unwrap();
        write_json_atomic(&path, "{\"a\":2}").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "{\"a\":2}");
        // And once more for good measure — the tmp counter keeps
        // incrementing across calls.
        write_json_atomic(&path, "{\"a\":3}").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "{\"a\":3}");
    }

    /// A symlinked store (the dotfiles setup: `settings.json` ->
    /// `~/dotfiles/settings.json`) must stay a symlink with the new
    /// content landing on the target, like `write_file_atomic` and
    /// like a plain truncating write. Renaming over the link path
    /// silently replaces the link with a regular file: the target
    /// (the copy the user syncs/backs up) keeps stale settings and
    /// every later save diverges from it.
    #[cfg(unix)]
    #[test]
    fn write_json_atomic_preserves_symlink() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_file("atomic-json-symlink")
            .parent()
            .unwrap()
            .to_path_buf();
        let target = dir.join("real-settings.json");
        fs::write(&target, "{\"a\":1}").unwrap();
        let link = dir.join("settings.json");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        write_json_atomic(&link, "{\"a\":2}").unwrap();
        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read_to_string(&target).unwrap(), "{\"a\":2}");
        // Store privacy still applies to the replacement target.
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o600
        );
        // A dangling link creates its target instead of being replaced.
        let dangling = dir.join("dangling.json");
        std::os::unix::fs::symlink(dir.join("created.json"), &dangling).unwrap();
        write_json_atomic(&dangling, "{\"b\":1}").unwrap();
        assert!(fs::symlink_metadata(&dangling)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(
            fs::read_to_string(dir.join("created.json")).unwrap(),
            "{\"b\":1}"
        );
    }

    /// A store destination changed after it was resolved,
    /// preserved and judged — final link retargeted, file
    /// replaced, hard link added, parent link retargeted, a
    /// file appearing where none was — must not report success
    /// for bytes that landed on the old target (or clobber the
    /// replacement / strand the new hard link on stale
    /// credentials): the save refuses, every file keeps its
    /// bytes, and no tmp is orphaned. The injected mid-save
    /// hook performs the swap at the commit point, after the
    /// preserve/judge steps, like the macro-save pin test.
    #[cfg(unix)]
    #[test]
    fn write_json_atomic_refuses_destination_changed_mid_save() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_file("atomic-json-mid-save-change")
            .parent()
            .unwrap()
            .to_path_buf();
        let litter = |d: &Path| -> Vec<String> {
            fs::read_dir(d)
                .unwrap()
                .filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.contains(".tmp."))
                .collect()
        };
        // Run the save with `swap` executed once, at the first
        // commit point the hook reaches.
        let save_with_swap = |path: &Path, swap: &dyn Fn()| {
            let swapped = std::cell::Cell::new(false);
            let hook = &mut || {
                if !swapped.replace(true) {
                    swap();
                }
            };
            write_json_atomic_within_hooked(path, "{\"a\":2}", None, hook)
        };

        // Symlink retargeted to another existing store mid-save:
        // the old target is not clobbered and success is not
        // reported for a link now naming the untouched file.
        let a = dir.join("a.json");
        let b = dir.join("b.json");
        fs::write(&a, "{\"a\":1}").unwrap();
        fs::write(&b, "{\"b\":\"keep\"}").unwrap();
        let link = dir.join("settings.json");
        std::os::unix::fs::symlink(&a, &link).unwrap();
        let err = save_with_swap(&link, &|| {
            fs::remove_file(&link).unwrap();
            std::os::unix::fs::symlink(&b, &link).unwrap();
        })
        .unwrap_err();
        assert!(err.to_string().contains("changed while saving"), "{err}");
        assert_eq!(fs::read_to_string(&a).unwrap(), "{\"a\":1}");
        assert_eq!(fs::read_to_string(&b).unwrap(), "{\"b\":\"keep\"}");
        assert_eq!(fs::read_link(&link).unwrap(), b);

        // Corrupt original preserved to `.bak`, then the link
        // retargeted: the refusal leaves the corrupt original
        // AND its backup intact, the new target untouched.
        let corrupt = dir.join("corrupt.json");
        fs::write(&corrupt, "not json").unwrap();
        let link2 = dir.join("license.json");
        std::os::unix::fs::symlink(&corrupt, &link2).unwrap();
        let err = save_with_swap(&link2, &|| {
            fs::remove_file(&link2).unwrap();
            std::os::unix::fs::symlink(&b, &link2).unwrap();
        })
        .unwrap_err();
        assert!(err.to_string().contains("changed while saving"), "{err}");
        assert_eq!(fs::read_to_string(&corrupt).unwrap(), "not json");
        assert_eq!(
            fs::read_to_string(dir.join("license.json.bak")).unwrap(),
            "not json"
        );
        assert_eq!(fs::read_to_string(&b).unwrap(), "{\"b\":\"keep\"}");

        // Regular destination replaced mid-save: the replacement
        // (never preserve-judged) is not clobbered.
        let dest = dir.join("dest.json");
        fs::write(&dest, "{\"a\":1}").unwrap();
        let err = save_with_swap(&dest, &|| {
            fs::remove_file(&dest).unwrap();
            fs::write(&dest, "{\"r\":\"replacement\"}").unwrap();
        })
        .unwrap_err();
        assert!(err.to_string().contains("changed while saving"), "{err}");
        assert_eq!(
            fs::read_to_string(&dest).unwrap(),
            "{\"r\":\"replacement\"}"
        );

        // Hard link added mid-save: renaming would strand the
        // new name on the old bytes, so refuse; a retry writes
        // in place and both names agree owner-only.
        let dest2 = dir.join("dest2.json");
        let alias = dir.join("alias2.json");
        fs::write(&dest2, "{\"a\":1}").unwrap();
        let err = save_with_swap(&dest2, &|| {
            fs::hard_link(&dest2, &alias).unwrap();
        })
        .unwrap_err();
        assert!(err.to_string().contains("changed while saving"), "{err}");
        assert_eq!(fs::read_to_string(&dest2).unwrap(), "{\"a\":1}");
        assert_eq!(fs::read_to_string(&alias).unwrap(), "{\"a\":1}");
        write_json_atomic(&dest2, "{\"a\":2}").unwrap();
        assert_eq!(fs::read_to_string(&alias).unwrap(), "{\"a\":2}");
        assert_eq!(
            fs::metadata(&dest2).unwrap().permissions().mode() & 0o777,
            0o600
        );

        // Parent-directory link retargeted mid-save: the file
        // in the new directory (never judged) is not clobbered,
        // the old file is untouched, no tmp is orphaned in
        // either directory.
        let real1 = dir.join("real1");
        let real2 = dir.join("real2");
        fs::create_dir_all(&real1).unwrap();
        fs::create_dir_all(&real2).unwrap();
        fs::write(real1.join("settings.json"), "{\"a\":1}").unwrap();
        fs::write(real2.join("settings.json"), "{\"b\":\"keep\"}").unwrap();
        let linkdir = dir.join("linkdir");
        std::os::unix::fs::symlink(&real1, &linkdir).unwrap();
        let err = save_with_swap(&linkdir.join("settings.json"), &|| {
            fs::remove_file(&linkdir).unwrap();
            std::os::unix::fs::symlink(&real2, &linkdir).unwrap();
        })
        .unwrap_err();
        assert!(err.to_string().contains("changed while saving"), "{err}");
        assert_eq!(
            fs::read_to_string(real1.join("settings.json")).unwrap(),
            "{\"a\":1}"
        );
        assert_eq!(
            fs::read_to_string(real2.join("settings.json")).unwrap(),
            "{\"b\":\"keep\"}"
        );
        assert!(
            litter(&real1).is_empty(),
            "tmp orphaned: {:?}",
            litter(&real1)
        );
        assert!(
            litter(&real2).is_empty(),
            "tmp litter: {:?}",
            litter(&real2)
        );

        // A file appearing at a previously missing destination
        // mid-save is not clobbered either.
        let appeared = dir.join("appeared.json");
        let err = save_with_swap(&appeared, &|| {
            fs::write(&appeared, "{\"x\":\"someone else\"}").unwrap();
        })
        .unwrap_err();
        assert!(err.to_string().contains("changed while saving"), "{err}");
        assert_eq!(
            fs::read_to_string(&appeared).unwrap(),
            "{\"x\":\"someone else\"}"
        );

        // Hard-linked store replaced before the in-place write:
        // the replacement is neither tightened to owner-only
        // nor overwritten, and the surviving link keeps the old
        // bytes.
        let hard_a = dir.join("hard-a.json");
        let hard_b = dir.join("hard-b.json");
        fs::write(&hard_a, "{\"a\":1}").unwrap();
        fs::hard_link(&hard_a, &hard_b).unwrap();
        let err = save_with_swap(&hard_a, &|| {
            fs::remove_file(&hard_a).unwrap();
            fs::write(&hard_a, "{\"r\":\"replacement\"}").unwrap();
            fs::set_permissions(&hard_a, fs::Permissions::from_mode(0o644)).unwrap();
        })
        .unwrap_err();
        assert!(err.to_string().contains("changed while saving"), "{err}");
        assert_eq!(
            fs::read_to_string(&hard_a).unwrap(),
            "{\"r\":\"replacement\"}"
        );
        assert_eq!(
            fs::metadata(&hard_a).unwrap().permissions().mode() & 0o777,
            0o644
        );
        assert_eq!(fs::read_to_string(&hard_b).unwrap(), "{\"a\":1}");
        assert!(litter(&dir).is_empty(), "tmp litter: {:?}", litter(&dir));
    }

    /// The backup-slot writer itself: an entry replaced while
    /// the tmp is staged, or a caller guard that starts failing
    /// mid-write (a sibling store link retargeted onto the
    /// slot, making it a live landing path), must refuse rather
    /// than rename over the replacement — and the rename-denied
    /// in-place fallback must not rewrite it either.
    #[cfg(unix)]
    #[test]
    fn atomic_replace_refuses_entry_changed_mid_write() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_file("atomic-replace-mid-write")
            .parent()
            .unwrap()
            .to_path_buf();
        let litter = |d: &Path| -> Vec<String> {
            fs::read_dir(d)
                .unwrap()
                .filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.contains(".tmp."))
                .collect()
        };

        // Entry replaced while the tmp is staged.
        let bak = dir.join("settings.json.bak");
        fs::write(&bak, "old-bak").unwrap();
        let swapped = std::cell::Cell::new(false);
        let hook = &mut || {
            if !swapped.replace(true) {
                fs::remove_file(&bak).unwrap();
                fs::write(&bak, "replacement").unwrap();
            }
        };
        let err =
            atomic_replace_guarded(&bak, b"new-bak", 0o600, false, &|| Ok(()), hook).unwrap_err();
        assert!(err.to_string().contains("changed while"), "{err}");
        assert_eq!(fs::read_to_string(&bak).unwrap(), "replacement");

        // Guard starts failing mid-write: a sibling store link
        // retargeted onto the slot makes it that store's landing
        // path, so the copy must not land on it.
        let slot = dir.join("recent.json.bak");
        fs::write(&slot, "old-slot").unwrap();
        let sibling_target = dir.join("sibling-real.json");
        fs::write(&sibling_target, "{\"s\":1}").unwrap();
        let sibling = dir.join("sibling.json");
        std::os::unix::fs::symlink(&sibling_target, &sibling).unwrap();
        let guard = || {
            if resolve_symlink_target(&sibling).is_ok_and(|t| t == slot) {
                Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "slot changed while preserving a backup",
                ))
            } else {
                Ok(())
            }
        };
        let swapped = std::cell::Cell::new(false);
        let hook = &mut || {
            if !swapped.replace(true) {
                fs::remove_file(&sibling).unwrap();
                std::os::unix::fs::symlink(&slot, &sibling).unwrap();
            }
        };
        let err =
            atomic_replace_guarded(&slot, b"new-slot", 0o600, false, &guard, hook).unwrap_err();
        assert!(err.to_string().contains("changed while"), "{err}");
        assert_eq!(fs::read_to_string(&slot).unwrap(), "old-slot");

        // Rename denied AND entry replaced mid-write: the
        // in-place fallback must not tighten or rewrite the
        // replacement.
        let dest = dir.join("dest.json");
        fs::write(&dest, "old").unwrap();
        let swapped = std::cell::Cell::new(false);
        let hook = &mut || {
            if !swapped.replace(true) {
                fs::remove_file(&dest).unwrap();
                fs::write(&dest, "replacement").unwrap();
                fs::set_permissions(&dest, fs::Permissions::from_mode(0o644)).unwrap();
            }
        };
        let denied = &mut |_: &Path, _: &Path| {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "rename denied",
            ))
        };
        let err =
            atomic_replace_core(&dest, b"new", 0o600, false, &|| Ok(()), hook, denied).unwrap_err();
        assert!(err.to_string().contains("changed while"), "{err}");
        assert_eq!(fs::read_to_string(&dest).unwrap(), "replacement");
        assert_eq!(
            fs::metadata(&dest).unwrap().permissions().mode() & 0o777,
            0o644
        );
        assert!(litter(&dir).is_empty(), "tmp litter: {:?}", litter(&dir));
    }

    /// Writer-retry rename-aside of a SYMLINKED over-cap store:
    /// the aside moves the link to the backup slot, so the save
    /// must land fresh at the addressed path — writing on to
    /// the old resolved target would overwrite the very bytes
    /// the backup link preserves.
    #[cfg(unix)]
    #[test]
    fn write_json_atomic_aside_retry_symlinked_store_keeps_target() {
        let dir = temp_file("atomic-json-aside-symlink")
            .parent()
            .unwrap()
            .to_path_buf();
        let target = dir.join("real-license.json");
        let file = fs::File::create(&target).unwrap();
        file.set_len(MAX_STORE_BYTES + 1).unwrap();
        drop(file);
        let link = dir.join("license.json");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        // Every backup slot blocked: the preserve fails and is
        // recorded for the writer.
        block_bak_slots(&link, 0..MAX_BAK_SLOTS);
        assert!(!preserve_corrupt_store(&link, StoreShape::Object));
        // Free one slot; a direct writer call retries the aside.
        fs::remove_dir(bak_candidate(&link, 0)).unwrap();
        write_json_atomic(&link, "{\"a\":2}").unwrap();
        // Fresh regular file at the addressed path, target and
        // backup link both still naming the preserved original.
        assert!(!fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read_to_string(&link).unwrap(), "{\"a\":2}");
        assert_eq!(fs::metadata(&target).unwrap().len(), MAX_STORE_BYTES + 1);
        assert_eq!(
            fs::read_link(bak_candidate(&link, 0)).unwrap(),
            target
        );
    }

    /// A symlinked parent directory hides where a write lands:
    /// `linkdir/out` replaces `realdir/out`, which a prompt
    /// naming only the typed path never named.
    /// `resolved_landing_path` surfaces that landing path (for
    /// an existing file, a not-yet-existing one, and a final
    /// link whose target sits under the symlinked parent), and
    /// stays `None` when the landing path is the target
    /// spelling itself.
    #[cfg(unix)]
    #[test]
    fn resolved_landing_path_names_symlinked_parent() {
        let base = temp_file("landing-parent")
            .parent()
            .unwrap()
            .canonicalize()
            .unwrap();
        let realdir = base.join("realdir");
        fs::create_dir_all(&realdir).unwrap();
        let linkdir = base.join("linkdir");
        let _ = fs::remove_file(&linkdir);
        std::os::unix::fs::symlink(&realdir, &linkdir).unwrap();

        // Existing and missing files under the symlinked parent
        // both land in the real directory.
        fs::write(realdir.join("out.exe"), "old").unwrap();
        assert_eq!(
            resolved_landing_path(&linkdir.join("out.exe")),
            Some(realdir.join("out.exe"))
        );
        assert_eq!(
            resolved_landing_path(&linkdir.join("new.exe")),
            Some(realdir.join("new.exe"))
        );
        // A final link into the symlinked parent: the target
        // spelling still hides the real directory.
        let link = base.join("link.exe");
        let _ = fs::remove_file(&link);
        std::os::unix::fs::symlink(linkdir.join("out.exe"), &link).unwrap();
        assert_eq!(resolved_landing_path(&link), Some(realdir.join("out.exe")));
        // Plain path and a final link within one real directory:
        // the target spelling already names the landing file.
        assert_eq!(resolved_landing_path(&realdir.join("out.exe")), None);
        assert_eq!(resolved_landing_path(&realdir.join("new.exe")), None);
        let same_dir_link = base.join("same-dir.exe");
        let _ = fs::remove_file(&same_dir_link);
        std::os::unix::fs::symlink(realdir.join("out.exe"), &same_dir_link).unwrap();
        assert_eq!(resolved_landing_path(&same_dir_link), None);
        // A symlink loop resolves to nothing.
        let loop_link = base.join("loop.exe");
        let _ = fs::remove_file(&loop_link);
        std::os::unix::fs::symlink(&loop_link, &loop_link).unwrap();
        assert_eq!(resolved_landing_path(&loop_link), None);
    }

    /// The `.bak` preserve must not follow a symlinked `.bak` (that
    /// truncates whatever the link points at with corrupt-store
    /// bytes) and must not leave credential bytes in a pre-existing
    /// group/world-readable `.bak`: the `0600` creation mode only
    /// applied when the file did not already exist.
    #[cfg(unix)]
    #[test]
    fn preserve_corrupt_store_bak_replaces_symlink_and_tightens_perms() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_file("corrupt-bak-symlink")
            .parent()
            .unwrap()
            .to_path_buf();
        let store = dir.join("license.json");
        fs::write(&store, "{corrupt credentials").unwrap();
        let victim = dir.join("victim.txt");
        fs::write(&victim, "keep me").unwrap();
        let bak = dir.join("license.json.bak");
        std::os::unix::fs::symlink(&victim, &bak).unwrap();
        preserve_corrupt_store(&store, StoreShape::Object);
        assert_eq!(fs::read_to_string(&victim).unwrap(), "keep me");
        assert!(!fs::symlink_metadata(&bak).unwrap().file_type().is_symlink());
        assert_eq!(fs::read_to_string(&bak).unwrap(), "{corrupt credentials");
        assert_eq!(
            fs::metadata(&bak).unwrap().permissions().mode() & 0o777,
            0o600
        );

        // Pre-existing loose-permission .bak with stale content is
        // replaced owner-only, not truncated in place at 0644.
        fs::set_permissions(&bak, fs::Permissions::from_mode(0o644)).unwrap();
        fs::write(&store, "{newer corrupt").unwrap();
        preserve_corrupt_store(&store, StoreShape::Object);
        assert_eq!(fs::read_to_string(&bak).unwrap(), "{newer corrupt");
        assert_eq!(
            fs::metadata(&bak).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    /// A leftover `.bak` that ALIASES the store itself — a symlink
    /// or hard link to the store, or the store symlinked onto its
    /// own `.bak` slot — must not count as the preserved copy:
    /// its bytes are identical only because it IS the original,
    /// so the identical-backup shortcut left the save to destroy
    /// the only copy of the corrupt document. The preserve must
    /// land a real copy in a slot that survives the save.
    #[cfg(unix)]
    #[test]
    fn corrupt_store_bak_aliasing_store_does_not_count_as_preserved() {
        let original = b"{\"Email\": \"a@b.c\", \"Code\": \"XYZ";

        // `.bak` symlink -> store.
        let dir = temp_file("corrupt-bak-alias-symlink")
            .parent()
            .unwrap()
            .to_path_buf();
        let store = dir.join("license.json");
        fs::write(&store, original).unwrap();
        let bak = dir.join("license.json.bak");
        std::os::unix::fs::symlink(&store, &bak).unwrap();
        save_license_to(&store, &LicenseRecord::default()).unwrap();
        assert_eq!(fs::read(&bak).unwrap(), original);
        assert!(!fs::symlink_metadata(&bak).unwrap().file_type().is_symlink());

        // `.bak` hard link -> store: the save writes the shared
        // inode in place, so an aliased `.bak` would show the new
        // document instead of the preserved original.
        let dir = temp_file("corrupt-bak-alias-hardlink")
            .parent()
            .unwrap()
            .to_path_buf();
        let store = dir.join("license.json");
        fs::write(&store, original).unwrap();
        let bak = dir.join("license.json.bak");
        fs::hard_link(&store, &bak).unwrap();
        save_license_to(&store, &LicenseRecord::default()).unwrap();
        assert_eq!(fs::read(&bak).unwrap(), original);

        // Store symlink -> its own `.bak` slot: that slot is where
        // the save lands, so the preserved copy must go to the
        // next slot instead of being overwritten by the save.
        let dir = temp_file("corrupt-store-links-to-bak")
            .parent()
            .unwrap()
            .to_path_buf();
        let store = dir.join("license.json");
        let bak = dir.join("license.json.bak");
        fs::write(&bak, original).unwrap();
        std::os::unix::fs::symlink(&bak, &store).unwrap();
        save_license_to(&store, &LicenseRecord::default()).unwrap();
        assert_eq!(fs::read(dir.join("license.json.bak.1")).unwrap(), original);
        assert_eq!(load_license_from(&store), LicenseRecord::default());

        // Rename-aside path (over-cap store): a `.bak` hard link
        // makes `rename(store, bak)` a no-op success, and a store
        // symlinked onto its `.bak` would rename the LINK over
        // its own target, unlinking the original. Both must move
        // the store to a later slot instead.
        let dir = temp_file("overcap-bak-alias-hardlink")
            .parent()
            .unwrap()
            .to_path_buf();
        let store = dir.join("license.json");
        fs::File::create(&store)
            .unwrap()
            .set_len(MAX_STORE_BYTES + 1)
            .unwrap();
        fs::hard_link(&store, dir.join("license.json.bak")).unwrap();
        save_license_to(&store, &LicenseRecord::default()).unwrap();
        assert_eq!(
            fs::metadata(dir.join("license.json.bak.1")).unwrap().len(),
            MAX_STORE_BYTES + 1
        );
        assert_eq!(load_license_from(&store), LicenseRecord::default());

        let dir = temp_file("overcap-store-links-to-bak")
            .parent()
            .unwrap()
            .to_path_buf();
        let store = dir.join("license.json");
        let bak = dir.join("license.json.bak");
        fs::File::create(&bak)
            .unwrap()
            .set_len(MAX_STORE_BYTES + 1)
            .unwrap();
        std::os::unix::fs::symlink(&bak, &store).unwrap();
        save_license_to(&store, &LicenseRecord::default()).unwrap();
        assert_eq!(fs::metadata(&bak).unwrap().len(), MAX_STORE_BYTES + 1);
        assert_eq!(load_license_from(&store), LicenseRecord::default());
    }

    /// Alias slots beyond the store itself must not destroy live
    /// content: an identical `.bak` that is only a symlink/hard
    /// link to another live file (here the save-lock slot, which
    /// the save itself stale-removes, and a plain other file) is
    /// not a preserved copy we own; a `.bak` slot that is a
    /// sibling store's landing path holds that store, not a
    /// backup; and a store symlinked onto its own `.lock` slot
    /// must not have its only file stale-removed as a crashed
    /// lock. Each case must land/keep a real copy instead.
    #[cfg(unix)]
    #[test]
    fn alias_slots_do_not_destroy_live_content() {
        let original = b"{\"Email\": \"a@b.c\", \"Code\": \"XYZ\"";
        let age = |path: &Path| {
            fs::OpenOptions::new()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(60))
                .unwrap();
        };

        // `.bak` symlink -> the store's own `.lock` slot, holding
        // identical bytes: counting it as preserved lets the
        // lock acquisition stale-remove the only copy.
        let dir = temp_file("bak-alias-lock")
            .parent()
            .unwrap()
            .to_path_buf();
        let store = dir.join("license.json");
        fs::write(&store, original).unwrap();
        let lock = dir.join("license.json.lock");
        fs::write(&lock, original).unwrap();
        age(&lock);
        let bak = dir.join("license.json.bak");
        std::os::unix::fs::symlink(&lock, &bak).unwrap();
        save_license_to(&store, &LicenseRecord::default()).unwrap();
        assert_eq!(fs::read(&bak).unwrap(), original);
        assert!(!fs::symlink_metadata(&bak).unwrap().file_type().is_symlink());

        // `.bak` hard link -> another live file with identical
        // bytes: an in-place rewrite of that file must not
        // rewrite the preserved copy with it.
        let dir = temp_file("bak-alias-hardlink-other")
            .parent()
            .unwrap()
            .to_path_buf();
        let store = dir.join("license.json");
        fs::write(&store, original).unwrap();
        let other = dir.join("other.json");
        fs::write(&other, original).unwrap();
        let bak = dir.join("license.json.bak");
        fs::hard_link(&other, &bak).unwrap();
        save_license_to(&store, &LicenseRecord::default()).unwrap();
        fs::write(&other, "changed").unwrap();
        assert_eq!(fs::read(&bak).unwrap(), original);
    }

    #[cfg(unix)]
    #[test]
    fn bak_slot_that_is_sibling_store_target_is_skipped() {
        // A sibling store landing on this store's `.bak` slot:
        // the slot holds the sibling, so both the copy preserve
        // (corrupt store) and the rename-aside preserve
        // (over-cap store) must use the next slot.
        for over_cap in [false, true] {
            let dir = temp_file(if over_cap {
                "bak-is-sibling-store-overcap"
            } else {
                "bak-is-sibling-store"
            })
            .parent()
            .unwrap()
            .to_path_buf();
            let store = dir.join("settings.json");
            if over_cap {
                fs::File::create(&store)
                    .unwrap()
                    .set_len(MAX_STORE_BYTES + 1)
                    .unwrap();
            } else {
                fs::write(&store, b"{\"PlaybackSpeed\": 9").unwrap();
            }
            let bak = dir.join("settings.json.bak");
            let license_doc = b"{\"Email\":\"a@b.c\",\"Code\":\"XYZ\"}";
            fs::write(&bak, license_doc).unwrap();
            std::os::unix::fs::symlink(&bak, dir.join("license.json")).unwrap();
            save_settings_to(&store, &Settings::default()).unwrap();
            assert_eq!(
                fs::read(&bak).unwrap(),
                license_doc,
                "sibling store destroyed (over_cap={over_cap})"
            );
            let preserved = dir.join("settings.json.bak.1");
            if over_cap {
                assert_eq!(
                    fs::metadata(&preserved).unwrap().len(),
                    MAX_STORE_BYTES + 1
                );
            } else {
                assert_eq!(fs::read(&preserved).unwrap(), b"{\"PlaybackSpeed\": 9");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn store_symlinked_onto_own_lock_slot_is_not_stale_removed() {
        let age = |path: &Path| {
            fs::OpenOptions::new()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(60))
                .unwrap();
        };
        // Store symlinked onto its own `.lock` slot: the slot
        // file is the store, not a crashed holder's lock, so it
        // must not be stale-removed before the merge reads it
        // (the foreign key proves the original was read).
        let dir = temp_file("store-links-to-lock")
            .parent()
            .unwrap()
            .to_path_buf();
        let store = dir.join("license.json");
        let lock = dir.join("license.json.lock");
        fs::write(&lock, b"{\"Email\":\"a@b.c\",\"Code\":\"XYZ\",\"Foreign\":1}").unwrap();
        age(&lock);
        std::os::unix::fs::symlink(&lock, &store).unwrap();
        save_license_to(&store, &LicenseRecord::default()).unwrap();
        let doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&store).unwrap()).unwrap();
        assert_eq!(doc["Foreign"], serde_json::json!(1), "{doc}");
    }

    /// A tmp-shaped file that a symlink in the same directory
    /// names as its target is live content (a store symlinked
    /// onto a tmp-shaped name), not a crash orphan: the sweep
    /// must not delete the only copy out from under the link.
    #[cfg(unix)]
    #[test]
    fn sweep_keeps_tmp_shaped_symlink_target() {
        let dir = temp_file("orphan-sweep-symlink-target")
            .parent()
            .unwrap()
            .to_path_buf();
        let now_nanos: u128 = 1_800_000_000_000_000_000;
        let hour: u128 = 3_600_000_000_000;
        let target = dir.join(format!(
            "settings.json.tmp.4242.1a.{}",
            now_nanos - 2 * hour
        ));
        fs::write(&target, "{\"PlaybackSpeed\":9}").unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&target)
            .unwrap()
            .set_modified(
                std::time::UNIX_EPOCH
                    + std::time::Duration::from_nanos((now_nanos - 2 * hour) as u64),
            )
            .unwrap();
        std::os::unix::fs::symlink(&target, dir.join("settings.json")).unwrap();
        let removed = sweep_orphan_tmp_files_filtered(&dir, None, now_nanos, &|_| false);
        assert_eq!(removed, 0);
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            "{\"PlaybackSpeed\":9}"
        );
    }

    /// The rename-denied in-place fallback of `atomic_replace`
    /// must not rewrite a hard-linked destination: that rewrites
    /// every other link too (a `.bak` hard-linked to a live file
    /// or to the store itself), where the rename it replaces
    /// would have swapped only this name. Refusing lets the
    /// preserve try the next slot instead.
    #[cfg(unix)]
    #[test]
    fn atomic_replace_rename_denied_refuses_hard_link() {
        let dir = temp_file("atomic-rename-denied-hardlink")
            .parent()
            .unwrap()
            .to_path_buf();
        let victim = dir.join("victim.txt");
        fs::write(&victim, "keep me").unwrap();
        let bak = dir.join("license.json.bak");
        fs::hard_link(&victim, &bak).unwrap();
        let denied = &mut |_: &Path, _: &Path| {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "rename denied",
            ))
        };
        let err = atomic_replace_with_rename(&bak, b"clobber", 0o600, false, denied).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(fs::read_to_string(&victim).unwrap(), "keep me");
        assert_eq!(fs::read_to_string(&bak).unwrap(), "keep me");
    }

    #[test]
    fn write_file_atomic_replaces_content_and_leaves_no_tmp() {
        let path = temp_file("atomic-user-file").with_file_name("macro.mcr");
        fs::write(&path, "DELAY : 1\n").unwrap();
        write_file_atomic(&path, b"DELAY : 2\n").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "DELAY : 2\n");
        let litter: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(litter.is_empty(), "tmp litter left behind: {litter:?}");
    }

    /// A reserved Windows device stem (`CON`, `NUL`, `COM1`, …)
    /// does not name a file in any directory on Windows, and an
    /// extension does not rescue it: saving a macro as `CON.mcr`
    /// or copying onto `nul.txt` there writes to the device (or
    /// fails with a misleading error) instead of creating the
    /// named file, so every atomic writer refuses it up front
    /// with a clear error — the same refusal the compile output
    /// already had, now shared. Off Windows these are ordinary
    /// file names and must stay writable. The pure path check
    /// runs on every platform so the logic is pinned here; only
    /// the refusal is Windows-gated.
    #[test]
    fn reserved_windows_device_names_refused_for_writes() {
        for bad in [
            "CON.mcr",
            "con",
            "aux.txt",
            "NUL.tar.gz",
            "COM1.mcr",
            "lpt9",
            "CON .mcr",
            "dir/nul.txt/out.mcr",
            "a/COM2/b.mcr",
        ] {
            assert!(
                windows_reserved_device_path_reason(Path::new(bad)).is_some(),
                "{bad:?} has no reserved component"
            );
        }
        for good in [
            "CONSOLE.mcr",
            "COM10.mcr",
            "COM0.mcr",
            "null.mcr",
            "my-con.mcr",
            ".CON.mcr",
            "dir/out.mcr",
        ] {
            assert_eq!(
                windows_reserved_device_path_reason(Path::new(good)),
                None,
                "{good:?}"
            );
        }

        let dir = temp_file("reserved-device-name")
            .parent()
            .unwrap()
            .to_path_buf();
        let save = dir.join("CON.mcr");
        let copy_src = dir.join("src.mcr");
        fs::write(&copy_src, "DELAY : 1\n").unwrap();
        let copy_dst = dir.join("nul.txt");
        let store = dir.join("AUX.json");
        #[cfg(windows)]
        {
            for result in [
                write_file_atomic(&save, b"DELAY : 1\n"),
                copy_file_atomic(&copy_src, &copy_dst),
                write_json_atomic(&store, "{}"),
            ] {
                let err = result.unwrap_err();
                assert!(
                    err.to_string().contains("reserved Windows device name"),
                    "{err}"
                );
            }
            assert!(ensure_not_reserved_windows_device_path(&save).is_err());
        }
        #[cfg(not(windows))]
        {
            // Ordinary names off Windows: the guard is a no-op and
            // the writes land exactly where named.
            assert!(ensure_not_reserved_windows_device_path(&save).is_ok());
            write_file_atomic(&save, b"DELAY : 1\n").unwrap();
            assert_eq!(fs::read_to_string(&save).unwrap(), "DELAY : 1\n");
            copy_file_atomic(&copy_src, &copy_dst).unwrap();
            assert_eq!(fs::read_to_string(&copy_dst).unwrap(), "DELAY : 1\n");
            write_json_atomic(&store, "{}").unwrap();
            assert_eq!(fs::read_to_string(&store).unwrap(), "{}");
        }
    }

    /// Beyond reserved device names, Windows silently mangles
    /// two more spellings: a `:` in a component addresses an
    /// alternate data stream (`foo:bar.mcr` writes a stream of
    /// `foo`, not the named file) and a trailing space or dot is
    /// stripped (`foo.mcr ` / `foo.mcr.` land as `foo.mcr`), in
    /// a directory component just as in the final one. The
    /// compile output and the COPY/DELETE FILE targets already
    /// refuse these; the save/copy/store atomic writers must
    /// too, instead of reporting success for a file that was
    /// never created under the spelled name. Off Windows these
    /// are ordinary file names and must stay writable verbatim.
    /// The pure path check runs on every platform so the logic
    /// is pinned here; only the refusal is Windows-gated.
    #[test]
    fn mangled_windows_names_refused_for_writes() {
        for bad in [
            "foo.mcr ",
            "foo.mcr.",
            "foo:bar.mcr",
            "foo.mcr:hidden",
            "dir /out.mcr",
            "dir./out.mcr",
            "dir:name/out.mcr",
            "...",
            ". ",
            ".. ",
            // Reserved device names are part of the same check.
            "CON.mcr",
            "dir/nul.txt/out.mcr",
        ] {
            assert!(
                windows_mangled_write_path_reason(Path::new(bad)).is_some(),
                "{bad:?} has no mangled component"
            );
        }
        for good in [
            "foo.mcr",
            " foo.mcr",
            "my macro.v2.mcr",
            ".hidden.mcr",
            // A space before the extension is preserved by
            // Windows; only a trailing one is stripped.
            "foo .mcr",
            "a..b.mcr",
            "dir/out.mcr",
            "CONSOLE.mcr",
            "COM10.mcr",
        ] {
            assert_eq!(
                windows_mangled_write_path_reason(Path::new(good)),
                None,
                "{good:?}"
            );
        }

        let dir = temp_file("mangled-windows-name")
            .parent()
            .unwrap()
            .to_path_buf();
        let save = dir.join("foo.mcr ");
        let copy_src = dir.join("src.mcr");
        fs::write(&copy_src, "DELAY : 1\n").unwrap();
        let copy_dst = dir.join("copy.txt.");
        // Copying onto a mangled spelling of the source itself
        // must not pass as a same-file no-op success either.
        let copy_self = dir.join("src.mcr ");
        let store = dir.join("settings.json:hidden");
        #[cfg(windows)]
        {
            for (result, fragment) in [
                (
                    write_file_atomic(&save, b"DELAY : 1\n"),
                    "ends with a space or dot",
                ),
                (
                    copy_file_atomic(&copy_src, &copy_dst),
                    "ends with a space or dot",
                ),
                (
                    copy_file_atomic(&copy_src, &copy_self),
                    "ends with a space or dot",
                ),
                (
                    write_json_atomic(&store, "{}"),
                    "alternate-data-stream separator",
                ),
            ] {
                let err = result.unwrap_err();
                assert!(err.to_string().contains(fragment), "{err}");
            }
            assert!(ensure_not_mangled_windows_write_path(&save).is_err());
        }
        #[cfg(not(windows))]
        {
            // Ordinary names off Windows: the guard is a no-op and
            // the writes land exactly where named, byte-for-byte.
            assert!(ensure_not_mangled_windows_write_path(&save).is_ok());
            write_file_atomic(&save, b"DELAY : 1\n").unwrap();
            assert_eq!(fs::read_to_string(&save).unwrap(), "DELAY : 1\n");
            copy_file_atomic(&copy_src, &copy_dst).unwrap();
            assert_eq!(fs::read_to_string(&copy_dst).unwrap(), "DELAY : 1\n");
            copy_file_atomic(&copy_src, &copy_self).unwrap();
            assert_eq!(fs::read_to_string(&copy_self).unwrap(), "DELAY : 1\n");
            write_json_atomic(&store, "{}").unwrap();
            assert_eq!(fs::read_to_string(&store).unwrap(), "{}");
        }
    }

    /// The store writers' path guard must parse Windows
    /// namespace prefixes the same way the macro write guard
    /// does: a `GLOBALROOT` redirector server/share, a
    /// DosDevices drive colon, a `;session` selector colon and
    /// a device-namespace drive colon are prefix, not file
    /// names, so an ordinary file under them is not refused —
    /// while a reserved, stream or trailing-dot/space component
    /// after the prefix still flags. The check is a pure
    /// Windows-spelling check, so it must give the same verdict
    /// on every host (a host `Path` parse treats `\` as an
    /// ordinary character off Windows and would flag the whole
    /// spelling as one colon-bearing component).
    #[test]
    fn mangled_windows_namespace_prefixes_not_overflagged() {
        for good in [
            r"\\?\GLOBALROOT\Device\Mup\con\share\out.txt",
            r"\\?\GLOBALROOT\Device\Mup\server\con\out.txt",
            r"\\.\GLOBALROOT\Device\LanmanRedirector\con\aux\out.txt",
            r"\\?\GLOBALROOT\DosDevices\C:\data\out.txt",
            r"\\?\GLOBALROOT\??\C:\data\out.txt",
            r"\\?\GLOBALROOT\DosDevices\UNC\con\share\out.txt",
            r"\\?\GLOBALROOT\Sessions\0\DosDevices\00000000-1234\C:\data\out.txt",
            r"\\?\GLOBALROOT\Device\LanmanRedirector\;Z:0000000000012345\con\share\out.txt",
            r"\\.\C:\data\out.txt",
            r"\\.\UNC\con\share\out.txt",
            r"\\?\UNC\con\share\out.txt",
            r"C:\data\out.txt",
        ] {
            assert_eq!(
                windows_mangled_write_path_reason(Path::new(good)),
                None,
                "{good:?} must pass"
            );
            assert_eq!(
                windows_reserved_device_path_reason(Path::new(good)),
                None,
                "{good:?} must pass the reserved-only check"
            );
        }
        for bad in [
            r"\\?\GLOBALROOT\Device\Mup\server\share\NUL.txt",
            r"\\?\GLOBALROOT\Device\Mup\server\share\out.txt:hidden",
            r"\\?\GLOBALROOT\Device\Mup\server\share\out.txt.",
            r"\\?\GLOBALROOT\DosDevices\C:\NUL",
            r"\\?\GLOBALROOT\??\con.txt",
            r"\\?\GLOBALROOT\Device\HarddiskVolume1\nul",
            // A trailing dot on a prefix component is not the
            // exact prefix spelling, so it stays checked.
            r"\\?\GLOBALROOT.\Device\Mup\con\share\out.txt",
            r"\\.\C:\NUL",
        ] {
            assert!(
                windows_mangled_write_path_reason(Path::new(bad)).is_some(),
                "{bad:?} must be flagged"
            );
        }
        // The reserved-only form flags the device after the
        // prefix, not the prefix itself.
        assert!(
            windows_reserved_device_path_reason(Path::new(
                r"\\?\GLOBALROOT\Device\Mup\server\share\NUL.txt"
            ))
            .is_some()
        );
    }

    /// A destination name near the 255-byte component limit is
    /// legal itself but leaves no room for the
    /// `.tmp.<pid>.<counter>.<nanos>` suffix beside it, so staging
    /// under its own name fails with a name-too-long error and
    /// the file could not be saved at all. The writer must stage
    /// under the short name in the same directory instead — for
    /// an existing file and a first save alike — land exactly
    /// the new bytes, and leave no staging litter. The same
    /// applies to the JSON-store writer and to the streamed
    /// in-place rollback snapshot (whose absence would silently
    /// lose rollback for a near-limit name). Lengths the test
    /// filesystem itself refuses are skipped.
    #[test]
    fn write_file_atomic_near_limit_name_saves_via_short_staging() {
        let dir = temp_file("atomic-near-limit")
            .parent()
            .unwrap()
            .to_path_buf();
        let litter = |dir: &Path| -> Vec<String> {
            fs::read_dir(dir)
                .unwrap()
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|name| {
                    name.contains(".tmp.") || name.contains(".snap.") || name.starts_with(".omr-")
                })
                .collect()
        };
        for len in [250usize, 255] {
            let name = format!("{}.mcr", "a".repeat(len - 4));
            assert_eq!(name.len(), len);
            let path = dir.join(&name);
            if fs::write(&path, "old").is_err() {
                continue; // this filesystem's component limit is lower
            }
            write_file_atomic(&path, b"new").unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), "new", "{len}-byte name");
            assert!(
                litter(&dir).is_empty(),
                "{len}-byte litter: {:?}",
                litter(&dir)
            );
            fs::remove_file(&path).unwrap();

            // First save of a near-limit name (no existing file).
            write_file_atomic(&path, b"fresh").unwrap();
            assert_eq!(
                fs::read_to_string(&path).unwrap(),
                "fresh",
                "{len}-byte fresh"
            );
            assert!(
                litter(&dir).is_empty(),
                "{len}-byte litter: {:?}",
                litter(&dir)
            );
            fs::remove_file(&path).unwrap();
        }

        // JSON-store writer and streamed snapshot at 250 bytes.
        let name = format!("{}.mcr", "b".repeat(246));
        let path = dir.join(&name);
        if fs::write(&path, "old").is_ok() {
            atomic_replace(&path, b"store", 0o600, false).unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), "store");
            assert!(litter(&dir).is_empty(), "store litter: {:?}", litter(&dir));

            // Force the streamed snapshot (cap below the old
            // length) and fail mid-overwrite: rollback to the old
            // bytes proves the short-named snapshot was taken.
            let old: Vec<u8> = (0..64u8).collect();
            let new: Vec<u8> = (0..96u8).map(|b| b ^ 0xFF).collect();
            fs::write(&path, &old).unwrap();
            let mut calls = 0;
            let fail_prefix = &mut |file: &mut fs::File, chunk: &[u8]| {
                calls += 1;
                if calls == 1 {
                    return file.write_all(chunk);
                }
                file.write_all(&chunk[..chunk.len() / 2])?;
                Err(io::Error::new(io::ErrorKind::StorageFull, "enospc"))
            };
            let err = write_bytes_in_place_with_cap(&path, &new, fail_prefix, 8).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::StorageFull);
            assert_eq!(fs::read(&path).unwrap(), old, "short snapshot rolls back");
            assert!(litter(&dir).is_empty(), "snap litter: {:?}", litter(&dir));
        }
    }

    /// Deterministic half of the near-limit staging, via the
    /// injected opener: a name-too-long refusal on the long
    /// sibling retries exactly once under the short staging name
    /// (carrying this destination's hash, created exclusively);
    /// a permission refusal from that retry — a read-only
    /// directory the name-length error masked — still reaches
    /// the in-place fallback for an existing file and still
    /// errors for a missing one; any other tmp failure is not
    /// retried at all.
    #[test]
    fn write_file_atomic_short_staging_retry_and_ro_dir_fallback() {
        let dir = temp_file("atomic-short-staging")
            .parent()
            .unwrap()
            .to_path_buf();
        let path = dir.join("macro.mcr");
        fs::write(&path, "old").unwrap();

        // Long name refused, short name created for real.
        let mut seen: Vec<String> = Vec::new();
        let opener = &mut |tmp: &Path, _mode: u32| {
            let name = tmp.file_name().unwrap().to_string_lossy().into_owned();
            seen.push(name.clone());
            if name.starts_with(".omr-save.") {
                create_tmp_exclusive(tmp, 0o666)
            } else {
                Err(io::Error::new(
                    io::ErrorKind::InvalidFilename,
                    "file name too long",
                ))
            }
        };
        write_file_atomic_with(&path, b"new", opener).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "new");
        assert_eq!(seen.len(), 2, "one long attempt, one short retry: {seen:?}");
        assert!(
            seen[1].starts_with(&format!("{}.tmp.", short_staging_base_for_name(std::ffi::OsStr::new("macro.mcr")))),
            "short staging carries the destination hash: {}",
            seen[1]
        );

        // Read-only directory masked by the name-length error:
        // the short retry's permission refusal falls back in
        // place for the existing file...
        let masked_ro = &mut |tmp: &Path, _mode: u32| {
            if tmp
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(".omr-save.")
            {
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "read-only directory",
                ))
            } else {
                Err(io::Error::new(
                    io::ErrorKind::InvalidFilename,
                    "file name too long",
                ))
            }
        };
        write_file_atomic_with(&path, b"in-place", masked_ro).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "in-place");

        // ...and still errors, creating nothing, when there is
        // no existing file to write in place.
        let missing = dir.join("missing.mcr");
        let err = write_file_atomic_with(&missing, b"new", masked_ro).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert!(!missing.exists());

        // A non-name tmp failure must not retry under the short
        // name (it would mask the real error) nor fall back.
        let mut calls = 0;
        let full = &mut |_: &Path, _: u32| {
            calls += 1;
            Err(io::Error::new(
                io::ErrorKind::StorageFull,
                "no space left on device",
            ))
        };
        let err = write_file_atomic_with(&path, b"clobber", full).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::StorageFull);
        assert_eq!(calls, 1, "no short retry on a non-name failure");
        assert_eq!(fs::read_to_string(&path).unwrap(), "in-place");
    }

    #[cfg(unix)]
    #[test]
    fn write_file_atomic_preserves_permissions_and_symlink() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_file("atomic-perms").parent().unwrap().to_path_buf();
        let target = dir.join("real.mcr");
        fs::write(&target, "old").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o640)).unwrap();
        let link = dir.join("link.mcr");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        write_file_atomic(&link, b"new").unwrap();
        // The link is still a link, the target holds the new bytes and
        // keeps its 0640 mode.
        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read_to_string(&target).unwrap(), "new");
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o640
        );
        // A dangling link creates its target instead of being replaced.
        let dangling = dir.join("dangling.mcr");
        std::os::unix::fs::symlink(dir.join("created.mcr"), &dangling).unwrap();
        write_file_atomic(&dangling, b"made").unwrap();
        assert!(fs::symlink_metadata(&dangling)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read_to_string(dir.join("created.mcr")).unwrap(), "made");
    }

    /// Extended attributes a user (or their backup/tagging tool) put
    /// on a macro or store must survive an atomic save: the tmp +
    /// rename replaces the inode, so without an explicit copy every
    /// save silently drops Finder tags / `user.*` attributes and,
    /// on a user file, any POSIX ACL granting another user access.
    /// (A private JSON store keeps its xattrs but not the ACL
    /// grant's effect — see `json_store_save_revokes_acl_grant`.)
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn atomic_writes_preserve_xattrs_and_acl() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        #[cfg(target_os = "linux")]
        const NAME: &str = "user.openrecorder_test_tag";
        #[cfg(target_os = "macos")]
        const NAME: &str = "com.openrecorder.test_tag";
        let cstr = |p: &Path| CString::new(p.as_os_str().as_bytes()).unwrap();
        let set_attr = |p: &Path, name: &str, value: &[u8]| {
            let (cp, cn) = (cstr(p), CString::new(name).unwrap());
            #[cfg(target_os = "linux")]
            let rc = unsafe {
                libc::setxattr(
                    cp.as_ptr(),
                    cn.as_ptr(),
                    value.as_ptr() as *const libc::c_void,
                    value.len(),
                    0,
                )
            };
            #[cfg(target_os = "macos")]
            let rc = unsafe {
                libc::setxattr(
                    cp.as_ptr(),
                    cn.as_ptr(),
                    value.as_ptr() as *const libc::c_void,
                    value.len(),
                    0,
                    0,
                )
            };
            assert_eq!(rc, 0, "setxattr {name}: {}", io::Error::last_os_error());
        };
        let get_attr = |p: &Path, name: &str| -> Option<Vec<u8>> {
            let (cp, cn) = (cstr(p), CString::new(name).unwrap());
            let mut buf = vec![0u8; 4096];
            #[cfg(target_os = "linux")]
            let n = unsafe {
                libc::getxattr(
                    cp.as_ptr(),
                    cn.as_ptr(),
                    buf.as_mut_ptr() as *mut libc::c_void,
                    buf.len(),
                )
            };
            #[cfg(target_os = "macos")]
            let n = unsafe {
                libc::getxattr(
                    cp.as_ptr(),
                    cn.as_ptr(),
                    buf.as_mut_ptr() as *mut libc::c_void,
                    buf.len(),
                    0,
                    0,
                )
            };
            if n < 0 {
                None
            } else {
                buf.truncate(n as usize);
                Some(buf)
            }
        };

        // User file (.mcr save path).
        let dir = temp_file("atomic-xattr").parent().unwrap().to_path_buf();
        let mcr = dir.join("tagged.mcr");
        fs::write(&mcr, "old").unwrap();
        set_attr(&mcr, NAME, b"keep-me");
        // Binary and empty values must round-trip byte-for-byte too
        // (the size-then-fill copy must not stop at a NUL or drop a
        // zero-length attribute).
        #[cfg(target_os = "linux")]
        {
            set_attr(&mcr, "user.openrecorder_test_binary", b"\x00\xff\x01");
            set_attr(&mcr, "user.openrecorder_test_empty", b"");
        }
        #[cfg(target_os = "linux")]
        {
            // POSIX ACL granting uid 1000 read, in the kernel's
            // system.posix_acl_access xattr encoding.
            let mut acl = 2u32.to_le_bytes().to_vec();
            for (tag, perm, id) in [
                (1u16, 6u16, u32::MAX),
                (2, 4, 1000),
                (4, 4, u32::MAX),
                (16, 4, u32::MAX),
                (32, 0, u32::MAX),
            ] {
                acl.extend(tag.to_le_bytes());
                acl.extend(perm.to_le_bytes());
                acl.extend(id.to_le_bytes());
            }
            set_attr(&mcr, "system.posix_acl_access", &acl);
        }
        // Ownership carry-over needs privilege to set up (and to
        // chown back), so only assert it when running as root; the
        // unprivileged path logs and keeps the saver's ownership.
        let cmcr = cstr(&mcr);
        let chowned = unsafe { libc::chown(cmcr.as_ptr(), 1000, 1000) } == 0;
        #[cfg(target_os = "linux")]
        {
            // Setgid must survive too: the chown onto the tmp clears
            // it, so this pins the mode-restore after chown (and the
            // ACL copy, whose mask rewrites the group bits, must not
            // clear it either). chmod last: the setup chown above
            // would clear setgid on the source itself, and chmod
            // after setting the ACL keeps the mask equal to the
            // group bits asserted below.
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&mcr, fs::Permissions::from_mode(0o2755)).unwrap();
        }
        // Pin preservation of the exact pre-save mode: writing the
        // new content into the tmp clears setuid/setgid bits, so
        // this fails unless the writer re-applies the mode after
        // the write and before the rename.
        #[cfg(target_os = "linux")]
        let pre_save_mode = {
            use std::os::unix::fs::PermissionsExt;
            fs::metadata(&mcr).unwrap().permissions().mode() & 0o7777
        };
        write_file_atomic(&mcr, b"new").unwrap();
        assert_eq!(fs::read_to_string(&mcr).unwrap(), "new");
        if chowned {
            use std::os::unix::fs::MetadataExt;
            let md = fs::metadata(&mcr).unwrap();
            assert_eq!((md.uid(), md.gid()), (1000, 1000), "owner lost on save");
        }
        assert_eq!(
            get_attr(&mcr, NAME).as_deref(),
            Some(b"keep-me".as_slice()),
            "xattr lost across .mcr save"
        );
        #[cfg(target_os = "linux")]
        {
            assert!(
                get_attr(&mcr, "system.posix_acl_access").is_some(),
                "POSIX ACL lost across .mcr save"
            );
            assert_eq!(
                get_attr(&mcr, "user.openrecorder_test_binary").as_deref(),
                Some(b"\x00\xff\x01".as_slice()),
                "binary xattr mangled across .mcr save"
            );
            assert_eq!(
                get_attr(&mcr, "user.openrecorder_test_empty").as_deref(),
                Some(b"".as_slice()),
                "empty xattr lost across .mcr save"
            );
            use std::os::unix::fs::PermissionsExt;
            // When the setup chown landed, the file is other-owned
            // and the save goes in place (never replace another
            // user's inode): owner/xattrs/ACL above are preserved
            // by construction, but the kernel clears setgid on the
            // in-place write — exactly what a truncating writer
            // would do to the same file. Unchowned, the rename
            // path must restore the exact pre-save mode.
            let expected_mode = if chowned {
                pre_save_mode & !0o2000
            } else {
                pre_save_mode
            };
            assert_eq!(
                fs::metadata(&mcr).unwrap().permissions().mode() & 0o7777,
                expected_mode,
                "setgid/mode lost across .mcr save"
            );
        }

        // App-private JSON store.
        let store = dir.join("settings.json");
        fs::write(&store, "{}").unwrap();
        set_attr(&store, NAME, b"store-tag");
        write_json_atomic(&store, "{\"a\":1}").unwrap();
        assert_eq!(
            get_attr(&store, NAME).as_deref(),
            Some(b"store-tag".as_slice()),
            "xattr lost across store save"
        );

        // No previous file: save still works, nothing to copy.
        let fresh = dir.join("fresh.mcr");
        write_file_atomic(&fresh, b"hi").unwrap();
        assert_eq!(fs::read_to_string(&fresh).unwrap(), "hi");
        // Attribute copy against a missing source is a no-op, never
        // a save failure.
        copy_file_attributes_best_effort(&dir.join("missing"), &fresh);
    }

    /// Degrade pin: when the destination filesystem refuses xattrs
    /// outright (procfs here; a FAT/exFAT user directory in the
    /// wild), the attribute copy logs and returns — it must never
    /// panic or turn into a save failure, and the source file keeps
    /// its attributes untouched.
    #[cfg(target_os = "linux")]
    #[test]
    fn attribute_copy_degrades_on_xattrless_destination() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let dir = temp_file("atomic-xattr-degrade")
            .parent()
            .unwrap()
            .to_path_buf();
        let src = dir.join("tagged.mcr");
        fs::write(&src, "old").unwrap();
        let csrc = CString::new(src.as_os_str().as_bytes()).unwrap();
        let cname = CString::new("user.openrecorder_test_tag").unwrap();
        let rc = unsafe {
            libc::setxattr(
                csrc.as_ptr(),
                cname.as_ptr(),
                b"keep-me".as_ptr() as *const libc::c_void,
                7,
                0,
            )
        };
        assert_eq!(rc, 0, "setxattr: {}", io::Error::last_os_error());
        copy_file_attributes_best_effort(&src, Path::new("/proc/self/status"));
        let mut buf = vec![0u8; 64];
        let n = unsafe {
            libc::getxattr(
                csrc.as_ptr(),
                cname.as_ptr(),
                buf.as_mut_ptr() as *mut libc::c_void,
                buf.len(),
            )
        };
        assert_eq!(&buf[..n as usize], b"keep-me", "source xattr disturbed");
        // And a full save onto such a destination shape still works
        // through the normal path (fresh file, nothing to preserve).
        let fresh = dir.join("fresh.mcr");
        write_file_atomic(&fresh, b"hi").unwrap();
        assert_eq!(fs::read_to_string(&fresh).unwrap(), "hi");
    }

    #[cfg(unix)]
    #[test]
    fn write_file_atomic_readonly_errors_and_hardlink_writes_in_place() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_file("atomic-readonly").parent().unwrap().to_path_buf();
        let ro = dir.join("ro.mcr");
        fs::write(&ro, "keep").unwrap();
        fs::set_permissions(&ro, fs::Permissions::from_mode(0o444)).unwrap();
        let err = write_file_atomic(&ro, b"clobber").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(fs::read_to_string(&ro).unwrap(), "keep");
        fs::set_permissions(&ro, fs::Permissions::from_mode(0o644)).unwrap();

        // Hard-linked: rename would leave the other link on the old
        // content, so the write goes in place and both links agree.
        let a = dir.join("a.mcr");
        let b = dir.join("b.mcr");
        fs::write(&a, "one").unwrap();
        fs::hard_link(&a, &b).unwrap();
        write_file_atomic(&a, b"two").unwrap();
        assert_eq!(fs::read_to_string(&b).unwrap(), "two");
    }

    /// A destination retargeted/replaced while the tmp is being
    /// written must not report success for bytes that landed
    /// somewhere the spelled path no longer names (or clobber the
    /// replacement): the save refuses, both the old and new
    /// targets keep their bytes, and no tmp is orphaned. The
    /// injected tmp opener performs the swap mid-save, after the
    /// destination was resolved and stat-ed.
    #[cfg(unix)]
    #[test]
    fn write_file_atomic_refuses_destination_changed_mid_save() {
        let dir = temp_file("atomic-mid-save-change")
            .parent()
            .unwrap()
            .to_path_buf();
        let litter = |d: &Path| -> Vec<String> {
            fs::read_dir(d)
                .unwrap()
                .filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.contains(".tmp."))
                .collect()
        };
        // Run `save` with `swap` executed once, inside tmp creation.
        let save_with_swap = |path: &Path, swap: &dyn Fn()| {
            let swapped = std::cell::Cell::new(false);
            let opener = &mut |tmp: &Path, mode: u32| {
                if !swapped.replace(true) {
                    swap();
                }
                create_tmp_exclusive(tmp, mode)
            };
            write_file_atomic_with(path, b"new", opener)
        };

        // Symlink retargeted to another existing file mid-save.
        let a = dir.join("a.mcr");
        let b = dir.join("b.mcr");
        fs::write(&a, "old-a").unwrap();
        fs::write(&b, "keep-b").unwrap();
        let link = dir.join("link.mcr");
        std::os::unix::fs::symlink(&a, &link).unwrap();
        let err = save_with_swap(&link, &|| {
            fs::remove_file(&link).unwrap();
            std::os::unix::fs::symlink(&b, &link).unwrap();
        })
        .unwrap_err();
        assert!(err.to_string().contains("changed while saving"), "{err}");
        assert_eq!(fs::read_to_string(&a).unwrap(), "old-a");
        assert_eq!(fs::read_to_string(&b).unwrap(), "keep-b");
        assert_eq!(fs::read_link(&link).unwrap(), b);

        // Regular destination replaced by a symlink mid-save: the
        // link and its target survive, no success is reported for
        // a regular file silently substituted for the link.
        let victim = dir.join("victim.txt");
        fs::write(&victim, "keep-victim").unwrap();
        let dest = dir.join("dest.mcr");
        fs::write(&dest, "old-dest").unwrap();
        let err = save_with_swap(&dest, &|| {
            fs::remove_file(&dest).unwrap();
            std::os::unix::fs::symlink(&victim, &dest).unwrap();
        })
        .unwrap_err();
        assert!(err.to_string().contains("changed while saving"), "{err}");
        assert_eq!(fs::read_to_string(&victim).unwrap(), "keep-victim");
        assert!(fs::symlink_metadata(&dest)
            .unwrap()
            .file_type()
            .is_symlink());

        // Regular destination replaced by a new regular file
        // mid-save: the replacement is not clobbered.
        let dest2 = dir.join("dest2.mcr");
        fs::write(&dest2, "old").unwrap();
        let err = save_with_swap(&dest2, &|| {
            fs::remove_file(&dest2).unwrap();
            fs::write(&dest2, "replacement").unwrap();
        })
        .unwrap_err();
        assert!(err.to_string().contains("changed while saving"), "{err}");
        assert_eq!(fs::read_to_string(&dest2).unwrap(), "replacement");

        // A hard link added mid-save: renaming would strand the
        // new name on the old bytes, so refuse (a retry writes in
        // place and both names agree).
        let dest3 = dir.join("dest3.mcr");
        let alias = dir.join("alias3.mcr");
        fs::write(&dest3, "old").unwrap();
        let err = save_with_swap(&dest3, &|| {
            fs::hard_link(&dest3, &alias).unwrap();
        })
        .unwrap_err();
        assert!(err.to_string().contains("changed while saving"), "{err}");
        assert_eq!(fs::read_to_string(&dest3).unwrap(), "old");
        assert_eq!(fs::read_to_string(&alias).unwrap(), "old");

        // Parent-directory link retargeted mid-save: nothing is
        // created in the new directory, the old file is untouched,
        // and the tmp staged in the old directory is removed (not
        // orphaned where the spelled cleanup path no longer
        // reaches).
        let real1 = dir.join("real1");
        let real2 = dir.join("real2");
        fs::create_dir_all(&real1).unwrap();
        fs::create_dir_all(&real2).unwrap();
        fs::write(real1.join("macro.mcr"), "old").unwrap();
        let linkdir = dir.join("linkdir");
        std::os::unix::fs::symlink(&real1, &linkdir).unwrap();
        let err = save_with_swap(&linkdir.join("macro.mcr"), &|| {
            fs::remove_file(&linkdir).unwrap();
            std::os::unix::fs::symlink(&real2, &linkdir).unwrap();
        })
        .unwrap_err();
        assert!(err.to_string().contains("changed while saving"), "{err}");
        assert_eq!(fs::read_to_string(real1.join("macro.mcr")).unwrap(), "old");
        assert!(!real2.join("macro.mcr").exists());
        assert!(litter(&real1).is_empty(), "tmp orphaned: {:?}", litter(&real1));
        assert!(litter(&real2).is_empty(), "tmp litter: {:?}", litter(&real2));

        // A file appearing at a previously missing destination
        // mid-save is not clobbered either.
        let appeared = dir.join("appeared.mcr");
        let err = save_with_swap(&appeared, &|| {
            fs::write(&appeared, "someone else").unwrap();
        })
        .unwrap_err();
        assert!(err.to_string().contains("changed while saving"), "{err}");
        assert_eq!(fs::read_to_string(&appeared).unwrap(), "someone else");

        // A symlink to a directory is refused outright (never
        // renamed over, never written through), directory intact.
        let dir_link = dir.join("dirlink.mcr");
        std::os::unix::fs::symlink(&real1, &dir_link).unwrap();
        let err = write_file_atomic(&dir_link, b"new").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(real1.is_dir());
        assert!(litter(&dir).is_empty(), "tmp litter: {:?}", litter(&dir));
    }

    /// Read-only DIRECTORY, writable existing file: the tmp sibling
    /// cannot be created, but an in-place write (what the original
    /// `StreamWriter` always did, and what the hardlink branch above
    /// already accepts) succeeds. Save must not fail outright.
    /// Simulated via the injected opener — chmod cannot reproduce a
    /// read-only directory for a root test process.
    #[test]
    fn write_file_atomic_falls_back_in_place_when_tmp_create_denied() {
        let dir = temp_file("atomic-ro-dir").parent().unwrap().to_path_buf();
        let path = dir.join("macro.mcr");
        fs::write(&path, "old").unwrap();
        let denied = &mut |_: &Path, _: u32| {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "read-only directory",
            ))
        };
        write_file_atomic_with(&path, b"new", denied).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "new");

        // No existing file to write in place: the denial stands and
        // nothing is created.
        let missing = dir.join("missing.mcr");
        let err = write_file_atomic_with(&missing, b"new", denied).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert!(!missing.exists());

        // A non-permission tmp failure (full disk, quota) must NOT
        // silently degrade to a truncating in-place write.
        let full = &mut |_: &Path, _: u32| {
            Err(io::Error::new(
                io::ErrorKind::StorageFull,
                "no space left on device",
            ))
        };
        let err = write_file_atomic_with(&path, b"clobber", full).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::StorageFull);
        assert_eq!(fs::read_to_string(&path).unwrap(), "new");
    }

    /// Rename can be denied after the tmp was created and synced
    /// (directory permission changed mid-save, destination locked on
    /// Windows): with a writable existing file the save must fall
    /// back in place like the read-only-directory case instead of
    /// failing outright. A non-permission rename failure must NOT
    /// degrade to a truncating write.
    #[test]
    fn write_file_atomic_falls_back_in_place_when_rename_denied() {
        let dir = temp_file("atomic-rename-denied")
            .parent()
            .unwrap()
            .to_path_buf();
        let path = dir.join("macro.mcr");
        fs::write(&path, "old").unwrap();
        let denied = &mut |_: &Path, _: &Path| {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "rename denied",
            ))
        };
        write_file_atomic_with_rename(&path, b"new", &mut create_tmp_exclusive, denied).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "new");
        let litter: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(litter.is_empty(), "tmp litter left behind: {litter:?}");

        // No existing file: nothing to write in place, denial stands.
        let missing = dir.join("missing.mcr");
        let err =
            write_file_atomic_with_rename(&missing, b"new", &mut create_tmp_exclusive, denied)
                .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert!(!missing.exists());

        // Non-permission rename failure: no truncating fallback.
        let cross = &mut |_: &Path, _: &Path| {
            Err(io::Error::new(
                io::ErrorKind::CrossesDevices,
                "cross-device",
            ))
        };
        let err =
            write_file_atomic_with_rename(&path, b"clobber", &mut create_tmp_exclusive, cross)
                .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::CrossesDevices);
        assert_eq!(fs::read_to_string(&path).unwrap(), "new");
    }

    /// Same rename-denied fallback for the JSON stores: an existing
    /// regular store file is rewritten in place instead of the save
    /// failing. A symlinked destination must NOT fall back (the
    /// in-place write would clobber the link target the rename was
    /// meant to replace, e.g. a planted `.bak` symlink).
    #[cfg(unix)]
    #[test]
    fn atomic_replace_falls_back_in_place_when_rename_denied() {
        let dir = temp_file("atomic-json-rename-denied")
            .parent()
            .unwrap()
            .to_path_buf();
        let store = dir.join("settings.json");
        fs::write(&store, "{\"a\":1}").unwrap();
        let denied = &mut |_: &Path, _: &Path| {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "rename denied",
            ))
        };
        atomic_replace_with_rename(&store, b"{\"a\":2}", 0o600, true, denied).unwrap();
        assert_eq!(fs::read_to_string(&store).unwrap(), "{\"a\":2}");
        // The pre-existing file was created loose (umask); the
        // in-place fallback tightens it to the replacement mode.
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&store).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let victim = dir.join("victim.txt");
        fs::write(&victim, "keep me").unwrap();
        let link = dir.join("license.json.bak");
        std::os::unix::fs::symlink(&victim, &link).unwrap();
        let err = atomic_replace_with_rename(&link, b"clobber", 0o600, false, denied).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(fs::read_to_string(&victim).unwrap(), "keep me");
    }

    /// A crash/kill between tmp creation and rename orphans
    /// `<name>.tmp.<pid>.<counter>.<nanos>` in the config dir
    /// forever. The startup sweep removes only files matching that
    /// exact scheme (or the `.snap` snapshot scheme), older than
    /// the threshold, from another, now-dead process; fresh tmp
    /// files (a concurrent writer), this process's own, a still-
    /// live writer's (its snapshot mtime freezes before the
    /// overwrite it protects starts, so stamp+mtime alone would
    /// delete a live rollback snapshot mid-copy), a pid-0 stamp
    /// (never a writer), and unrelated user files stay.
    #[test]
    fn sweep_orphan_tmp_files_removes_only_stale_foreign_tmp() {
        let dir = temp_file("orphan-sweep").parent().unwrap().to_path_buf();
        let now_nanos: u128 = 1_800_000_000_000_000_000;
        let hour: u128 = 3_600_000_000_000;
        let stale = dir.join(format!(
            "settings.json.tmp.4242.1a.{}",
            now_nanos - 2 * hour
        ));
        let stale_snap = dir.join(format!(
            "settings.json.snap.4242.1e.{}",
            now_nanos - 2 * hour
        ));
        let live_writer = dir.join(format!(
            "settings.json.snap.4243.1f.{}",
            now_nanos - 2 * hour
        ));
        let pid_zero = dir.join(format!("settings.json.tmp.0.20.{}", now_nanos - 2 * hour));
        let fresh = dir.join(format!(
            "settings.json.tmp.4242.1b.{}",
            now_nanos - hour / 2
        ));
        let own = dir.join(format!(
            "settings.json.tmp.{}.1c.{}",
            std::process::id(),
            now_nanos - 2 * hour
        ));
        let user = dir.join("notes.tmp.4242.1d.notanumber");
        let plain = dir.join("settings.json");
        for p in [
            &stale,
            &stale_snap,
            &live_writer,
            &pid_zero,
            &fresh,
            &own,
            &user,
            &plain,
        ] {
            fs::write(p, "x").unwrap();
        }
        // The sweep also requires a stale mtime (a still-streaming
        // writer keeps it fresh); age the stale candidates' mtimes
        // to match their name stamps.
        for p in [&stale, &stale_snap, &live_writer, &pid_zero] {
            fs::OpenOptions::new()
                .write(true)
                .open(p)
                .unwrap()
                .set_modified(
                    std::time::UNIX_EPOCH
                        + std::time::Duration::from_nanos((now_nanos - 2 * hour) as u64),
                )
                .unwrap();
        }
        // Injected liveness: only pid 4243 is alive, so the result
        // does not depend on which pids exist on the test machine.
        let removed = sweep_orphan_tmp_files_filtered(&dir, None, now_nanos, &|pid| pid == 4243);
        assert_eq!(removed, 2);
        assert!(!stale.exists());
        assert!(!stale_snap.exists());
        for p in [&live_writer, &pid_zero, &fresh, &own, &user, &plain] {
            assert!(p.exists(), "{} must survive the sweep", p.display());
        }
    }

    /// The sweep runs synchronously at startup (config dir) and
    /// before saves/compiles in arbitrary user directories, so a
    /// stuffed directory must not make it collect or scan an
    /// unbounded number of entries before it can decide anything.
    /// Past the entry cap the whole sweep is skipped — verdict
    /// independent of `read_dir` order, nothing deleted on a
    /// partial view (a symlink past the cap could name a
    /// candidate before it) — while a directory at the cap is
    /// swept exactly as before.
    #[test]
    fn sweep_orphan_tmp_files_skips_stuffed_directory_whole() {
        let now_nanos: u128 = 1_800_000_000_000_000_000;
        let hour: u128 = 3_600_000_000_000;
        // (filler count, expected removals): orphan + filler is
        // the directory size, so 4095 filler sits exactly at the
        // 4096-entry cap and 4096 filler is one past it.
        for (name, filler, expected) in [
            ("orphan-sweep-at-cap", 4095usize, 1usize),
            ("orphan-sweep-over-cap", 4096usize, 0usize),
        ] {
            let dir = temp_file(name).parent().unwrap().to_path_buf();
            let stale = dir.join(format!(
                "settings.json.tmp.4242.1a.{}",
                now_nanos - 2 * hour
            ));
            fs::write(&stale, "x").unwrap();
            fs::OpenOptions::new()
                .write(true)
                .open(&stale)
                .unwrap()
                .set_modified(
                    std::time::UNIX_EPOCH
                        + std::time::Duration::from_nanos((now_nanos - 2 * hour) as u64),
                )
                .unwrap();
            for i in 0..filler {
                fs::File::create(dir.join(format!("filler-{i}"))).unwrap();
            }
            let removed =
                sweep_orphan_tmp_files_filtered(&dir, None, now_nanos, &|_| false);
            assert_eq!(removed, expected, "{name}");
            assert_eq!(stale.exists(), expected == 0, "{name}");
            let _ = fs::remove_dir_all(&dir);
        }
    }

    /// The liveness probe itself: this process is alive, pid 0 is
    /// never a writer. (A definitely-dead pid cannot be named
    /// reliably — it may be reused — so dead-pid sweeping is
    /// covered through the injected predicate above.)
    #[test]
    fn pid_is_alive_probes_self_and_zero() {
        assert!(pid_is_alive(std::process::id()));
        assert!(!pid_is_alive(0));
    }

    /// Pin the documented no-auto-restore limit: a `.snap` orphan
    /// proves it holds the destination's OLD content, but the
    /// destination may be torn, may hold the crashed write's
    /// completed new content, or may hold a later user edit —
    /// name/stamp/mtime cannot tell those apart, so neither the
    /// loader nor the sweep may roll the destination back to the
    /// snapshot. The orphan survives as a manual-salvage copy
    /// until the stale sweep reclaims it; the destination bytes
    /// are never touched by either.
    #[test]
    fn orphan_snapshot_is_salvage_only_not_auto_restored() {
        let dir = temp_file("orphan-snap-no-restore")
            .parent()
            .unwrap()
            .to_path_buf();
        let now_nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let hour: u128 = 3_600_000_000_000;
        // Destination holds content newer than the snapshot (a
        // completed write or a later edit — indistinguishable from
        // a torn splice by metadata alone).
        let dest = dir.join("macro.mcr");
        fs::write(&dest, "newer-content").unwrap();
        let snap = dir.join(format!("macro.mcr.snap.4242.1a.{}", now_nanos - 2 * hour));
        fs::write(&snap, "old-content").unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&snap)
            .unwrap()
            .set_modified(
                std::time::UNIX_EPOCH
                    + std::time::Duration::from_nanos((now_nanos - 2 * hour) as u64),
            )
            .unwrap();

        // Reading the destination does not restore (or sweep) it.
        assert_eq!(read_store_text(&dest).unwrap(), "newer-content");
        assert!(snap.exists(), "read must not sweep the salvage copy");

        // The stale sweep reclaims the orphan but still does not
        // roll the destination back.
        let removed = sweep_orphan_tmp_files_filtered(
            &dir,
            Some(std::ffi::OsStr::new("macro.mcr")),
            now_nanos,
            &|_| false,
        );
        assert_eq!(removed, 1);
        assert!(!snap.exists());
        assert_eq!(fs::read_to_string(&dest).unwrap(), "newer-content");
    }

    /// Orphans in arbitrary user directories (macro save, COPY FILE,
    /// compile output) are swept only for the destination being
    /// written again: a stale foreign tmp of the same file goes,
    /// while a stale tmp of a DIFFERENT file, a same-file tmp whose
    /// mtime is still fresh (a writer streaming for over an hour),
    /// and unrelated user files stay. The next atomic write to the
    /// destination performs the sweep opportunistically.
    #[test]
    fn sweep_orphan_tmp_files_for_only_same_destination() {
        let dir = temp_file("orphan-sweep-for")
            .parent()
            .unwrap()
            .to_path_buf();
        let now_nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let hour: u128 = 3_600_000_000_000;
        let age_mtime = |path: &Path, nanos_ago: u128| {
            fs::OpenOptions::new()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(
                    std::time::UNIX_EPOCH
                        + std::time::Duration::from_nanos((now_nanos - nanos_ago) as u64),
                )
                .unwrap();
        };
        let dest = dir.join("macro.mcr");
        fs::write(&dest, "old").unwrap();
        let orphan = dir.join(format!("macro.mcr.tmp.4242.1a.{}", now_nanos - 2 * hour));
        let streaming = dir.join(format!("macro.mcr.tmp.4242.1b.{}", now_nanos - 2 * hour));
        let other = dir.join(format!("other.mcr.tmp.4242.1c.{}", now_nanos - 2 * hour));
        let user = dir.join("macro.mcr.tmp.notes");
        for p in [&orphan, &streaming, &other, &user] {
            fs::write(p, "x").unwrap();
        }
        age_mtime(&orphan, 2 * hour);
        age_mtime(&other, 2 * hour);
        // `streaming` keeps its fresh mtime despite the old stamp.
        // Injected dead-pid predicate: pid 4242 may exist on the
        // test machine, and a live writer's orphan must survive.
        assert_eq!(
            sweep_orphan_tmp_files_filtered(
                &dir,
                Some(std::ffi::OsStr::new("macro.mcr")),
                now_nanos,
                &|_| false
            ),
            1
        );
        assert!(!orphan.exists());
        for p in [&streaming, &other, &user, &dest] {
            assert!(p.exists(), "{} must survive the sweep", p.display());
        }

        // The atomic write itself sweeps a same-destination orphan
        // left in the user's directory by a crashed earlier save.
        let orphan2 = dir.join(format!("macro.mcr.tmp.4242.1d.{}", now_nanos - 2 * hour));
        fs::write(&orphan2, "x").unwrap();
        age_mtime(&orphan2, 2 * hour);
        write_file_atomic(&dest, b"new").unwrap();
        assert_eq!(fs::read_to_string(&dest).unwrap(), "new");
        // Swept unless pid 4242 happens to be a live process on
        // this machine, in which case keeping it is the point.
        assert_eq!(
            orphan2.exists(),
            pid_is_alive(4242),
            "write must sweep its own orphan (unless its pid is live)"
        );
        assert!(other.exists(), "other file's tmp is not ours to sweep");
    }

    /// Short staging orphans (near-limit destination names) carry
    /// the destination's name hash, so the per-destination sweep
    /// still recognises its own `.tmp`/`.snap` orphans — and
    /// only its own: another destination's short orphan (a
    /// different hash) survives the narrowed sweep and is
    /// reclaimed by the unfiltered one.
    #[test]
    fn sweep_orphan_tmp_files_for_recognises_short_staging() {
        let dir = temp_file("orphan-sweep-short")
            .parent()
            .unwrap()
            .to_path_buf();
        let now_nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let hour: u128 = 3_600_000_000_000;
        let age_mtime = |path: &Path| {
            fs::OpenOptions::new()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(
                    std::time::UNIX_EPOCH
                        + std::time::Duration::from_nanos((now_nanos - 2 * hour) as u64),
                )
                .unwrap();
        };
        let name = format!("{}.mcr", "a".repeat(246));
        assert_eq!(name.len(), 250);
        let base = short_staging_base_for_name(std::ffi::OsStr::new(&name));
        let orphan_tmp = dir.join(format!("{base}.tmp.4242.1a.{}", now_nanos - 2 * hour));
        let orphan_snap = dir.join(format!("{base}.snap.4242.1b.{}", now_nanos - 2 * hour));
        let other = dir.join(format!(
            "{}.tmp.4242.1c.{}",
            short_staging_base_for_name(std::ffi::OsStr::new("other.mcr")),
            now_nanos - 2 * hour
        ));
        for p in [&orphan_tmp, &orphan_snap, &other] {
            fs::write(p, "x").unwrap();
            age_mtime(p);
        }
        assert_eq!(
            sweep_orphan_tmp_files_filtered(
                &dir,
                Some(std::ffi::OsStr::new(&name)),
                now_nanos,
                &|_| false
            ),
            2,
            "both short orphans of this destination swept"
        );
        assert!(!orphan_tmp.exists());
        assert!(!orphan_snap.exists());
        assert!(other.exists(), "another destination's short orphan stays");

        assert_eq!(
            sweep_orphan_tmp_files_filtered(&dir, None, now_nanos, &|_| false),
            1,
            "unfiltered sweep recognises the short shape too"
        );
        assert!(!other.exists());
    }

    /// Before the short staging base carried the destination
    /// hash, the guarded UI save staged a near-limit destination
    /// under the plain fixed `.omr-save.tmp.…` sibling. A crash
    /// orphan in that legacy shape names no destination, so the
    /// per-destination sweep must still reclaim it (under the
    /// same dead-pid/age/mtime guards) or it litters the user's
    /// directory forever; a legacy-shaped `.snap` was never
    /// minted and stays untouched, as does a fresh-mtime legacy
    /// tmp a live writer may still rename.
    #[test]
    fn sweep_orphan_tmp_files_for_recognises_legacy_short_staging() {
        let dir = temp_file("orphan-sweep-legacy-short")
            .parent()
            .unwrap()
            .to_path_buf();
        let now_nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let hour: u128 = 3_600_000_000_000;
        let age_mtime = |path: &Path| {
            fs::OpenOptions::new()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(
                    std::time::UNIX_EPOCH
                        + std::time::Duration::from_nanos((now_nanos - 2 * hour) as u64),
                )
                .unwrap();
        };
        let legacy = dir.join(format!(".omr-save.tmp.4242.1a.{}", now_nanos - 2 * hour));
        let legacy_snap = dir.join(format!(".omr-save.snap.4242.1b.{}", now_nanos - 2 * hour));
        let legacy_fresh = dir.join(format!(".omr-save.tmp.4242.1c.{}", now_nanos - 2 * hour));
        for p in [&legacy, &legacy_snap, &legacy_fresh] {
            fs::write(p, "x").unwrap();
        }
        age_mtime(&legacy);
        age_mtime(&legacy_snap);
        // `legacy_fresh` keeps its fresh mtime despite the old stamp.
        assert_eq!(
            sweep_orphan_tmp_files_filtered(
                &dir,
                Some(std::ffi::OsStr::new("macro.mcr")),
                now_nanos,
                &|_| false
            ),
            1,
            "the legacy short-staging orphan is reclaimed"
        );
        assert!(!legacy.exists());
        assert!(
            legacy_snap.exists(),
            "no legacy .snap shape was ever minted"
        );
        assert!(
            legacy_fresh.exists(),
            "fresh mtime is not proof of orphanhood"
        );
    }

    /// A destination whose file name is not UTF-8 must not
    /// disable the per-destination sweep: its own long-shape
    /// and short-hash orphans and the legacy plain
    /// `.omr-save.tmp.…` orphan are reclaimed under the same
    /// dead-pid/age/mtime guards, while another non-UTF-8
    /// destination's orphan, a name that only matches through
    /// lossy conversion, a legacy `.snap` (never minted), a
    /// fresh-mtime legacy tmp and a live writer's legacy tmp
    /// all stay. The unfiltered sweep likewise recognises the
    /// exact shape under a non-UTF-8 name.
    #[cfg(unix)]
    #[test]
    fn sweep_orphan_tmp_files_for_non_utf8_destination() {
        use std::os::unix::ffi::OsStrExt;
        let dir = temp_file("orphan-sweep-non-utf8")
            .parent()
            .unwrap()
            .to_path_buf();
        let now_nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let hour: u128 = 3_600_000_000_000;
        let stamp = now_nanos - 2 * hour;
        let age_mtime = |path: &Path| {
            fs::OpenOptions::new()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_nanos(stamp as u64))
                .unwrap();
        };
        let dest_name = std::ffi::OsStr::from_bytes(b"macro-\xff.mcr");
        let dest = dir.join(dest_name);
        fs::write(&dest, "old").unwrap();
        // Sibling name = raw destination bytes plus an ASCII
        // staging suffix, exactly as the atomic writer mints it.
        let sibling = |base: &[u8], suffix: String| -> PathBuf {
            let mut name = base.to_vec();
            name.extend_from_slice(suffix.as_bytes());
            dir.join(std::ffi::OsStr::from_bytes(&name))
        };
        let own_long = sibling(b"macro-\xff.mcr", format!(".tmp.4242.1a.{stamp}"));
        let own_snap = sibling(b"macro-\xff.mcr", format!(".snap.4242.1b.{stamp}"));
        let own_short = dir.join(format!(
            "{}.tmp.4242.1c.{stamp}",
            short_staging_base_for(&dest)
        ));
        let legacy = dir.join(format!(".omr-save.tmp.4242.1d.{stamp}"));
        let other = sibling(b"macro-\xfe.mcr", format!(".tmp.4242.1e.{stamp}"));
        // The UTF-8 replacement character: what a lossy
        // conversion of the destination name would produce.
        // Its orphan is a different file's and must stay.
        let lossy_lookalike = dir.join(format!("macro-\u{fffd}.mcr.tmp.4242.1f.{stamp}"));
        let legacy_snap = dir.join(format!(".omr-save.snap.4242.20.{stamp}"));
        let legacy_fresh = dir.join(format!(".omr-save.tmp.4242.21.{stamp}"));
        let legacy_live = dir.join(format!(".omr-save.tmp.4243.22.{stamp}"));
        let user = sibling(b"macro-\xff.mcr", ".tmp.notes".to_string());
        for path in [
            &own_long,
            &own_snap,
            &own_short,
            &legacy,
            &other,
            &lossy_lookalike,
            &legacy_snap,
            &legacy_fresh,
            &legacy_live,
            &user,
        ] {
            fs::write(path, "x").unwrap();
        }
        for path in [
            &own_long,
            &own_snap,
            &own_short,
            &legacy,
            &other,
            &lossy_lookalike,
            &legacy_snap,
            &legacy_live,
            &user,
        ] {
            age_mtime(path);
        }
        // `legacy_fresh` keeps its fresh mtime; pid 4243 is the
        // injected live writer.
        assert_eq!(
            sweep_orphan_tmp_files_filtered(&dir, Some(dest_name), now_nanos, &|pid| pid == 4243),
            4,
            "own long/snap/short orphans and the legacy orphan are reclaimed"
        );
        for path in [&own_long, &own_snap, &own_short, &legacy] {
            assert!(!path.exists(), "{} must be swept", path.display());
        }
        for path in [
            &other,
            &lossy_lookalike,
            &legacy_snap,
            &legacy_fresh,
            &legacy_live,
            &user,
            &dest,
        ] {
            assert!(path.exists(), "{} must survive the sweep", path.display());
        }

        // The public per-destination entry point reaches the
        // sweep for this destination too (it used to return
        // early on the non-UTF-8 name). Whether the planted
        // legacy orphan goes depends on pid 4242 being dead on
        // this machine, exactly as for a UTF-8 destination.
        let legacy2 = dir.join(format!(".omr-save.tmp.4242.23.{stamp}"));
        fs::write(&legacy2, "x").unwrap();
        age_mtime(&legacy2);
        let removed = sweep_orphan_tmp_files_for(&dest, now_nanos);
        // The still-planted legacy tmp stamped with the
        // injected-live pid goes too when that pid is really
        // dead on this machine.
        assert_eq!(
            removed,
            usize::from(!pid_is_alive(4242)) + usize::from(!pid_is_alive(4243))
        );
        assert_eq!(legacy2.exists(), pid_is_alive(4242));
        assert_eq!(legacy_live.exists(), pid_is_alive(4243));

        // The unfiltered sweep recognises the exact shape under
        // the remaining non-UTF-8 names as well (and the
        // `.omr-save.snap` shape, which only the narrowed sweep
        // refuses because no legacy snap was ever minted for a
        // destination).
        assert_eq!(
            sweep_orphan_tmp_files_filtered(&dir, None, now_nanos, &|pid| pid == 4243),
            3,
            "other, lossy-lookalike and legacy-snap orphans swept unfiltered"
        );
        assert!(!other.exists());
        assert!(!lossy_lookalike.exists());
        assert!(!legacy_snap.exists());
        for path in [&legacy_fresh, &user, &dest] {
            assert!(path.exists(), "{} must survive the sweep", path.display());
        }
        assert_eq!(legacy_live.exists(), pid_is_alive(4243));
    }

    /// The in-place fallback must refuse BEFORE touching the file
    /// when the growth plainly cannot fit (ENOSPC would otherwise
    /// tear the only copy), and proceed when it fits, when the new
    /// content shrinks, or when free space is unknown.
    #[test]
    fn check_space_for_in_place_refuses_unfittable_growth() {
        let err = check_space_for_in_place(Some(10), 100, Some(1_000)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::StorageFull);
        check_space_for_in_place(Some(900), 100, Some(1_000)).unwrap();
        check_space_for_in_place(Some(0), 100, Some(50)).unwrap();
        check_space_for_in_place(None, 100, Some(u64::MAX)).unwrap();
        check_space_for_in_place(Some(0), 100, None).unwrap();
    }

    /// A mid-write failure in the in-place fallback (ENOSPC the
    /// preflight could not foresee — another writer filled the
    /// disk, a quota, copy-on-write allocation) must restore the
    /// old content, not leave a torn new-prefix/old-tail mix. The
    /// growth tail is written before the old prefix is touched, so
    /// a failure there needs no snapshot; a failure overwriting the
    /// prefix rolls back to the in-memory snapshot.
    #[test]
    fn write_bytes_in_place_rolls_back_on_mid_write_failure() {
        let dir = temp_file("in-place-rollback")
            .parent()
            .unwrap()
            .to_path_buf();
        let path = dir.join("macro.mcr");
        let old = b"old-content-0123456789";
        let new = b"new-content-0123456789-and-a-growth-tail";
        fs::write(&path, old).unwrap();

        // Failure while writing the growth tail (first chunk): the
        // partial tail is truncated back off, old content whole.
        let fail_tail = &mut |file: &mut fs::File, chunk: &[u8]| {
            file.write_all(&chunk[..chunk.len() / 2])?;
            Err(io::Error::new(io::ErrorKind::StorageFull, "enospc"))
        };
        let err = write_bytes_in_place_with(&path, new, fail_tail).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::StorageFull);
        assert_eq!(fs::read(&path).unwrap(), old);

        // Failure halfway over the old prefix (second chunk, after
        // the tail landed): the snapshot restores the old content
        // and length exactly.
        let mut calls = 0;
        let fail_prefix = &mut |file: &mut fs::File, chunk: &[u8]| {
            calls += 1;
            if calls == 1 {
                return file.write_all(chunk);
            }
            file.write_all(&chunk[..chunk.len() / 2])?;
            Err(io::Error::new(io::ErrorKind::StorageFull, "enospc"))
        };
        let err = write_bytes_in_place_with(&path, new, fail_prefix).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::StorageFull);
        assert_eq!(fs::read(&path).unwrap(), old);

        // And a successful growing overwrite still lands exactly.
        write_bytes_in_place(&path, new).unwrap();
        assert_eq!(fs::read(&path).unwrap(), new);
    }

    /// Same rollback for COPY FILE's in-place fallback: a copy that
    /// fails halfway (ENOSPC, source dying mid-copy) restores the
    /// old destination instead of leaving a torn prefix; a
    /// successful in-place copy lands the source exactly, growing
    /// and shrinking.
    #[test]
    fn copy_in_place_rolls_back_on_mid_copy_failure() {
        let dir = temp_file("copy-in-place-rollback")
            .parent()
            .unwrap()
            .to_path_buf();
        let src = dir.join("src.dat");
        let dst = dir.join("dst.dat");
        let old = b"old-destination-content";
        let new = b"new-source-content-that-is-longer";
        fs::write(&src, new).unwrap();
        fs::write(&dst, old).unwrap();

        // Fail the prefix region (start == 0) after scribbling over
        // part of it; the growth tail region copies for real first.
        let fail_prefix =
            &mut |source: &mut fs::File, file: &mut fs::File, start: u64, end: u64| {
                if start == 0 {
                    file.seek(SeekFrom::Start(0))?;
                    file.write_all(b"TORN-TORN-TORN")?;
                    return Err(io::Error::new(io::ErrorKind::StorageFull, "enospc"));
                }
                copy_file_region(source, file, start, end)
            };
        let err = copy_in_place_with(&src, &dst, Some(new.len() as u64), fail_prefix).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::StorageFull);
        assert_eq!(fs::read(&dst).unwrap(), old);

        // Successful growing copy, then a shrinking one.
        copy_in_place(&src, &dst, Some(new.len() as u64)).unwrap();
        assert_eq!(fs::read(&dst).unwrap(), new);
        fs::write(&src, b"tiny").unwrap();
        copy_in_place(&src, &dst, Some(4)).unwrap();
        assert_eq!(fs::read(&dst).unwrap(), b"tiny");
    }

    /// Regression: the in-place rollback snapshot read the
    /// destination back with an unbounded `read_to_end`, trusting
    /// the length statted moments earlier. A destination swapped
    /// or grown between that stat and the snapshot — a sync tool
    /// or stray cleanup replacing it with a FIFO (or a symlink to
    /// one, or an endless device), or another writer appending
    /// without bound — blocked the save forever on the open/read
    /// or loaded the whole replacement into memory just to
    /// discard it for a length mismatch. The snapshot must judge
    /// only a regular file of exactly the statted length, read
    /// bounded to that length, and degrade to no snapshot
    /// (`None`) for anything else — including through the
    /// streamed fallback, which re-opens the same path.
    #[cfg(unix)]
    #[test]
    fn in_place_backup_does_not_block_on_swapped_fifo() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::FileTypeExt;
        let path = temp_file("in-place-backup-fifo");

        // Exact-length regular file still snapshots; grown or
        // shrunk since the stat is not a faithful copy.
        fs::write(&path, b"old!").unwrap();
        assert_eq!(read_in_place_backup(&path, 4).unwrap(), b"old!");
        assert!(read_in_place_backup(&path, 3).is_none(), "grown file");
        assert!(read_in_place_backup(&path, 5).is_none(), "shrunk file");

        // Swapped-in FIFO: both the in-memory read and the
        // streamed fallback must refuse promptly. Run on a thread
        // so a regression fails this test in seconds instead of
        // wedging the whole suite.
        fs::remove_file(&path).unwrap();
        let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o644) }, 0);
        let (tx, rx) = std::sync::mpsc::channel::<(bool, bool)>();
        let fifo = path.clone();
        std::thread::spawn(move || {
            let read_none = read_in_place_backup(&fifo, 4).is_none();
            let take_none = take_in_place_backup(&fifo, 4, 0, IN_PLACE_BACKUP_CAP).is_none();
            let _ = tx.send((read_none, take_none));
        });
        let (read_none, take_none) = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("in-place backup blocked on a swapped-in FIFO");
        assert!(read_none, "FIFO must not produce a memory snapshot");
        assert!(take_none, "FIFO must not produce any snapshot");
        assert!(
            fs::symlink_metadata(&path).unwrap().file_type().is_fifo(),
            "swapped-in FIFO must be left in place"
        );
    }

    /// Regression: `write_json_atomic`'s readability probe opened
    /// the destination with a plain blocking `File::open`,
    /// trusting the metadata judged moments earlier. A store
    /// swapped for a FIFO (or a symlink to one) between that
    /// check and the probe — a sync tool or stray cleanup racing
    /// a settings save — parked the save in `open` forever. The
    /// probe must refuse promptly (the save then refuses to
    /// overwrite, leaving the FIFO in place), while a readable
    /// regular file still probes readable and a missing path
    /// still probes unreadable.
    #[cfg(unix)]
    #[test]
    fn readability_probe_does_not_block_on_swapped_fifo() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::FileTypeExt;
        let path = temp_file("readability-probe-fifo");
        fs::write(&path, b"{\"a\":1}").unwrap();
        assert!(probe_existing_store_readable(&path), "regular file");
        assert!(
            !probe_existing_store_readable(&path.with_file_name("missing.json")),
            "missing path"
        );

        fs::remove_file(&path).unwrap();
        let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o644) }, 0);
        let (tx, rx) = std::sync::mpsc::channel::<bool>();
        let fifo = path.clone();
        std::thread::spawn(move || {
            let _ = tx.send(probe_existing_store_readable(&fifo));
        });
        let readable = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("readability probe blocked on a swapped-in FIFO");
        assert!(!readable, "FIFO must probe unreadable");
        assert!(
            fs::symlink_metadata(&path).unwrap().file_type().is_fifo(),
            "swapped-in FIFO must be left in place"
        );
    }

    /// Regression: the directory opens on the save path
    /// ([`sync_parent_dir`] after every atomic rename, and the
    /// config-dir heal/tighten opens) used a plain blocking
    /// `File::open`, trusting that the path still named the
    /// directory judged moments earlier. A parent/config
    /// directory swapped for a FIFO (or a symlink to one)
    /// between that judgement and the open — a sync tool or
    /// stray cleanup racing a settings/recent/license save —
    /// parked the save in `open` forever, after the rename had
    /// already landed. The sync must fail fast instead, while
    /// a real directory still syncs.
    #[cfg(unix)]
    #[test]
    fn parent_dir_sync_does_not_block_on_fifo_parent() {
        use std::os::unix::ffi::OsStrExt;
        let path = temp_file("parent-dir-sync-fifo");
        let dir = path.parent().unwrap().to_path_buf();
        sync_parent_dir(&path);
        fs::remove_dir_all(&dir).unwrap();
        let c_path = std::ffi::CString::new(dir.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o644) }, 0);
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        std::thread::spawn(move || {
            sync_parent_dir(&path);
            let _ = tx.send(());
        });
        rx.recv_timeout(std::time::Duration::from_secs(5))
            .expect("parent-dir sync blocked on a swapped-in FIFO");
    }

    /// A destination above the in-memory snapshot cap used to have
    /// no rollback at all: a mid-write failure left the torn prefix
    /// in place. It now streams the snapshot to a `.snap` sibling
    /// file (cap injected small here instead of a 32 MiB fixture) —
    /// distinct from the atomic writers' `.tmp` new-content
    /// siblings, so a crash-stranded orphan is identifiable as the
    /// old content — rolls back from it, and removes it on both
    /// the failure and the success path, for the byte writer and
    /// the COPY FILE writer.
    #[test]
    fn in_place_backup_streams_to_sibling_tmp_over_memory_cap() {
        let dir = temp_file("in-place-streamed-backup")
            .parent()
            .unwrap()
            .to_path_buf();
        let tmp_siblings = |dir: &Path| {
            fs::read_dir(dir)
                .unwrap()
                .flatten()
                .filter(|e| {
                    let name = e.file_name().to_string_lossy().into_owned();
                    name.contains(".tmp.") || name.contains(".snap.")
                })
                .count()
        };
        let old: Vec<u8> = (0..64u8).collect();
        let new: Vec<u8> = (0..96u8).map(|b| b ^ 0xFF).collect();

        // Byte writer: fail overwriting the prefix (second chunk,
        // after the growth tail landed) with the cap forced below
        // the old length so the snapshot must stream to a tmp file.
        let path = dir.join("big.mcr");
        fs::write(&path, &old).unwrap();
        let mut calls = 0;
        let mut snap_seen: Vec<String> = Vec::new();
        let fail_prefix = &mut |file: &mut fs::File, chunk: &[u8]| {
            calls += 1;
            if calls == 1 {
                // The snapshot sibling exists before the destination
                // is touched, under the `.snap` scheme.
                snap_seen = fs::read_dir(&dir)
                    .unwrap()
                    .flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .filter(|name| name.contains(".snap."))
                    .collect();
                return file.write_all(chunk);
            }
            file.write_all(&chunk[..chunk.len() / 2])?;
            Err(io::Error::new(io::ErrorKind::StorageFull, "enospc"))
        };
        let err = write_bytes_in_place_with_cap(&path, &new, fail_prefix, 8).unwrap_err();
        assert_eq!(
            snap_seen.len(),
            1,
            "one .snap sibling during write: {snap_seen:?}"
        );
        assert!(
            snap_seen[0].starts_with(&format!("big.mcr.snap.{}.", std::process::id())),
            "snapshot name carries destination + writer pid: {}",
            snap_seen[0]
        );
        assert_eq!(err.kind(), io::ErrorKind::StorageFull);
        assert_eq!(
            fs::read(&path).unwrap(),
            old,
            "streamed snapshot rolls back"
        );
        assert_eq!(
            tmp_siblings(&dir),
            0,
            "snapshot sibling removed after rollback"
        );

        // Success over the cap lands exactly and leaves no snapshot.
        write_bytes_in_place_with_cap(&path, &new, &mut |f, c| f.write_all(c), 8).unwrap();
        assert_eq!(fs::read(&path).unwrap(), new);
        assert_eq!(
            tmp_siblings(&dir),
            0,
            "snapshot sibling removed after success"
        );

        // COPY FILE writer: same streamed rollback.
        let src = dir.join("src.dat");
        let dst = dir.join("dst.dat");
        fs::write(&src, &new).unwrap();
        fs::write(&dst, &old).unwrap();
        let fail_prefix =
            &mut |source: &mut fs::File, file: &mut fs::File, start: u64, end: u64| {
                if start == 0 {
                    file.seek(SeekFrom::Start(0))?;
                    file.write_all(b"TORN-TORN-TORN")?;
                    return Err(io::Error::new(io::ErrorKind::StorageFull, "enospc"));
                }
                copy_file_region(source, file, start, end)
            };
        let err =
            copy_in_place_with_cap(&src, &dst, Some(new.len() as u64), fail_prefix, 8).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::StorageFull);
        assert_eq!(fs::read(&dst).unwrap(), old, "streamed snapshot rolls back");
        assert_eq!(
            tmp_siblings(&dir),
            0,
            "snapshot sibling removed after rollback"
        );
    }

    /// In-place overwrite replaces content exactly (no stale tail
    /// when shrinking) and the COPY fallback keeps the destination's
    /// permissions instead of stamping the source's over them.
    #[cfg(unix)]
    #[test]
    fn in_place_fallback_overwrites_exactly_and_keeps_dest_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_file("in-place-fallback")
            .parent()
            .unwrap()
            .to_path_buf();
        let path = dir.join("macro.mcr");
        fs::write(&path, "much longer old content").unwrap();
        write_bytes_in_place(&path, b"new").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "new");

        // Hard-linked destination forces copy_file_atomic in place;
        // fs::copy there would widen the private destination to the
        // source's mode.
        let src = dir.join("src.dat");
        let dst = dir.join("dst.dat");
        let dst_link = dir.join("dst-link.dat");
        fs::write(&src, "payload").unwrap();
        fs::set_permissions(&src, fs::Permissions::from_mode(0o644)).unwrap();
        fs::write(&dst, "secret").unwrap();
        fs::set_permissions(&dst, fs::Permissions::from_mode(0o600)).unwrap();
        fs::hard_link(&dst, &dst_link).unwrap();
        copy_file_atomic(&src, &dst).unwrap();
        assert_eq!(fs::read_to_string(&dst).unwrap(), "payload");
        assert_eq!(fs::read_to_string(&dst_link).unwrap(), "payload");
        assert_eq!(
            fs::metadata(&dst).unwrap().permissions().mode() & 0o777,
            0o600,
            "in-place copy must not widen destination permissions"
        );
    }

    /// The tmp sibling must be CREATED with the existing file's
    /// mode, not created `0666 & umask` and chmod-ed afterwards:
    /// permission checks happen at open, so another local user who
    /// opened the still-empty tmp in that window would keep read
    /// access to the private content written after the chmod.
    /// Deterministic via the injected opener, which records the
    /// requested mode and the tmp's on-disk mode at creation.
    #[cfg(unix)]
    #[test]
    fn write_file_atomic_tmp_created_with_existing_mode() {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let dir = temp_file("atomic-tmp-mode").parent().unwrap().to_path_buf();
        for (name, existing_mode, want_create) in [
            ("secret.mcr", Some(0o600), 0o600),
            ("shared.mcr", Some(0o640), 0o640),
            ("fresh.mcr", None, 0o666),
        ] {
            let path = dir.join(name);
            if let Some(mode) = existing_mode {
                fs::write(&path, "old").unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            }
            let mut seen: Option<(u32, u32)> = None;
            let opener = &mut |tmp: &Path, mode: u32| {
                let file = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(mode)
                    .open(tmp)?;
                let on_disk = fs::metadata(tmp).unwrap().permissions().mode() & 0o7777;
                seen = Some((mode, on_disk));
                Ok(file)
            };
            write_file_atomic_with(&path, b"new", opener).unwrap();
            let (requested, on_disk) = seen.expect("opener ran");
            assert_eq!(requested, want_create, "{name}: creation mode");
            // umask may only narrow the requested mode, never widen.
            assert_eq!(on_disk & !requested, 0, "{name}: tmp widened at create");
            if let Some(mode) = existing_mode {
                assert_eq!(
                    fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                    mode,
                    "{name}: final mode preserved"
                );
            }
        }
    }

    /// Child half of
    /// [`write_file_atomic_fresh_file_survives_extreme_umask`]:
    /// runs only when the parent test re-execs this binary with
    /// the target path and umask in the environment (umask is
    /// process-wide, so setting it in-process would race the
    /// parallel tests). Without the environment it is a no-op.
    #[cfg(unix)]
    #[test]
    fn extreme_umask_fresh_file_child() {
        let (Ok(path), Ok(mask)) = (
            std::env::var("OMR_FRESH_FILE_UMASK_CHILD_PATH"),
            std::env::var("OMR_FRESH_FILE_UMASK_CHILD_MASK"),
        ) else {
            return;
        };
        let mask = u32::from_str_radix(&mask, 8).unwrap();
        // SAFETY: umask has no preconditions; this process runs
        // only this test (the parent passes `--exact`).
        unsafe { libc::umask(mask as libc::mode_t) };
        write_file_atomic(Path::new(&path), b"DELAY : 1\n").unwrap();
    }

    /// A first save (no existing file) stages its tmp at
    /// `0666 & umask`, so under an extreme umask (`0777`, or
    /// `0277` stripping owner write) the landed macro was
    /// minted `0000`/`0400` — the save reported success, but
    /// the owner could not reopen (or re-save) their own file
    /// without chmod-ing by hand. Owner read/write must be
    /// restored on the freshly created file, while the
    /// group/other bits the umask allowed stay exactly as
    /// they are (a typical `0022` first save still lands
    /// `0644`, never widened or narrowed).
    #[cfg(unix)]
    #[test]
    fn write_file_atomic_fresh_file_survives_extreme_umask() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_file("atomic-fresh-umask")
            .parent()
            .unwrap()
            .to_path_buf();
        for (mask, want) in [(0o777u32, 0o600u32), (0o277, 0o600), (0o022, 0o644)] {
            let path = dir.join(format!("fresh-{mask:o}.mcr"));
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "settings_store::tests::extreme_umask_fresh_file_child",
                    "--nocapture",
                ])
                .env("OMR_FRESH_FILE_UMASK_CHILD_PATH", &path)
                .env("OMR_FRESH_FILE_UMASK_CHILD_MASK", format!("{mask:o}"))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "first save under umask {mask:o} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(fs::read(&path).unwrap(), b"DELAY : 1\n");
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                want,
                "fresh file mode under umask {mask:o}"
            );
        }
    }

    /// A private (0600) existing file must never have its new content
    /// sitting in a group/world-readable tmp sibling during the save.
    /// Poll the tmp sibling while a large write is in flight: every
    /// sample that already holds content must be owner-only. (The
    /// creation-mode test above pins the deterministic half; this
    /// poll is a timing-dependent guard, so never observing the tmp
    /// mid-write is not a failure.)
    #[cfg(unix)]
    #[test]
    fn write_file_atomic_tmp_never_exposes_private_content() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_file("atomic-private-tmp")
            .parent()
            .unwrap()
            .to_path_buf();
        let path = dir.join("secret.mcr");
        fs::write(&path, "old").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        // Large enough that write+sync spans many poll iterations,
        // small enough not to fill a tmpfs /tmp: the 128 MiB payload
        // this used to write was left behind in the temp dir, so a
        // few suite runs filled a 512 MiB /tmp and every later run
        // failed ENOSPC here (and in unrelated tests).
        let payload = vec![b'x'; 32 * 1024 * 1024];
        let mut saw_content = false;
        for _ in 0..5 {
            let writer_path = path.clone();
            let writer_payload = payload.clone();
            let writer =
                std::thread::spawn(move || write_file_atomic(&writer_path, &writer_payload));
            while !writer.is_finished() {
                if let Ok(entries) = fs::read_dir(&dir) {
                    for entry in entries.filter_map(|e| e.ok()) {
                        if !entry.file_name().to_string_lossy().contains(".tmp.") {
                            continue;
                        }
                        if let Ok(md) = entry.metadata() {
                            if md.len() > 0 {
                                saw_content = true;
                                assert_eq!(
                                    md.permissions().mode() & 0o077,
                                    0,
                                    "tmp sibling holding private content is \
                                     group/world-accessible: mode {:o}",
                                    md.permissions().mode() & 0o777
                                );
                            }
                        }
                    }
                }
                std::thread::yield_now();
            }
            writer.join().unwrap().unwrap();
            if saw_content {
                break;
            }
        }
        // No assert on saw_content: under parallel test load the
        // polling thread can be descheduled for the whole write,
        // which used to flake this test in full-suite runs. Any
        // sample that WAS observed already asserted owner-only.
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        // Don't leave the payload behind in the temp dir (see above).
        let _ = fs::remove_dir_all(&dir);
    }

    /// The in-place fallback keeps the read-only-FILE contract: a
    /// read-only existing file still errors `PermissionDenied` and
    /// keeps its bytes, even when tmp creation is also denied.
    #[cfg(unix)]
    #[test]
    fn write_file_atomic_in_place_fallback_keeps_readonly_file_denied() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_file("atomic-ro-both").parent().unwrap().to_path_buf();
        let ro = dir.join("ro.mcr");
        fs::write(&ro, "keep").unwrap();
        fs::set_permissions(&ro, fs::Permissions::from_mode(0o444)).unwrap();
        let denied = &mut |_: &Path, _: u32| {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "read-only directory",
            ))
        };
        let err = write_file_atomic_with(&ro, b"clobber", denied).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(fs::read_to_string(&ro).unwrap(), "keep");
        fs::set_permissions(&ro, fs::Permissions::from_mode(0o644)).unwrap();
    }

    /// A content writer that dies mid-stream (full disk, quota, a
    /// copy source that errors after a partial read) must leave the
    /// previous destination byte-for-byte intact and no tmp litter
    /// behind — the guarantee COPY FILE and Save both rely on.
    /// Fault-injected through the core's writer closure: a real
    /// ENOSPC needs a size-capped filesystem the test suite cannot
    /// assume.
    #[test]
    fn atomic_core_mid_write_failure_keeps_destination_and_cleans_tmp() {
        let dir = temp_file("atomic-mid-write")
            .parent()
            .unwrap()
            .to_path_buf();
        let path = dir.join("macro.mcr");
        fs::write(&path, "old content").unwrap();
        let err = write_file_atomic_core(
            &path,
            0o666,
            None,
            None,
            &mut create_tmp_exclusive,
            &mut |file| {
                file.write_all(b"torn prefix")?;
                Err(io::Error::new(
                    io::ErrorKind::StorageFull,
                    "no space left on device",
                ))
            },
            &mut |_| panic!("in-place fallback must not run on a write failure"),
            &mut |tmp, effective| fs::rename(tmp, effective),
            None,
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::StorageFull);
        assert_eq!(fs::read_to_string(&path).unwrap(), "old content");
        let litter: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(litter.is_empty(), "tmp litter left behind: {litter:?}");
    }

    /// `copy_file_atomic`: fresh destination takes the source's
    /// permissions (like `fs::copy`), an existing destination keeps
    /// its own, and a symlinked destination stays a symlink with
    /// the content landing on its target.
    #[cfg(unix)]
    #[test]
    fn copy_file_atomic_permissions_and_symlink() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_file("copy-atomic").parent().unwrap().to_path_buf();
        let src = dir.join("src.bin");
        fs::write(&src, b"payload").unwrap();
        fs::set_permissions(&src, fs::Permissions::from_mode(0o640)).unwrap();

        let fresh = dir.join("fresh.bin");
        copy_file_atomic(&src, &fresh).unwrap();
        assert_eq!(fs::read(&fresh).unwrap(), b"payload");
        assert_eq!(
            fs::metadata(&fresh).unwrap().permissions().mode() & 0o777,
            0o640
        );

        let existing = dir.join("existing.bin");
        fs::write(&existing, b"secret").unwrap();
        fs::set_permissions(&existing, fs::Permissions::from_mode(0o600)).unwrap();
        copy_file_atomic(&src, &existing).unwrap();
        assert_eq!(fs::read(&existing).unwrap(), b"payload");
        assert_eq!(
            fs::metadata(&existing).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let target = dir.join("target.bin");
        fs::write(&target, b"old").unwrap();
        let link = dir.join("link.bin");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        copy_file_atomic(&src, &link).unwrap();
        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read(&target).unwrap(), b"payload");
    }

    /// A hard-linked JSON store must be written in place: the
    /// tmp+rename replace swaps the inode, leaving the other link
    /// serving the stale store forever. The in-place write still
    /// tightens the mode to owner-only before truncating.
    #[cfg(unix)]
    #[test]
    fn write_json_atomic_hardlink_writes_in_place() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_file("atomic-json-hardlink")
            .parent()
            .unwrap()
            .to_path_buf();
        let a = dir.join("settings.json");
        let b = dir.join("settings-link.json");
        fs::write(&a, "{\"a\":1}").unwrap();
        fs::set_permissions(&a, fs::Permissions::from_mode(0o644)).unwrap();
        fs::hard_link(&a, &b).unwrap();
        write_json_atomic(&a, "{\"a\":2}").unwrap();
        assert_eq!(fs::read_to_string(&b).unwrap(), "{\"a\":2}");
        assert_eq!(
            fs::metadata(&b).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    /// `copy_file_atomic` onto the same inode (same path, symlink
    /// back to the source, hard link) is a no-op, never a
    /// truncate-then-read that empties the file. The COPY FILE
    /// command guards this too; the writer must not rely on it.
    #[cfg(unix)]
    #[test]
    fn copy_file_atomic_same_file_is_noop() {
        let dir = temp_file("copy-atomic-same")
            .parent()
            .unwrap()
            .to_path_buf();
        let src = dir.join("src.bin");
        fs::write(&src, b"payload").unwrap();
        copy_file_atomic(&src, &src).unwrap();
        assert_eq!(fs::read(&src).unwrap(), b"payload");

        let hard = dir.join("hard.bin");
        fs::hard_link(&src, &hard).unwrap();
        copy_file_atomic(&src, &hard).unwrap();
        assert_eq!(fs::read(&src).unwrap(), b"payload");
        assert_eq!(fs::read(&hard).unwrap(), b"payload");

        let link = dir.join("link.bin");
        std::os::unix::fs::symlink(&src, &link).unwrap();
        copy_file_atomic(&src, &link).unwrap();
        assert_eq!(fs::read(&src).unwrap(), b"payload");
    }

    /// A stop landing mid-copy aborts promptly instead of running
    /// to completion and overwriting the destination after the
    /// abort: the old destination stays byte-for-byte intact, no
    /// tmp litter remains, and the abort reports as not-completed
    /// rather than success or an IO error. The hard-linked
    /// destination takes the in-place fallback, where the abort
    /// must roll back through the snapshot instead of leaving a
    /// torn prefix.
    #[test]
    fn copy_file_atomic_stoppable_aborts_mid_copy() {
        use std::sync::atomic::AtomicUsize;
        let dir = temp_file("copy-atomic-stop")
            .parent()
            .unwrap()
            .to_path_buf();
        let src = dir.join("src.bin");
        // Several chunks, so the abort lands genuinely mid-stream.
        fs::write(&src, vec![b'n'; 2 * 1024 * 1024]).unwrap();
        let dst = dir.join("dst.bin");
        fs::write(&dst, b"old destination").unwrap();

        // Entry check + a couple of chunk checks pass, then stop.
        let checks = AtomicUsize::new(0);
        let completed =
            copy_file_atomic_stoppable(&src, &dst, &|| checks.fetch_add(1, Ordering::SeqCst) >= 3)
                .unwrap();
        assert!(!completed, "stopped copy must not report completion");
        assert_eq!(fs::read(&dst).unwrap(), b"old destination");
        let litter: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".tmp."))
            .collect();
        assert!(litter.is_empty(), "tmp litter after abort: {litter:?}");

        // A stop already set at entry copies nothing at all.
        let completed = copy_file_atomic_stoppable(&src, &dst, &|| true).unwrap();
        assert!(!completed);
        assert_eq!(fs::read(&dst).unwrap(), b"old destination");

        // Unstopped, the same copy completes.
        let completed = copy_file_atomic_stoppable(&src, &dst, &|| false).unwrap();
        assert!(completed);
        assert_eq!(fs::read(&dst).unwrap().len(), 2 * 1024 * 1024);

        // Hard-linked destination: in-place fallback + rollback.
        #[cfg(unix)]
        {
            let linked = dir.join("linked.bin");
            let alias = dir.join("alias.bin");
            fs::write(&linked, b"linked old content").unwrap();
            fs::hard_link(&linked, &alias).unwrap();
            let checks = AtomicUsize::new(0);
            let completed = copy_file_atomic_stoppable(&src, &linked, &|| {
                checks.fetch_add(1, Ordering::SeqCst) >= 3
            })
            .unwrap();
            assert!(!completed);
            assert_eq!(fs::read(&linked).unwrap(), b"linked old content");
            assert_eq!(fs::read(&alias).unwrap(), b"linked old content");
        }
    }

    /// A stop landing in the FINAL phase — after the stream has
    /// fully landed in the tmp sibling (or in place) but before
    /// the rename commits it — must still roll back: the old
    /// destination stays intact, no tmp litter remains, and the
    /// copy is not reported as completed. The stream polls used
    /// to be the last checks, so a stop pressed during the final
    /// `sync_all`/permissions/rename window committed the new
    /// content anyway. The counting predicate places the stop
    /// deterministically in that window: for a one-chunk source
    /// the entry check and the two stream polls (before the chunk
    /// read, before the EOF read) pass, and only a final-phase
    /// check can observe the stop.
    #[test]
    fn copy_file_atomic_stoppable_aborts_in_final_phase() {
        use std::sync::atomic::AtomicUsize;
        let dir = temp_file("copy-atomic-stop-final")
            .parent()
            .unwrap()
            .to_path_buf();
        let src = dir.join("src.bin");
        fs::write(&src, b"new").unwrap();
        let dst = dir.join("dst.bin");
        fs::write(&dst, b"old destination").unwrap();

        let checks = AtomicUsize::new(0);
        let completed =
            copy_file_atomic_stoppable(&src, &dst, &|| checks.fetch_add(1, Ordering::SeqCst) >= 3)
                .unwrap();
        assert!(
            !completed,
            "stop before the rename must not report completion"
        );
        assert_eq!(fs::read(&dst).unwrap(), b"old destination");
        let litter: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".tmp.") || name.contains(".snap."))
            .collect();
        assert!(litter.is_empty(), "tmp litter after abort: {litter:?}");

        // Hard-linked destination: the in-place fallback has no
        // rename, so its commit point is the return itself — a
        // stop landing after the last stream poll (entry, prefix
        // chunk, prefix EOF, grown-source probe) but before the
        // final length/sync settles must roll back through the
        // snapshot instead of counting as copied.
        #[cfg(unix)]
        {
            let linked = dir.join("linked.bin");
            let alias = dir.join("alias.bin");
            fs::write(&linked, b"linked old content").unwrap();
            fs::hard_link(&linked, &alias).unwrap();
            let checks = AtomicUsize::new(0);
            let completed = copy_file_atomic_stoppable(&src, &linked, &|| {
                checks.fetch_add(1, Ordering::SeqCst) >= 4
            })
            .unwrap();
            assert!(
                !completed,
                "stop in the in-place final phase must not report completion"
            );
            assert_eq!(fs::read(&linked).unwrap(), b"linked old content");
            assert_eq!(fs::read(&alias).unwrap(), b"linked old content");
        }
    }

    /// The rename is COPY FILE's commit point. A stop landing
    /// while a rename attempt fails (permission denied) must
    /// abort before the in-place fallback rewrites the
    /// destination; a stop landing only once the rename has
    /// succeeded is a completed copy and is never rolled back.
    #[test]
    fn copy_final_phase_rename_is_the_commit_point() {
        let dir = temp_file("copy-atomic-rename-commit")
            .parent()
            .unwrap()
            .to_path_buf();
        let dst = dir.join("dst.bin");
        fs::write(&dst, b"old destination").unwrap();

        // Rename denied with the stop already landed: no in-place
        // rewrite, old destination intact, no tmp litter.
        let stop_flag = AtomicBool::new(false);
        let aborted = AtomicBool::new(false);
        let mut in_place_ran = false;
        let err = write_file_atomic_core(
            &dst,
            0o666,
            None,
            Some(3),
            &mut create_tmp_exclusive,
            &mut |file| file.write_all(b"new"),
            &mut |_| {
                in_place_ran = true;
                Ok(())
            },
            &mut |_, _| {
                stop_flag.store(true, Ordering::SeqCst);
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "rename denied",
                ))
            },
            Some((&|| stop_flag.load(Ordering::SeqCst), &aborted)),
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);
        assert!(aborted.load(Ordering::SeqCst));
        assert!(!in_place_ran, "stopped copy must not fall back in place");
        assert_eq!(fs::read(&dst).unwrap(), b"old destination");

        // Stop lands only as the rename commits: completed copy.
        let stop_flag = AtomicBool::new(false);
        let aborted = AtomicBool::new(false);
        write_file_atomic_core(
            &dst,
            0o666,
            None,
            Some(3),
            &mut create_tmp_exclusive,
            &mut |file| file.write_all(b"new"),
            &mut |_| panic!("in-place fallback must not run"),
            &mut |tmp, effective| {
                let result = fs::rename(tmp, effective);
                stop_flag.store(true, Ordering::SeqCst);
                result
            },
            Some((&|| stop_flag.load(Ordering::SeqCst), &aborted)),
        )
        .unwrap();
        assert!(!aborted.load(Ordering::SeqCst));
        assert_eq!(fs::read(&dst).unwrap(), b"new");

        let litter: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".tmp."))
            .collect();
        assert!(litter.is_empty(), "tmp litter: {litter:?}");
    }

    /// An existing FIFO at the destination must be refused, not
    /// renamed over: the atomic writers would silently destroy
    /// the node and leave a regular file in its place.
    #[cfg(unix)]
    #[test]
    fn atomic_writers_refuse_non_regular_destination() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::FileTypeExt;
        let dir = temp_file("atomic-non-regular")
            .parent()
            .unwrap()
            .to_path_buf();
        let fifo = dir.join("pipe.mcr");
        let c_path = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o644) }, 0);

        let err = write_file_atomic(&fifo, b"clobber").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(fs::symlink_metadata(&fifo).unwrap().file_type().is_fifo());

        let src = dir.join("src.bin");
        fs::write(&src, b"payload").unwrap();
        let err = copy_file_atomic(&src, &fifo).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(fs::symlink_metadata(&fifo).unwrap().file_type().is_fifo());

        let err = write_json_atomic(&fifo, "{}").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(fs::symlink_metadata(&fifo).unwrap().file_type().is_fifo());
    }

    /// A non-regular COPY FILE source must be refused, not opened
    /// blindly: a FIFO swapped in after the command's stat parked
    /// the playback worker in `open` forever (stop cannot interrupt
    /// it), and a device like `/dev/zero` streamed without end into
    /// the destination tmp. The destination keeps its old bytes.
    #[cfg(unix)]
    #[test]
    fn copy_file_atomic_refuses_non_regular_source_without_blocking() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::FileTypeExt;
        let dir = temp_file("copy-non-regular-source")
            .parent()
            .unwrap()
            .to_path_buf();
        let fifo = dir.join("pipe-src.bin");
        let c_path = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o644) }, 0);
        let dst = dir.join("dst.bin");
        fs::write(&dst, b"old").unwrap();

        // Thread + timeout so a blocking open fails this test
        // instead of hanging the suite; opening a writer then
        // releases the parked reader for cleanup.
        let (tx, rx) = std::sync::mpsc::channel();
        let (src, out) = (fifo.clone(), dst.clone());
        let worker = std::thread::spawn(move || {
            let _ = tx.send(copy_file_atomic(&src, &out).map_err(|e| e.kind()));
        });
        let result = rx.recv_timeout(std::time::Duration::from_secs(5));
        if result.is_err() {
            let _writer = fs::OpenOptions::new().write(true).open(&fifo);
            drop(_writer);
            let _ = worker.join();
            panic!("copy from a FIFO source blocked instead of refusing it");
        }
        worker.join().unwrap();
        assert_eq!(result.unwrap(), Err(io::ErrorKind::InvalidInput));
        assert!(fs::symlink_metadata(&fifo).unwrap().file_type().is_fifo());
        assert_eq!(fs::read(&dst).unwrap(), b"old");

        // A character device is refused the same way (it used to
        // copy as an empty file, truncating the destination).
        let err = copy_file_atomic(Path::new("/dev/null"), &dst).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(fs::read(&dst).unwrap(), b"old");

        // The in-place fallback re-opens both ends by path, so a
        // FIFO swapped in at either end is refused there too
        // instead of parking the open (source) or streaming the
        // new bytes into a pipe (destination).
        let err = copy_in_place_with(&fifo, &dst, None, &mut |_, _, _, _| Ok(0)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(fs::read(&dst).unwrap(), b"old");
        let src = dir.join("src.bin");
        fs::write(&src, b"payload").unwrap();
        let err = copy_in_place_with(&src, &fifo, Some(7), &mut |_, _, _, _| Ok(0)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(fs::symlink_metadata(&fifo).unwrap().file_type().is_fifo());
        let err = write_bytes_in_place(&fifo, b"clobber").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(fs::symlink_metadata(&fifo).unwrap().file_type().is_fifo());
    }

    /// The non-regular refusal must also hold through a symlink (the
    /// save picker can hand back a link whose target is a FIFO or a
    /// device) and for a directory destination: resolving the link
    /// must not turn the refusal into a rename over the node, and
    /// the link itself stays a link.
    #[cfg(unix)]
    #[test]
    fn atomic_writers_refuse_symlink_to_non_regular_and_directory() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::FileTypeExt;
        let dir = temp_file("atomic-symlink-non-regular")
            .parent()
            .unwrap()
            .to_path_buf();
        let fifo = dir.join("pipe.mcr");
        let c_path = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o644) }, 0);
        let fifo_link = dir.join("link-to-pipe.mcr");
        std::os::unix::fs::symlink(&fifo, &fifo_link).unwrap();
        let err = write_file_atomic(&fifo_link, b"clobber").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(fs::symlink_metadata(&fifo_link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(fs::symlink_metadata(&fifo).unwrap().file_type().is_fifo());

        let device_link = dir.join("link-to-device.mcr");
        std::os::unix::fs::symlink("/dev/null", &device_link).unwrap();
        let err = write_file_atomic(&device_link, b"clobber").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(fs::symlink_metadata(&device_link)
            .unwrap()
            .file_type()
            .is_symlink());

        let err = write_file_atomic(&dir, b"clobber").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(dir.is_dir());
    }

    /// A macro owned by another user in a directory we can write
    /// (the shared-folder case): the tmp+rename replace would
    /// silently swap in a file WE own — the other user loses write
    /// access to their own macro, and when the file was not
    /// writable by us at all the save succeeds where a plain
    /// truncating writer would have raised PermissionDenied. Like
    /// the hard-link case the write must go in place, preserving
    /// inode and owner; a not-writable destination then errors
    /// from the in-place open instead of being clobbered.
    /// Setup needs privilege to chown away (and the assertion is
    /// the inode, which only the in-place path preserves), so
    /// unprivileged runs skip like the xattr/owner test above.
    #[cfg(unix)]
    #[test]
    fn write_file_atomic_other_owned_writes_in_place() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::MetadataExt;
        let dir = temp_file("atomic-other-owned")
            .parent()
            .unwrap()
            .to_path_buf();
        let shared = dir.join("shared.mcr");
        fs::write(&shared, "old").unwrap();
        let c_path = std::ffi::CString::new(shared.as_os_str().as_bytes()).unwrap();
        if unsafe { libc::chown(c_path.as_ptr(), 1000, 1000) } != 0 {
            return;
        }
        let ino_before = fs::metadata(&shared).unwrap().ino();
        write_file_atomic(&shared, b"new").unwrap();
        let md = fs::metadata(&shared).unwrap();
        assert_eq!(fs::read_to_string(&shared).unwrap(), "new");
        assert_eq!(md.ino(), ino_before, "other-owned file was replaced");
        assert_eq!((md.uid(), md.gid()), (1000, 1000), "owner lost on save");

        // Same through a symlink: the resolved target is written
        // in place and the link stays a link.
        let target = dir.join("target.mcr");
        fs::write(&target, "old").unwrap();
        let c_target = std::ffi::CString::new(target.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::chown(c_target.as_ptr(), 1000, 1000) }, 0);
        let link = dir.join("link.mcr");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let ino_before = fs::metadata(&target).unwrap().ino();
        write_file_atomic(&link, b"new").unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "new");
        assert_eq!(fs::metadata(&target).unwrap().ino(), ino_before);
        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
    }

    /// A JSON store owned by another user in a directory we can
    /// write (a shared config directory): the tmp+rename replace
    /// would swap in a file WE own at mode 0600, locking the owner
    /// out of their own store entirely, and would succeed even
    /// where the store was not writable by us. Like the macro
    /// writer the save must go in place, preserving inode, owner
    /// and the owner's chosen mode (tightening to 0600 is not ours
    /// to do on another user's file — it would cut off the very
    /// sharing the mode grants); a not-writable store then errors
    /// from the in-place open. Own stores keep the owner-only
    /// rename (pinned by `json_stores_are_owner_only_on_unix` and
    /// the hard-link test above). Setup needs privilege to chown
    /// away, so unprivileged runs skip like the macro test above.
    #[cfg(unix)]
    #[test]
    fn write_json_atomic_other_owned_writes_in_place() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = temp_file("atomic-json-other-owned")
            .parent()
            .unwrap()
            .to_path_buf();
        let chown_away = |path: &Path| {
            let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
            unsafe { libc::chown(c_path.as_ptr(), 1000, 1000) }
        };

        let shared = dir.join("settings.json");
        fs::write(&shared, "{\"a\":1}").unwrap();
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o664)).unwrap();
        if chown_away(&shared) != 0 {
            return;
        }
        let ino_before = fs::metadata(&shared).unwrap().ino();
        write_json_atomic(&shared, "{\"a\":2}").unwrap();
        let md = fs::metadata(&shared).unwrap();
        assert_eq!(fs::read_to_string(&shared).unwrap(), "{\"a\":2}");
        assert_eq!(md.ino(), ino_before, "other-owned store was replaced");
        assert_eq!((md.uid(), md.gid()), (1000, 1000), "owner lost on save");
        assert_eq!(
            md.permissions().mode() & 0o7777,
            0o664,
            "owner's mode must not be tightened on their file"
        );

        // Same through a symlink: the resolved target is written
        // in place and the link stays a link.
        let target = dir.join("real-license.json");
        fs::write(&target, "{\"a\":1}").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o660)).unwrap();
        assert_eq!(chown_away(&target), 0);
        let link = dir.join("license.json");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let ino_before = fs::metadata(&target).unwrap().ino();
        write_json_atomic(&link, "{\"a\":2}").unwrap();
        let md = fs::metadata(&target).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "{\"a\":2}");
        assert_eq!(md.ino(), ino_before);
        assert_eq!(md.permissions().mode() & 0o7777, 0o660);
        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());

        // Other-owned AND hard-linked: in place (both links see
        // the new store), still without tightening the mode.
        let a = dir.join("recent.json");
        let b = dir.join("recent-link.json");
        fs::write(&a, "[1]").unwrap();
        fs::set_permissions(&a, fs::Permissions::from_mode(0o664)).unwrap();
        fs::hard_link(&a, &b).unwrap();
        assert_eq!(chown_away(&a), 0);
        let ino_before = fs::metadata(&a).unwrap().ino();
        write_json_atomic(&a, "[2]").unwrap();
        assert_eq!(fs::read_to_string(&b).unwrap(), "[2]");
        let md = fs::metadata(&b).unwrap();
        assert_eq!(md.ino(), ino_before);
        assert_eq!(md.permissions().mode() & 0o7777, 0o664);

        // An other-owned `.bak` is never replaced, removed or
        // rewritten in place when a corrupt store is preserved:
        // their backup keeps its content/inode/owner/mode, and our
        // copy lands owner-only in the next slot of our own.
        let store = dir.join("launcher.json");
        fs::write(&store, "{corrupt").unwrap();
        let bak = dir.join("launcher.json.bak");
        fs::write(&bak, "stale backup").unwrap();
        fs::set_permissions(&bak, fs::Permissions::from_mode(0o664)).unwrap();
        assert_eq!(chown_away(&bak), 0);
        let ino_before = fs::metadata(&bak).unwrap().ino();
        preserve_corrupt_store(&store, StoreShape::Object);
        let md = fs::metadata(&bak).unwrap();
        assert_eq!(fs::read_to_string(&bak).unwrap(), "stale backup");
        assert_eq!(md.ino(), ino_before, "other-owned .bak was replaced");
        assert_eq!((md.uid(), md.gid()), (1000, 1000));
        assert_eq!(md.permissions().mode() & 0o7777, 0o664);
        let ours = dir.join("launcher.json.bak.1");
        assert_eq!(fs::read_to_string(&ours).unwrap(), "{corrupt");
        assert_eq!(
            fs::metadata(&ours).unwrap().permissions().mode() & 0o7777,
            0o600
        );
    }

    /// The owner decisions behind preserve-aside / backup slots /
    /// the overwrite guard, pinned at the pure layer: the
    /// unreadable-other-owned case cannot be staged in one
    /// process (chown needs privilege, and a privileged reader
    /// ignores mode bits), so the decision tables carry it and
    /// the integration tests below stage the over-cap twin.
    #[test]
    fn preserve_owner_decisions() {
        // Aside: only our own non-empty regular file moves.
        assert_eq!(
            aside_decision(false, false, true, 10),
            AsideDecision::RenameAside
        );
        // Other-owned regular / hard link (entry == target).
        assert_eq!(
            aside_decision(true, true, true, 10),
            AsideDecision::LeaveOtherOwned
        );
        // Our symlink to another user's file: moving the link
        // would abandon their store and mint ours in its place.
        assert_eq!(
            aside_decision(false, true, true, 10),
            AsideDecision::LeaveOtherOwned
        );
        // Another user's symlink to our file: their link stays.
        assert_eq!(
            aside_decision(true, false, true, 10),
            AsideDecision::LeaveOtherOwned
        );
        // Empty / non-regular: nothing to move, whoever owns it.
        assert_eq!(
            aside_decision(true, true, true, 0),
            AsideDecision::NothingToPreserve
        );
        assert_eq!(
            aside_decision(false, false, false, 10),
            AsideDecision::NothingToPreserve
        );

        // Backup slots: missing or our own regular/symlink only.
        assert!(bak_slot_usable(false, false, false));
        assert!(bak_slot_usable(true, false, true));
        // Other-owned regular / symlink / hard link: bypassed.
        assert!(!bak_slot_usable(true, true, true));
        // Non-regular node, ours or theirs: bypassed.
        assert!(!bak_slot_usable(true, false, false));
        assert!(!bak_slot_usable(true, true, false));

        // Overwrite guard: empty and readable-within-cap only.
        assert_eq!(
            existing_write_decision(0, None),
            ExistingWriteDecision::Allow
        );
        assert_eq!(
            existing_write_decision(10, Some(true)),
            ExistingWriteDecision::Allow
        );
        assert_eq!(
            existing_write_decision(10, Some(false)),
            ExistingWriteDecision::RefuseUnreadable
        );
        assert_eq!(
            existing_write_decision(MAX_STORE_BYTES + 1, Some(true)),
            ExistingWriteDecision::RefuseOverCap
        );
        assert_eq!(
            existing_write_decision(MAX_STORE_BYTES, Some(true)),
            ExistingWriteDecision::Allow
        );
    }

    /// Another user's unreadable/over-cap store must never be
    /// renamed aside (that steals their inode from its path and
    /// the save then mints a file of ours), and the save must
    /// refuse rather than overwrite bytes nobody loaded. Staged
    /// with the over-cap trigger, which fires regardless of the
    /// reader's privilege; the unreadable twin is pinned by
    /// `preserve_owner_decisions`. Setup needs privilege to
    /// chown away, so unprivileged runs skip.
    #[cfg(unix)]
    #[test]
    fn other_owned_over_cap_store_left_in_place_and_save_refused() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = temp_file("other-owned-over-cap")
            .parent()
            .unwrap()
            .to_path_buf();
        let chown_away = |path: &Path| {
            let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
            unsafe { libc::chown(c_path.as_ptr(), 1000, 1000) }
        };
        let make_over_cap = |path: &Path| {
            let file = fs::File::create(path).unwrap();
            file.set_len(MAX_STORE_BYTES + 1).unwrap();
            drop(file);
            // Writable by us: without the guard the in-place save
            // would happily destroy these unloaded bytes.
            fs::set_permissions(path, fs::Permissions::from_mode(0o666)).unwrap();
        };

        // Direct other-owned store.
        let store = dir.join("settings.json");
        make_over_cap(&store);
        if chown_away(&store) != 0 {
            return;
        }
        let ino_before = fs::metadata(&store).unwrap().ino();
        let err = save_settings_to(&store, &Settings::default()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        let md = fs::metadata(&store).unwrap();
        assert_eq!(md.ino(), ino_before, "other-owned store was moved");
        assert_eq!((md.uid(), md.gid()), (1000, 1000));
        assert_eq!(md.len(), MAX_STORE_BYTES + 1);
        assert!(!dir.join("settings.json.bak").exists());

        // Our symlink to another user's over-cap store: the link
        // is not renamed aside either, and the save refuses.
        let target = dir.join("real-recent.json");
        make_over_cap(&target);
        assert_eq!(chown_away(&target), 0);
        let link = dir.join("recent.json");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let ino_before = fs::metadata(&target).unwrap().ino();
        assert!(save_recent_files_to(&link, &["/a.mcr".into()]).is_err());
        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::metadata(&target).unwrap().ino(), ino_before);
        assert_eq!(fs::metadata(&target).unwrap().len(), MAX_STORE_BYTES + 1);
        assert!(!dir.join("recent.json.bak").exists());

        // Other-owned AND hard-linked over-cap store: neither
        // name is moved, both keep serving the original bytes.
        let a = dir.join("license.json");
        let b = dir.join("license-link.json");
        make_over_cap(&a);
        fs::hard_link(&a, &b).unwrap();
        assert_eq!(chown_away(&a), 0);
        let ino_before = fs::metadata(&a).unwrap().ino();
        assert!(save_license_to(
            &a,
            &LicenseRecord {
                email: "a@b.c".to_string(),
                code: "x".to_string(),
            }
        )
        .is_err());
        assert_eq!(fs::metadata(&a).unwrap().ino(), ino_before);
        assert_eq!(fs::metadata(&b).unwrap().ino(), ino_before);
        assert_eq!(fs::metadata(&b).unwrap().len(), MAX_STORE_BYTES + 1);
        assert!(!dir.join("license.json.bak").exists());
    }

    /// A `.bak` slot owned by another user — symlink or hard
    /// link — is never rename-replaced: their entry and its
    /// target/other link keep their content, and our preserved
    /// copy lands owner-only in `.bak.1`. The aside rename of
    /// our own over-cap store likewise bypasses an other-owned
    /// `.bak`. Setup needs privilege to chown away, so
    /// unprivileged runs skip.
    #[cfg(unix)]
    #[test]
    fn other_owned_bak_symlink_and_hardlink_bypassed_for_own_slot() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = temp_file("other-owned-bak-slots")
            .parent()
            .unwrap()
            .to_path_buf();
        let chown_away = |path: &Path| {
            let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
            unsafe { libc::chown(c_path.as_ptr(), 1000, 1000) }
        };
        let lchown_away = |path: &Path| {
            let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
            unsafe { libc::lchown(c_path.as_ptr(), 1000, 1000) }
        };

        // Other-owned symlink `.bak` pointing at a victim file:
        // neither the link nor the victim is touched.
        let store = dir.join("settings.json");
        fs::write(&store, "{corrupt").unwrap();
        let victim = dir.join("victim.txt");
        fs::write(&victim, "victim").unwrap();
        let bak = dir.join("settings.json.bak");
        std::os::unix::fs::symlink(&victim, &bak).unwrap();
        if lchown_away(&bak) != 0 {
            return;
        }
        preserve_corrupt_store(&store, StoreShape::Object);
        assert!(fs::symlink_metadata(&bak).unwrap().file_type().is_symlink());
        assert_eq!(fs::symlink_metadata(&bak).unwrap().uid(), 1000);
        assert_eq!(fs::read_to_string(&victim).unwrap(), "victim");
        let ours = dir.join("settings.json.bak.1");
        assert_eq!(fs::read_to_string(&ours).unwrap(), "{corrupt");
        assert_eq!(
            fs::metadata(&ours).unwrap().permissions().mode() & 0o7777,
            0o600
        );

        // Other-owned hard-linked `.bak`: the name is not stolen
        // and the other link keeps the stale content.
        let store = dir.join("recent.json");
        fs::write(&store, "[corrupt").unwrap();
        let bak = dir.join("recent.json.bak");
        let alias = dir.join("recent-alias.json");
        fs::write(&bak, "stale backup").unwrap();
        fs::hard_link(&bak, &alias).unwrap();
        assert_eq!(chown_away(&bak), 0);
        let ino_before = fs::metadata(&bak).unwrap().ino();
        preserve_corrupt_store(&store, StoreShape::Array);
        assert_eq!(fs::metadata(&bak).unwrap().ino(), ino_before);
        assert_eq!(fs::read_to_string(&bak).unwrap(), "stale backup");
        assert_eq!(fs::read_to_string(&alias).unwrap(), "stale backup");
        assert_eq!(
            fs::read_to_string(dir.join("recent.json.bak.1")).unwrap(),
            "[corrupt"
        );

        // Aside rename destination: our own over-cap store is
        // renamed to `.bak.1`, never over their `.bak`, and the
        // save then proceeds fresh as before.
        let store = dir.join("license.json");
        let file = fs::File::create(&store).unwrap();
        file.set_len(MAX_STORE_BYTES + 1).unwrap();
        drop(file);
        let bak = dir.join("license.json.bak");
        fs::write(&bak, "their backup").unwrap();
        assert_eq!(chown_away(&bak), 0);
        let ino_before = fs::metadata(&bak).unwrap().ino();
        save_license_to(
            &store,
            &LicenseRecord {
                email: "a@b.c".to_string(),
                code: "x".to_string(),
            },
        )
        .unwrap();
        assert_eq!(fs::metadata(&bak).unwrap().ino(), ino_before);
        assert_eq!(fs::read_to_string(&bak).unwrap(), "their backup");
        assert_eq!(
            fs::metadata(dir.join("license.json.bak.1")).unwrap().len(),
            MAX_STORE_BYTES + 1
        );

        // The writer itself refuses an other-owned entry even
        // when called directly (the race backstop): symlink and
        // hard link alike stay exactly as they were.
        let link = dir.join("direct.json.bak");
        std::os::unix::fs::symlink(&victim, &link).unwrap();
        assert_eq!(lchown_away(&link), 0);
        let err = atomic_replace(&link, b"clobber", 0o600, false).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read_to_string(&victim).unwrap(), "victim");
        let err = atomic_replace(&bak, b"clobber", 0o600, false).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(fs::read_to_string(&bak).unwrap(), "their backup");
    }

    /// Block backup slots with directories — non-regular nodes
    /// the preserve must bypass, on every platform and uid.
    fn block_bak_slots(path: &Path, slots: impl IntoIterator<Item = usize>) {
        for slot in slots {
            fs::create_dir_all(bak_candidate(path, slot)).unwrap();
        }
    }

    /// A readable-corrupt store with every backup slot blocked
    /// must NOT be overwritten: the original is the only
    /// salvageable copy, so the save refuses (like the
    /// unreadable/over-cap path always has) with the bytes
    /// intact, until a slot is freed and the retry preserves
    /// the original and proceeds.
    #[test]
    fn all_bak_slots_blocked_corrupt_store_save_refused_and_recovers() {
        let path = temp_file("bak-full-corrupt");
        let original = br#"{"PlaybackSpeed": 9, "NumberOfPlaybacks": 7"#;
        fs::write(&path, original).unwrap();
        block_bak_slots(&path, 0..MAX_BAK_SLOTS);

        assert!(!preserve_corrupt_store(&path, StoreShape::Object));
        let err = save_settings_to(&path, &Settings::default()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        let message = err.to_string();
        assert!(
            message.contains("could not be preserved") && message.contains("left unchanged"),
            "{message}"
        );
        assert_eq!(fs::read(&path).unwrap(), original, "original destroyed");
        for slot in 0..MAX_BAK_SLOTS {
            assert!(
                bak_candidate(&path, slot).is_dir(),
                "blocked slot {slot} was touched"
            );
        }

        // Freeing one slot is the recovery: the next save
        // preserves the original there and proceeds.
        fs::remove_dir(bak_candidate(&path, MAX_BAK_SLOTS - 1)).unwrap();
        save_settings_to(&path, &Settings::default()).unwrap();
        assert_eq!(
            fs::read(bak_candidate(&path, MAX_BAK_SLOTS - 1)).unwrap(),
            original
        );
        assert!(
            serde_json::from_str::<serde_json::Value>(&fs::read_to_string(&path).unwrap()).is_ok()
        );
    }

    /// The lossy-valid and duplicate-key preserve paths refuse
    /// the same way when no backup slot can take the copy:
    /// entries the load dropped, and shadowed spellings, are
    /// exactly what the save would otherwise destroy.
    #[test]
    fn all_bak_slots_blocked_lossy_and_duplicate_stores_save_refused() {
        // Lossy settings (wrong-typed field the load resets).
        let path = temp_file("bak-full-lossy");
        let original = br#"{"PlaybackSpeed":"fast","NumberOfPlaybacks":7}"#;
        fs::write(&path, original).unwrap();
        block_bak_slots(&path, 0..MAX_BAK_SLOTS);
        assert!(save_settings_to(&path, &load_settings_from(&path)).is_err());
        assert_eq!(fs::read(&path).unwrap(), original);
        fs::remove_dir(bak_candidate(&path, 0)).unwrap();
        save_settings_to(&path, &load_settings_from(&path)).unwrap();
        assert_eq!(fs::read(bak_candidate(&path, 0)).unwrap(), original);

        // Duplicate-key license (shadowed first spelling).
        let path = temp_file("bak-full-duplicate");
        let original = br#"{"Email":"first@b.c","Email":"second@b.c","Code":"XYZ"}"#;
        fs::write(&path, original).unwrap();
        block_bak_slots(&path, 0..MAX_BAK_SLOTS);
        assert!(save_license_to(&path, &load_license_from(&path)).is_err());
        assert_eq!(fs::read(&path).unwrap(), original);
        fs::remove_dir(bak_candidate(&path, 0)).unwrap();
        save_license_to(&path, &load_license_from(&path)).unwrap();
        assert_eq!(fs::read(bak_candidate(&path, 0)).unwrap(), original);

        // Lossy recent list (entries the load drops).
        let path = temp_file("bak-full-lossy-recent");
        let original = br#"["/a.mcr",123,"/a.mcr"]"#;
        fs::write(&path, original).unwrap();
        block_bak_slots(&path, 0..MAX_BAK_SLOTS);
        assert!(save_recent_files_to(&path, &load_recent_files_from(&path)).is_err());
        assert_eq!(fs::read(&path).unwrap(), original);
        fs::remove_dir(bak_candidate(&path, 0)).unwrap();
        save_recent_files_to(&path, &load_recent_files_from(&path)).unwrap();
        assert_eq!(fs::read(bak_candidate(&path, 0)).unwrap(), original);
    }

    /// Callers in sibling crates that cannot act on the preserve
    /// return value are still protected: the writer itself
    /// refuses while the original is unpreserved, retries the
    /// preserve on each write, and proceeds once a slot frees.
    /// A valid store needs no preserve, so blocked slots never
    /// refuse its save.
    #[test]
    fn unpreserved_store_refuses_direct_write_until_slot_freed() {
        let path = temp_file("bak-full-direct-write");
        let original = b"{corrupt";
        fs::write(&path, original).unwrap();
        block_bak_slots(&path, 0..MAX_BAK_SLOTS);
        assert!(!preserve_corrupt_store(&path, StoreShape::Object));
        let err = write_json_atomic(&path, "{\"a\":1}").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(fs::read(&path).unwrap(), original);

        // No second preserve call: the writer's retry lands the
        // backup in the freed slot, then the write proceeds.
        fs::remove_dir(bak_candidate(&path, 3)).unwrap();
        write_json_atomic(&path, "{\"a\":1}").unwrap();
        assert_eq!(fs::read(bak_candidate(&path, 3)).unwrap(), original);
        assert_eq!(fs::read_to_string(&path).unwrap(), "{\"a\":1}");

        // Valid store, all slots blocked: nothing to preserve,
        // the save proceeds as before.
        let path = temp_file("bak-full-valid");
        fs::write(&path, "{\"PlaybackSpeed\":9}").unwrap();
        block_bak_slots(&path, 0..MAX_BAK_SLOTS);
        assert!(preserve_corrupt_store(&path, StoreShape::Object));
        save_settings_to(&path, &Settings::default()).unwrap();
    }

    /// With a usable slot the old behaviour is unchanged: the
    /// first usable slot wins (even the last one), an identical
    /// own `.bak` is left alone, and a stale own `.bak` is
    /// replaced by the newest original.
    #[test]
    fn bak_slot_search_and_own_bak_reuse_unchanged_when_slot_free() {
        // Only the last slot free.
        let path = temp_file("bak-last-slot-free");
        let original = b"{corrupt";
        fs::write(&path, original).unwrap();
        block_bak_slots(&path, 0..MAX_BAK_SLOTS - 1);
        save_settings_to(&path, &Settings::default()).unwrap();
        assert_eq!(
            fs::read(bak_candidate(&path, MAX_BAK_SLOTS - 1)).unwrap(),
            original
        );

        // Identical own `.bak`, every other slot blocked: the
        // backup already exists, so the save proceeds and the
        // `.bak` is not rewritten.
        let path = temp_file("bak-identical-reuse");
        fs::write(&path, original).unwrap();
        fs::write(bak_candidate(&path, 0), original).unwrap();
        let bak_ino = fs::metadata(bak_candidate(&path, 0)).unwrap();
        block_bak_slots(&path, 1..MAX_BAK_SLOTS);
        assert!(preserve_corrupt_store(&path, StoreShape::Object));
        save_settings_to(&path, &Settings::default()).unwrap();
        assert_eq!(fs::read(bak_candidate(&path, 0)).unwrap(), original);
        assert_eq!(
            fs::metadata(bak_candidate(&path, 0)).unwrap().len(),
            bak_ino.len()
        );

        // Stale own `.bak`, every other slot blocked: replaced
        // by the newest original, save proceeds.
        let path = temp_file("bak-stale-reuse");
        fs::write(&path, original).unwrap();
        fs::write(bak_candidate(&path, 0), b"stale backup").unwrap();
        block_bak_slots(&path, 1..MAX_BAK_SLOTS);
        save_settings_to(&path, &Settings::default()).unwrap();
        assert_eq!(fs::read(bak_candidate(&path, 0)).unwrap(), original);
    }

    /// The rename-aside path (unreadable/over-cap) refuses the
    /// same way when every slot is blocked — original intact —
    /// and recovers when a slot frees.
    #[test]
    fn all_bak_slots_blocked_over_cap_store_save_refused_and_recovers() {
        let path = temp_file("bak-full-over-cap");
        let file = fs::File::create(&path).unwrap();
        file.set_len(MAX_STORE_BYTES + 1).unwrap();
        drop(file);
        block_bak_slots(&path, 0..MAX_BAK_SLOTS);

        let err = save_license_to(&path, &LicenseRecord::default()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(fs::metadata(&path).unwrap().len(), MAX_STORE_BYTES + 1);
        for slot in 0..MAX_BAK_SLOTS {
            assert!(bak_candidate(&path, slot).is_dir());
        }

        fs::remove_dir(bak_candidate(&path, 0)).unwrap();
        save_license_to(&path, &LicenseRecord::default()).unwrap();
        assert_eq!(
            fs::metadata(bak_candidate(&path, 0)).unwrap().len(),
            MAX_STORE_BYTES + 1
        );
    }

    /// Every slot blocked by a mix of another user's entries
    /// (regular, symlink, hard link) and non-regular nodes:
    /// the save refuses, the original and every blocking entry
    /// stay exactly as they were, and freeing one node lets
    /// the next save preserve and proceed. Setup needs
    /// privilege to chown away, so unprivileged runs skip.
    #[cfg(unix)]
    #[test]
    fn other_owned_and_non_regular_bak_slots_all_blocked_save_refused() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::MetadataExt;
        let path = temp_file("bak-full-mixed");
        let dir = path.parent().unwrap().to_path_buf();
        let chown_away = |p: &Path| {
            let c = std::ffi::CString::new(p.as_os_str().as_bytes()).unwrap();
            unsafe { libc::chown(c.as_ptr(), 1000, 1000) }
        };
        let lchown_away = |p: &Path| {
            let c = std::ffi::CString::new(p.as_os_str().as_bytes()).unwrap();
            unsafe { libc::lchown(c.as_ptr(), 1000, 1000) }
        };

        // Slot 0: another user's regular backup.
        fs::write(bak_candidate(&path, 0), "their backup").unwrap();
        if chown_away(&bak_candidate(&path, 0)) != 0 {
            return;
        }
        // Slot 1: another user's symlink at a victim file.
        let victim = dir.join("victim.txt");
        fs::write(&victim, "victim").unwrap();
        std::os::unix::fs::symlink(&victim, bak_candidate(&path, 1)).unwrap();
        assert_eq!(lchown_away(&bak_candidate(&path, 1)), 0);
        // Slot 2: another user's hard-linked backup.
        let alias = dir.join("alias.json");
        fs::write(bak_candidate(&path, 2), "their linked backup").unwrap();
        fs::hard_link(bak_candidate(&path, 2), &alias).unwrap();
        assert_eq!(chown_away(&bak_candidate(&path, 2)), 0);
        // Slots 3..: non-regular nodes of our own.
        block_bak_slots(&path, 3..MAX_BAK_SLOTS);
        let inos: Vec<u64> = (0..3)
            .map(|slot| {
                fs::symlink_metadata(bak_candidate(&path, slot))
                    .unwrap()
                    .ino()
            })
            .collect();

        let original = b"{corrupt";
        fs::write(&path, original).unwrap();
        let err = save_settings_to(&path, &Settings::default()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(fs::read(&path).unwrap(), original, "original destroyed");
        for (slot, ino) in inos.iter().enumerate() {
            let md = fs::symlink_metadata(bak_candidate(&path, slot)).unwrap();
            assert_eq!(md.ino(), *ino, "blocked slot {slot} was replaced");
            assert_eq!(md.uid(), 1000, "blocked slot {slot} changed owner");
        }
        assert_eq!(
            fs::read_to_string(bak_candidate(&path, 0)).unwrap(),
            "their backup"
        );
        assert_eq!(fs::read_to_string(&victim).unwrap(), "victim");
        assert_eq!(fs::read_to_string(&alias).unwrap(), "their linked backup");

        // Freeing one node recovers: preserve lands there, the
        // other-owned entries still untouched.
        fs::remove_dir(bak_candidate(&path, 3)).unwrap();
        save_settings_to(&path, &Settings::default()).unwrap();
        assert_eq!(fs::read(bak_candidate(&path, 3)).unwrap(), original);
        assert_eq!(
            fs::read_to_string(bak_candidate(&path, 0)).unwrap(),
            "their backup"
        );
    }

    /// A symlinked store with every slot beside the LINK
    /// blocked: the save refuses and the target stays intact;
    /// freeing a slot preserves beside the link and the save
    /// lands on the target, link still a link.
    #[cfg(unix)]
    #[test]
    fn all_bak_slots_blocked_symlinked_store_save_refused_and_recovers() {
        let link = temp_file("bak-full-symlink");
        let dir = link.parent().unwrap().to_path_buf();
        let target = dir.join("real-settings.json");
        let original = b"{corrupt";
        fs::write(&target, original).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        block_bak_slots(&link, 0..MAX_BAK_SLOTS);

        assert!(save_settings_to(&link, &Settings::default()).is_err());
        assert_eq!(fs::read(&target).unwrap(), original);
        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());

        fs::remove_dir(bak_candidate(&link, 0)).unwrap();
        save_settings_to(&link, &Settings::default()).unwrap();
        assert_eq!(fs::read(bak_candidate(&link, 0)).unwrap(), original);
        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(
            serde_json::from_str::<serde_json::Value>(&fs::read_to_string(&target).unwrap())
                .is_ok()
        );
    }

    /// Cross-process / direct-writer case: this process never ran
    /// a preserve step for the store (its unpreserved registry is
    /// empty for the path), yet the writer must not overwrite a
    /// corrupt or wrong-shaped original when every backup slot is
    /// blocked — the shape it must preserve is inferred from the
    /// document being written. Freeing a slot lets the retry
    /// preserve the original there and proceed.
    #[test]
    fn direct_write_refuses_corrupt_store_when_all_bak_slots_blocked() {
        // Corrupt object store, object payload.
        let path = temp_file("xproc-corrupt-object");
        let original = br#"{"PlaybackSpeed": 9, "NumberOfPlaybacks": 7"#;
        fs::write(&path, original).unwrap();
        block_bak_slots(&path, 0..MAX_BAK_SLOTS);
        let err = write_json_atomic(&path, "{\"a\":1}").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        let message = err.to_string();
        assert!(
            message.contains("could not be preserved")
                && message.contains("left unchanged")
                && message.contains(&bak_candidate(&path, 0).display().to_string())
                && message.contains(
                    &bak_candidate(&path, MAX_BAK_SLOTS - 1)
                        .display()
                        .to_string()
                ),
            "{message}"
        );
        assert_eq!(fs::read(&path).unwrap(), original, "original destroyed");
        fs::remove_dir(bak_candidate(&path, 2)).unwrap();
        write_json_atomic(&path, "{\"a\":1}").unwrap();
        assert_eq!(fs::read(bak_candidate(&path, 2)).unwrap(), original);
        assert_eq!(fs::read_to_string(&path).unwrap(), "{\"a\":1}");

        // Wrong-shaped store: a valid object where the array
        // payload's store must hold an array is unloadable for
        // that store, so it is preserved/refused the same way.
        let path = temp_file("xproc-wrong-shape");
        let original = br#"{"not":"an array"}"#;
        fs::write(&path, original).unwrap();
        block_bak_slots(&path, 0..MAX_BAK_SLOTS);
        assert!(write_json_atomic(&path, "[1]").is_err());
        assert_eq!(fs::read(&path).unwrap(), original);
        fs::remove_dir(bak_candidate(&path, 0)).unwrap();
        write_json_atomic(&path, "[1]").unwrap();
        assert_eq!(fs::read(bak_candidate(&path, 0)).unwrap(), original);

        // Corrupt with a slot free and no preserve step at all:
        // the writer itself lands the backup, then writes.
        let path = temp_file("xproc-corrupt-slot-free");
        fs::write(&path, b"{corrupt").unwrap();
        write_json_atomic(&path, "{\"a\":1}").unwrap();
        assert_eq!(fs::read(bak_candidate(&path, 0)).unwrap(), b"{corrupt");
        assert_eq!(fs::read_to_string(&path).unwrap(), "{\"a\":1}");
    }

    /// The direct writer also refuses the valid-but-unloadable
    /// classes for the stores this module owns (identified by
    /// their canonical file names): a lossy settings/recent
    /// document and a duplicate-key license document, when no
    /// backup slot can take the original.
    #[test]
    fn direct_write_refuses_lossy_and_duplicate_known_stores_when_slots_blocked() {
        for (tag, name, original, payload) in [
            (
                "xproc-lossy-settings",
                "settings.json",
                br#"{"PlaybackSpeed":"fast","NumberOfPlaybacks":7}"#.as_slice(),
                "{\"PlaybackSpeed\":9}",
            ),
            (
                "xproc-lossy-recent",
                "recent.json",
                br#"["/a.mcr",123,"/a.mcr"]"#.as_slice(),
                "[\"/a.mcr\"]",
            ),
            (
                "xproc-duplicate-license",
                "license.json",
                br#"{"Email":"first@b.c","Email":"second@b.c","Code":"XYZ"}"#.as_slice(),
                "{\"Email\":\"second@b.c\",\"Code\":\"XYZ\"}",
            ),
            // Duplicate keys need no store identity: any object
            // store's shadowed spelling is preserved/refused.
            (
                "xproc-duplicate-generic",
                "data.json",
                br#"{"a":1,"a":2}"#.as_slice(),
                "{\"a\":2}",
            ),
        ] {
            let dir = temp_file(tag).parent().unwrap().to_path_buf();
            let path = dir.join(name);
            fs::write(&path, original).unwrap();
            block_bak_slots(&path, 0..MAX_BAK_SLOTS);
            let err = write_json_atomic(&path, payload).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{tag}");
            assert_eq!(
                fs::read(&path).unwrap(),
                original,
                "{tag}: original destroyed"
            );
            fs::remove_dir(bak_candidate(&path, 0)).unwrap();
            write_json_atomic(&path, payload).unwrap();
            assert_eq!(
                fs::read(bak_candidate(&path, 0)).unwrap(),
                original,
                "{tag}"
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), payload, "{tag}");
        }
    }

    /// The writer's own disk check must not turn healthy saves
    /// into refusals: a valid store saves with every slot
    /// blocked (nothing needs preserving), and an opaque
    /// non-JSON payload (a restore token, a "W,H" size — no
    /// shape can be inferred from it) replaces the previous
    /// opaque payload exactly as before.
    #[test]
    fn direct_write_valid_store_and_opaque_payload_save_when_slots_blocked() {
        let path = temp_file("xproc-valid-blocked");
        fs::write(&path, "{\"PlaybackSpeed\":9}").unwrap();
        block_bak_slots(&path, 0..MAX_BAK_SLOTS);
        write_json_atomic(&path, "{\"PlaybackSpeed\":10}").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "{\"PlaybackSpeed\":10}");

        let path = temp_file("xproc-valid-array-blocked");
        fs::write(&path, "[\"/a.mcr\"]").unwrap();
        block_bak_slots(&path, 0..MAX_BAK_SLOTS);
        write_json_atomic(&path, "[\"/b.mcr\"]").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "[\"/b.mcr\"]");

        let path = temp_file("xproc-opaque-blocked");
        fs::write(&path, "old-token").unwrap();
        block_bak_slots(&path, 0..MAX_BAK_SLOTS);
        write_json_atomic(&path, "new-token").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "new-token");
        write_json_atomic(&path, "800,600").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "800,600");
    }

    /// Hard-linked and symlinked corrupt stores, direct writer,
    /// every slot blocked: refuse before any in-place truncate
    /// or mode tighten, both names keep the original bytes;
    /// freeing a slot preserves beside the addressed path and
    /// the write then lands through the link as before.
    #[cfg(unix)]
    #[test]
    fn direct_write_corrupt_hardlink_and_symlink_refused_when_slots_blocked() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_file("xproc-hardlink").parent().unwrap().to_path_buf();
        let a = dir.join("settings.json");
        let b = dir.join("settings-link.json");
        fs::write(&a, "{corrupt").unwrap();
        fs::set_permissions(&a, fs::Permissions::from_mode(0o644)).unwrap();
        fs::hard_link(&a, &b).unwrap();
        block_bak_slots(&a, 0..MAX_BAK_SLOTS);
        assert!(write_json_atomic(&a, "{\"a\":1}").is_err());
        assert_eq!(fs::read_to_string(&b).unwrap(), "{corrupt");
        assert_eq!(
            fs::metadata(&b).unwrap().permissions().mode() & 0o777,
            0o644,
            "mode tightened on a refused write"
        );
        fs::remove_dir(bak_candidate(&a, 0)).unwrap();
        write_json_atomic(&a, "{\"a\":1}").unwrap();
        assert_eq!(fs::read(bak_candidate(&a, 0)).unwrap(), b"{corrupt");
        assert_eq!(fs::read_to_string(&b).unwrap(), "{\"a\":1}");
        assert_eq!(
            fs::metadata(&b).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let dir = temp_file("xproc-symlink").parent().unwrap().to_path_buf();
        let target = dir.join("real-settings.json");
        fs::write(&target, "{corrupt").unwrap();
        let link = dir.join("settings.json");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        block_bak_slots(&link, 0..MAX_BAK_SLOTS);
        assert!(write_json_atomic(&link, "{\"a\":1}").is_err());
        assert_eq!(fs::read_to_string(&target).unwrap(), "{corrupt");
        fs::remove_dir(bak_candidate(&link, 0)).unwrap();
        write_json_atomic(&link, "{\"a\":1}").unwrap();
        assert_eq!(fs::read(bak_candidate(&link, 0)).unwrap(), b"{corrupt");
        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read_to_string(&target).unwrap(), "{\"a\":1}");
    }

    /// The launcher-settings store is a sibling store whose
    /// lossy predicate used to live only with its ui caller: a
    /// direct writer call (or another process) that never ran
    /// the caller's preserve step overwrote a wrong-typed
    /// `AutoStart` / case-variant original with no backup, even
    /// with every slot blocked. The writer must judge
    /// `launcher_settings.json` itself, like the canonical
    /// engine stores: refuse with the original intact while no
    /// slot can take it, preserve the exact bytes once one
    /// frees, and let a valid document save with slots blocked.
    #[test]
    fn direct_write_refuses_lossy_launcher_settings_when_slots_blocked() {
        for (tag, original) in [
            (
                "xproc-lossy-launcher-settings-type",
                br#"{"AutoStart":"yes-please"}"#.as_slice(),
            ),
            (
                "xproc-lossy-launcher-settings-variant",
                br#"{"autostart":true}"#.as_slice(),
            ),
        ] {
            let dir = temp_file(tag).parent().unwrap().to_path_buf();
            let path = dir.join("launcher_settings.json");
            fs::write(&path, original).unwrap();
            block_bak_slots(&path, 0..MAX_BAK_SLOTS);
            let err = write_json_atomic(&path, "{\"AutoStart\":true}").unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{tag}");
            assert_eq!(
                fs::read(&path).unwrap(),
                original,
                "{tag}: original destroyed"
            );
            // A freed slot takes the exact original bytes, then
            // the write proceeds.
            fs::remove_dir(bak_candidate(&path, 0)).unwrap();
            write_json_atomic(&path, "{\"AutoStart\":true}").unwrap();
            assert_eq!(
                fs::read(bak_candidate(&path, 0)).unwrap(),
                original,
                "{tag}"
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), "{\"AutoStart\":true}");
        }

        // Valid launcher settings need no preserve: they save
        // even with every slot blocked, as do an empty object
        // (load defaults) and a document carrying a foreign key
        // (the real save merges it verbatim, like settings).
        for (tag, name, original) in [
            (
                "xproc-valid-launcher-settings",
                "launcher_settings.json",
                "{\"AutoStart\":true}",
            ),
            (
                "xproc-empty-launcher-settings",
                "launcher_settings.json",
                "{}",
            ),
            (
                "xproc-foreign-launcher-settings",
                "launcher_settings.json",
                "{\"AutoStart\":true,\"FutureKey\":1}",
            ),
            // Value-preserving coercions the load accepts
            // (`AutoStart: 1` / `"true"`) need no backup either.
            (
                "xproc-coerced-launcher-settings",
                "launcher_settings.json",
                "{\"AutoStart\":1}",
            ),
            (
                "xproc-coerced-launcher-settings-string",
                "launcher_settings.json",
                "{\"AutoStart\":\"true\"}",
            ),
        ] {
            let dir = temp_file(tag).parent().unwrap().to_path_buf();
            let path = dir.join(name);
            fs::write(&path, original).unwrap();
            block_bak_slots(&path, 0..MAX_BAK_SLOTS);
            write_json_atomic(&path, "{\"AutoStart\":false}").unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), "{\"AutoStart\":false}");
        }
    }

    /// The launcher hotkey store and the scheduler store were
    /// the last sibling stores whose lossy predicate lived only
    /// with their caller: a direct writer call (or another
    /// process) that never ran the caller's preserve step
    /// overwrote a lossy-but-valid original with no backup,
    /// even with every slot blocked. The writer must judge
    /// `launcher.json` / `scheduled.json` itself: refuse with
    /// the original intact while no slot can take it, preserve
    /// the exact bytes once one frees, and let a valid document
    /// (including value-preserving coercions and absent-field
    /// defaults) save with slots blocked. Duplicate keys and
    /// opaque payloads keep their existing verdicts.
    #[test]
    fn direct_write_refuses_lossy_launcher_and_scheduled_when_slots_blocked() {
        const LAUNCHER_PAYLOAD: &str = "{\"Hotkeys\":[],\"StartLauncherMinimized\":true}";
        const SCHEDULED_PAYLOAD: &str = "[{\"File\":\"a.mcr\",\"Time\":\"09:00\",\
            \"Frequency\":\"Daily\",\"DayOfWeek\":0,\"DayOfMonth\":1,\
            \"IntervalHours\":1,\"IntervalMinutes\":0,\"FirstRun\":\"\"}]";
        for (tag, name, original, payload) in [
            // Launcher: case-variant top-level / per-entry keys,
            // non-array Hotkeys, non-object element, garbage
            // field, masked modifier bits, out-of-byte VK,
            // undecodable path, garbage minimized flag.
            (
                "xproc-lossy-launcher-variant",
                "launcher.json",
                br#"{"hotkeys":[]}"#.as_slice(),
                LAUNCHER_PAYLOAD,
            ),
            (
                "xproc-lossy-launcher-entry-variant",
                "launcher.json",
                br#"{"Hotkeys":[{"key":65}]}"#.as_slice(),
                LAUNCHER_PAYLOAD,
            ),
            (
                "xproc-lossy-launcher-nonarray",
                "launcher.json",
                br#"{"Hotkeys":{"Key":65}}"#.as_slice(),
                LAUNCHER_PAYLOAD,
            ),
            (
                "xproc-lossy-launcher-element",
                "launcher.json",
                br#"{"Hotkeys":["a.mcr"]}"#.as_slice(),
                LAUNCHER_PAYLOAD,
            ),
            (
                "xproc-lossy-launcher-field",
                "launcher.json",
                br#"{"Hotkeys":[{"Key":"soon"}]}"#.as_slice(),
                LAUNCHER_PAYLOAD,
            ),
            (
                "xproc-lossy-launcher-modifier",
                "launcher.json",
                br#"{"Hotkeys":[{"Modifier":16}]}"#.as_slice(),
                LAUNCHER_PAYLOAD,
            ),
            (
                "xproc-lossy-launcher-vk",
                "launcher.json",
                br#"{"Hotkeys":[{"Key":999}]}"#.as_slice(),
                LAUNCHER_PAYLOAD,
            ),
            (
                "xproc-lossy-launcher-path",
                "launcher.json",
                br#"{"Hotkeys":[{"Path":123}]}"#.as_slice(),
                LAUNCHER_PAYLOAD,
            ),
            (
                "xproc-lossy-launcher-minimized",
                "launcher.json",
                br#"{"StartLauncherMinimized":"yes-please"}"#.as_slice(),
                LAUNCHER_PAYLOAD,
            ),
            (
                "xproc-duplicate-launcher",
                "launcher.json",
                br#"{"Hotkeys":[],"Hotkeys":[]}"#.as_slice(),
                LAUNCHER_PAYLOAD,
            ),
            // Scheduler: case-variant entry key, unknown/null
            // Frequency, null/wrong-typed strings, wrong-typed
            // or out-of-i32 numerics, non-object element.
            // (Unknown entry keys are NOT lossy any more: the
            // entry carries them verbatim across load/save, like
            // launcher foreign keys — see the valid list below.)
            (
                "xproc-lossy-scheduled-variant",
                "scheduled.json",
                br#"[{"file":"a.mcr","Frequency":"Weekly"}]"#.as_slice(),
                SCHEDULED_PAYLOAD,
            ),
            (
                "xproc-lossy-scheduled-frequency",
                "scheduled.json",
                br#"[{"File":"a.mcr","Frequency":"Yearly"}]"#.as_slice(),
                SCHEDULED_PAYLOAD,
            ),
            (
                "xproc-lossy-scheduled-frequency-null",
                "scheduled.json",
                br#"[{"File":"a.mcr","Frequency":null}]"#.as_slice(),
                SCHEDULED_PAYLOAD,
            ),
            (
                "xproc-lossy-scheduled-file-null",
                "scheduled.json",
                br#"[{"File":null,"Frequency":"Daily"}]"#.as_slice(),
                SCHEDULED_PAYLOAD,
            ),
            (
                "xproc-lossy-scheduled-time-type",
                "scheduled.json",
                br#"[{"File":"a.mcr","Time":900}]"#.as_slice(),
                SCHEDULED_PAYLOAD,
            ),
            (
                "xproc-lossy-scheduled-numeric",
                "scheduled.json",
                br#"[{"File":"a.mcr","DayOfWeek":"Mon"}]"#.as_slice(),
                SCHEDULED_PAYLOAD,
            ),
            (
                "xproc-lossy-scheduled-numeric-range",
                "scheduled.json",
                br#"[{"File":"a.mcr","DayOfWeek":3000000000}]"#.as_slice(),
                SCHEDULED_PAYLOAD,
            ),
            (
                "xproc-lossy-scheduled-element",
                "scheduled.json",
                br#"["a.mcr"]"#.as_slice(),
                SCHEDULED_PAYLOAD,
            ),
            (
                "xproc-duplicate-scheduled",
                "scheduled.json",
                br#"[{"File":"a.mcr","File":"b.mcr"}]"#.as_slice(),
                SCHEDULED_PAYLOAD,
            ),
        ] {
            let dir = temp_file(tag).parent().unwrap().to_path_buf();
            let path = dir.join(name);
            fs::write(&path, original).unwrap();
            block_bak_slots(&path, 0..MAX_BAK_SLOTS);
            let err = write_json_atomic(&path, payload).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{tag}");
            assert_eq!(
                fs::read(&path).unwrap(),
                original,
                "{tag}: original destroyed"
            );
            fs::remove_dir(bak_candidate(&path, 0)).unwrap();
            write_json_atomic(&path, payload).unwrap();
            assert_eq!(
                fs::read(bak_candidate(&path, 0)).unwrap(),
                original,
                "{tag}"
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), payload, "{tag}");
        }

        // Valid documents need no preserve: they save even with
        // every slot blocked — including launcher coercions the
        // load preserves (`"88"`, `Enabled: 0`), launcher foreign
        // keys (the real save keeps them verbatim), a scheduler
        // entry relying on absent-field defaults or carrying
        // an unknown/future key verbatim, and empty
        // stores.
        for (tag, name, original, payload) in [
            (
                "xproc-valid-launcher",
                "launcher.json",
                "{\"Hotkeys\":[{\"Key\":\"88\",\"Modifier\":2,\"Path\":\"a.mcr\",\
              \"Enabled\":0}],\"StartLauncherMinimized\":false}",
                LAUNCHER_PAYLOAD,
            ),
            (
                "xproc-empty-launcher",
                "launcher.json",
                "{}",
                LAUNCHER_PAYLOAD,
            ),
            (
                "xproc-foreign-launcher",
                "launcher.json",
                "{\"Hotkeys\":[{\"Key\":65,\"FutureKey\":1}],\"FutureTop\":true}",
                LAUNCHER_PAYLOAD,
            ),
            (
                "xproc-valid-scheduled",
                "scheduled.json",
                "[{\"File\":\"a.mcr\",\"Frequency\":\"Weekly\",\"DayOfWeek\":1}]",
                SCHEDULED_PAYLOAD,
            ),
            (
                "xproc-empty-scheduled",
                "scheduled.json",
                "[]",
                SCHEDULED_PAYLOAD,
            ),
            (
                "xproc-foreign-scheduled",
                "scheduled.json",
                "[{\"File\":\"a.mcr\",\"FutureKey\":1}]",
                SCHEDULED_PAYLOAD,
            ),
        ] {
            let dir = temp_file(tag).parent().unwrap().to_path_buf();
            let path = dir.join(name);
            fs::write(&path, original).unwrap();
            block_bak_slots(&path, 0..MAX_BAK_SLOTS);
            write_json_atomic(&path, payload).unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), payload, "{tag}");
        }

        // An opaque payload implies no store, even at a
        // canonical launcher/scheduler name: it keeps replacing
        // its predecessor with slots blocked.
        for (tag, name, original) in [
            (
                "xproc-opaque-launcher",
                "launcher.json",
                "{\"Hotkeys\":[],\"FutureKey\":1}",
            ),
            (
                "xproc-opaque-scheduled",
                "scheduled.json",
                "[{\"File\":\"a.mcr\",\"FutureKey\":1}]",
            ),
        ] {
            let dir = temp_file(tag).parent().unwrap().to_path_buf();
            let path = dir.join(name);
            fs::write(&path, original).unwrap();
            block_bak_slots(&path, 0..MAX_BAK_SLOTS);
            write_json_atomic(&path, "new-token").unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), "new-token", "{tag}");
        }
    }

    /// A renamed store (custom path, hard-link alias, generic
    /// symlink target) defeats filename identity, so the writer
    /// also recognises a save by its payload signature when
    /// that signature belongs to exactly one store: the exact
    /// `{AutoStart: bool}` / `{Email, Code}` /
    /// `{Hotkeys, StartLauncherMinimized}` documents those
    /// saves write, an array carrying a scheduled-macro entry,
    /// and a settings document carrying several
    /// known settings keys. A lossy original under such a
    /// payload is preserved-or-refused like the canonical
    /// name. Ambiguous payloads are deliberately NOT guessed:
    /// an opaque token/size implies no store at all, an
    /// array-of-strings is as much a scheduler probe-rotation
    /// sidecar as a recent list, and a generic object is not
    /// any store's save — all three keep replacing their
    /// predecessor with slots blocked (no false-positive
    /// refusal), which pins the boundary of the inference.
    #[test]
    fn direct_write_renamed_store_payload_signature_preserved_or_refused() {
        for (tag, original, payload) in [
            (
                "xproc-renamed-launcher-settings",
                br#"{"AutoStart":"yes-please","FutureKey":1}"#.as_slice(),
                "{\"AutoStart\":true}",
            ),
            (
                "xproc-renamed-license",
                br#"{"Email":123,"Code":"XYZ","FutureKey":true}"#.as_slice(),
                "{\"Email\":\"a@b.c\",\"Code\":\"XYZ\"}",
            ),
            (
                "xproc-renamed-launcher",
                br#"{"Hotkeys":[{"Key":999}],"FutureKey":1}"#.as_slice(),
                "{\"Hotkeys\":[],\"StartLauncherMinimized\":true}",
            ),
            (
                "xproc-renamed-scheduled",
                br#"[{"File":"a.mcr","Frequency":"Yearly"}]"#.as_slice(),
                "[{\"File\":\"a.mcr\",\"Time\":\"09:00\",                 \"Frequency\":\"Daily\",\"DayOfWeek\":0}]",
            ),
            (
                "xproc-renamed-settings",
                br#"{"PlaybackSpeed":"fast","NumberOfPlaybacks":7}"#.as_slice(),
                "{\"PlaybackSpeed\":9,\"NumberOfPlaybacks\":7,\
                 \"PauseOnMouse\":false,\"HidePlayWnd\":false}",
            ),
        ] {
            // `data.json`: no canonical name anywhere.
            let path = temp_file(tag);
            fs::write(&path, original).unwrap();
            block_bak_slots(&path, 0..MAX_BAK_SLOTS);
            let err = write_json_atomic(&path, payload).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{tag}");
            assert_eq!(
                fs::read(&path).unwrap(),
                original,
                "{tag}: original destroyed"
            );
            fs::remove_dir(bak_candidate(&path, 0)).unwrap();
            write_json_atomic(&path, payload).unwrap();
            assert_eq!(
                fs::read(bak_candidate(&path, 0)).unwrap(),
                original,
                "{tag}"
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), payload, "{tag}");
        }

        // A direct exact-pair license payload that would drop a
        // foreign key is still preserved-or-refused, while the
        // merged payload the canonical save writes (pair plus
        // the foreign key verbatim) needs no backup and saves
        // with every slot blocked.
        let path = temp_file("xproc-renamed-license-foreign");
        let original = br#"{"Email":"a@b.c","Code":"XYZ","FutureKey":true}"#;
        fs::write(&path, original).unwrap();
        block_bak_slots(&path, 0..MAX_BAK_SLOTS);
        let err = write_json_atomic(&path, "{\"Email\":\"a@b.c\",\"Code\":\"XYZ\"}").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(fs::read(&path).unwrap(), original);
        // On a fresh path (no failed preserve recorded against
        // it) the merged payload itself needs no backup.
        let path = temp_file("xproc-renamed-license-merged");
        fs::write(&path, original).unwrap();
        block_bak_slots(&path, 0..MAX_BAK_SLOTS);
        write_json_atomic(
            &path,
            "{\"Code\":\"XYZ\",\"Email\":\"a@b.c\",\"FutureKey\":true}",
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "{\"Code\":\"XYZ\",\"Email\":\"a@b.c\",\"FutureKey\":true}"
        );

        // No false positives: opaque, ambiguous-array and
        // generic-object payloads save with every slot blocked
        // even over a lossy-looking predecessor.
        let dir = temp_file("xproc-opaque-over-lossy")
            .parent()
            .unwrap()
            .to_path_buf();
        let path = dir.join("launcher_settings.json");
        fs::write(&path, "{\"AutoStart\":\"yes-please\"}").unwrap();
        block_bak_slots(&path, 0..MAX_BAK_SLOTS);
        write_json_atomic(&path, "new-token").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "new-token");
        write_json_atomic(&path, "800,600").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "800,600");

        let path = temp_file("xproc-ambiguous-array");
        fs::write(&path, "[\"/a.mcr\",123,\"/a.mcr\"]").unwrap();
        block_bak_slots(&path, 0..MAX_BAK_SLOTS);
        write_json_atomic(&path, "[\"/a.mcr\"]").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "[\"/a.mcr\"]");

        // An empty array is every array store's save; it
        // identifies none of them.
        let path = temp_file("xproc-ambiguous-empty-array");
        fs::write(&path, "[{\"File\":\"a.mcr\",\"Frequency\":\"Yearly\"}]").unwrap();
        block_bak_slots(&path, 0..MAX_BAK_SLOTS);
        write_json_atomic(&path, "[]").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "[]");

        let path = temp_file("xproc-generic-object");
        fs::write(&path, "{\"AutoStart\":\"yes-please\",\"FutureKey\":1}").unwrap();
        block_bak_slots(&path, 0..MAX_BAK_SLOTS);
        write_json_atomic(&path, "{\"a\":1}").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "{\"a\":1}");
    }

    /// A direct identity-less write whose payload is ambiguous
    /// between the two object stores — the `Email`/`Code` string
    /// pair plus several known settings keys, as a merged
    /// license payload with settings-spelled foreign keys or a
    /// settings payload preserving the pair as foreign keys —
    /// is judged payload-aware under BOTH stores: content the
    /// payload carries verbatim is not lost (settings-garbage
    /// foreign values ride along, so no refusal with every slot
    /// blocked), and content it would destroy under either
    /// reading (a foreign edit landed after the merge read, a
    /// case-variant or wrong-typed credential, settings garbage
    /// the payload heals away) is preserved-or-refused. The
    /// canonical saves settle the same payload by caller
    /// identity instead (see
    /// `license_settings_spelled_foreign_keys_do_not_misjudge_writer_check`).
    #[test]
    fn direct_write_ambiguous_license_settings_payload_judged_payload_aware() {
        // Settings-garbage foreign values carried verbatim:
        // nothing is destroyed, so the write saves even with
        // every backup slot blocked.
        let path = temp_file("xproc-ambiguous-carried-garbage");
        let payload = "{\"Email\":\"a@b.c\",\"Code\":\"XYZ\",\
             \"PlaybackSpeed\":\"fast\",\"NumberOfPlaybacks\":\"many\",\
             \"PauseOnMouse\":\"yes\",\"HidePlayWnd\":{\"nested\":true}}";
        fs::write(&path, payload).unwrap();
        block_bak_slots(&path, 0..MAX_BAK_SLOTS);
        write_json_atomic(&path, payload).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), payload);

        // Content the payload would destroy under either
        // reading is preserved-or-refused.
        let payload = "{\"Email\":\"a@b.c\",\"Code\":\"XYZ\",\
             \"PlaybackSpeed\":5,\"NumberOfPlaybacks\":7,\
             \"PauseOnMouse\":false,\"HidePlayWnd\":false}";
        for (tag, original) in [
            // A foreign key added after the merge read.
            (
                "xproc-ambiguous-added-foreign",
                "{\"Email\":\"old@b.c\",\"Code\":\"OLD\",\
                 \"PlaybackSpeed\":5,\"NumberOfPlaybacks\":7,\
                 \"PauseOnMouse\":false,\"HidePlayWnd\":false,\
                 \"FutureKey\":\"keep\"}",
            ),
            // A case-variant credential spelling.
            (
                "xproc-ambiguous-variant-credential",
                "{\"Email\":\"old@b.c\",\"Code\":\"OLD\",\
                 \"PlaybackSpeed\":5,\"NumberOfPlaybacks\":7,\
                 \"PauseOnMouse\":false,\"HidePlayWnd\":false,\
                 \"email\":\"raced@b.c\"}",
            ),
            // A wrong-typed credential the payload replaces.
            (
                "xproc-ambiguous-wrong-typed-credential",
                "{\"Email\":\"old@b.c\",\"Code\":123,\
                 \"PlaybackSpeed\":5,\"NumberOfPlaybacks\":7,\
                 \"PauseOnMouse\":false,\"HidePlayWnd\":false}",
            ),
            // A valid settings-spelled foreign value changed
            // after the merge read.
            (
                "xproc-ambiguous-changed-foreign",
                "{\"Email\":\"old@b.c\",\"Code\":\"OLD\",\
                 \"PlaybackSpeed\":9,\"NumberOfPlaybacks\":7,\
                 \"PauseOnMouse\":false,\"HidePlayWnd\":false}",
            ),
            // Settings garbage the payload heals away.
            (
                "xproc-ambiguous-healed-garbage",
                "{\"Email\":\"old@b.c\",\"Code\":\"OLD\",\
                 \"PlaybackSpeed\":\"fast\",\"NumberOfPlaybacks\":7,\
                 \"PauseOnMouse\":false,\"HidePlayWnd\":false}",
            ),
        ] {
            let path = temp_file(tag);
            fs::write(&path, original).unwrap();
            block_bak_slots(&path, 0..MAX_BAK_SLOTS);
            let err = write_json_atomic(&path, payload).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{tag}");
            assert_eq!(fs::read_to_string(&path).unwrap(), original, "{tag}");
            fs::remove_dir(bak_candidate(&path, 0)).unwrap();
            write_json_atomic(&path, payload).unwrap();
            assert_eq!(
                fs::read_to_string(bak_candidate(&path, 0)).unwrap(),
                original,
                "{tag}"
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), payload, "{tag}");
        }
    }

    /// Direct `write_json_atomic` (no preserve step first) also
    /// refuses an over-cap existing file instead of replacing
    /// unloaded bytes; the preserve-first store flow above is
    /// what moves our own such file aside so saves proceed.
    #[test]
    fn write_json_atomic_refuses_over_cap_existing_file() {
        let path = temp_file("write-json-over-cap");
        let file = fs::File::create(&path).unwrap();
        file.set_len(MAX_STORE_BYTES + 1).unwrap();
        drop(file);
        let err = write_json_atomic(&path, "{\"a\":1}").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(fs::metadata(&path).unwrap().len(), MAX_STORE_BYTES + 1);
    }
}
