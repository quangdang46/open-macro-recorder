//! Runtime font registration for faces that ship with Windows but not
//! macOS/Linux. `main_window.slint` requests "Segoe UI" for the
//! RECORD/PLAY toolbar labels and the dialogs request "Microsoft Sans
//! Serif"; without a registered face the text falls back to an
//! arbitrary system font.
//!
//! We probe well-known font dirs — including Wine prefixes and bundled
//! Wine `.app`s that carry the real `segoeui.ttf`/`tahoma.ttf`, and the
//! usual Linux font dirs — and register whatever is found into Slint's
//! shared fontique collection. Missing fonts are not an error: the
//! family simply stays unresolved and Slint falls back exactly as
//! before.
//!
//! The fallback matters for layout, not just looks: every dialog is
//! laid out at fixed WinForms designer coordinates, so a wider
//! fallback face (Noto Sans / DejaVu Sans on Linux, where "Microsoft
//! Sans Serif" does not exist) re-wraps multi-line captions and clips
//! their last line, or truncates single-line labels mid-word. When no
//! real Microsoft Sans Serif / Tahoma is present we therefore present
//! Liberation Sans (Arial-metric, close to Microsoft Sans Serif) under
//! the requested family name.

use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Most `/Applications` entries scanned for bundled Wine font dirs
/// at startup (see [`candidate_dirs`]).
const MAX_APPLICATION_ENTRIES: usize = 2048;

/// Directories that may contain Windows font files, in probe order.
fn candidate_dirs() -> Vec<PathBuf> {
    // Bundled Wine builds keep Windows fonts under share/wine/fonts
    // inside the .app (e.g. MetaTrader's shared Wine ships segoeui.ttf).
    let mut app_dirs = Vec::new();
    if let Ok(apps) = std::fs::read_dir("/Applications") {
        // Bound the scan: this runs before the first window, and
        // every `.app` found adds two probe dirs to the walk. No
        // real /Applications approaches this many entries.
        for app in apps.take(MAX_APPLICATION_ENTRIES).flatten() {
            let path = app.path();
            if path.extension().and_then(|e| e.to_str()) != Some("app") {
                continue;
            }
            app_dirs.push(path.join("Contents/SharedSupport/wine/share/wine/fonts"));
            app_dirs.push(path.join("Contents/Resources/wine/share/wine/fonts"));
        }
    }
    candidate_dirs_from(
        std::env::var_os("HOME").map(PathBuf::from).as_deref(),
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .as_deref(),
        app_dirs,
    )
}

/// Pure core of [`candidate_dirs`]. Only absolute `home`/`xdg` values
/// are honoured: an empty or relative `HOME` (exported blank by some
/// launchers) must not turn the probe into CWD-relative paths, and a
/// relative `XDG_DATA_HOME` is invalid per the XDG spec. The result
/// is deduplicated (e.g. `HOME=/` would otherwise repeat
/// `/Library/Fonts`), preserving probe order.
fn candidate_dirs_from(
    home: Option<&Path>,
    xdg_data_home: Option<&Path>,
    app_dirs: Vec<PathBuf>,
) -> Vec<PathBuf> {
    let mut dirs = vec![
        PathBuf::from("/Library/Fonts"),
        PathBuf::from("/System/Library/Fonts"),
        PathBuf::from("/System/Library/Fonts/Supplemental"),
        // Linux system font dirs (fonts live in subdirs such as
        // truetype/liberation or truetype/msttcorefonts, hence the
        // recursive walk in `font_files_matching`).
        PathBuf::from("/usr/share/fonts"),
        PathBuf::from("/usr/local/share/fonts"),
    ];
    if let Some(home) = home.filter(|h| h.is_absolute()) {
        dirs.push(home.join("Library/Fonts"));
        // fontconfig's per-user dirs: `$XDG_DATA_HOME/fonts` and
        // the default `~/.local/share/fonts` (probe both; the
        // dedup below collapses them when they coincide).
        if let Some(xdg) = xdg_data_home.filter(|x| x.is_absolute()) {
            dirs.push(xdg.join("fonts"));
        }
        dirs.push(home.join(".local/share/fonts"));
        dirs.push(home.join(".fonts"));
        // Wine prefixes commonly carry the real Segoe UI files.
        dirs.push(home.join(".wine-mr/drive_c/windows/Fonts"));
        dirs.push(home.join(".wine/drive_c/windows/Fonts"));
    } else if let Some(xdg) = xdg_data_home.filter(|x| x.is_absolute()) {
        dirs.push(xdg.join("fonts"));
    }
    dirs.extend(app_dirs);
    let mut seen = std::collections::HashSet::new();
    dirs.retain(|d| d.is_absolute() && seen.insert(d.clone()));
    dirs
}

/// Breadth bounds for one [`font_files_matching`] scan, shared
/// across every candidate dir. Depth (4) and symlink cycles were
/// already bounded, but breadth was not: a huge or pathological
/// font dir (tens of thousands of entries per level, many matching
/// copies, symlink fan-out to distinct trees) was scanned and
/// collected in full before the first window, and every match was
/// then read and registered. These caps sit far above any real
/// install — a full Linux font tree is a few thousand files, the
/// Segoe family is ~20 faces, the substitute tiers a handful —
/// and past them the scan simply stops, keeping what it found.
#[derive(Clone, Copy)]
struct FontWalkLimits {
    /// Directory entries examined, error entries included.
    max_entries: usize,
    /// Directories attempted (canonicalize calls), so a long list
    /// of nonexistent probe dirs is bounded too, and the visited
    /// map can never outgrow this.
    max_dirs: usize,
    /// Matching files collected.
    max_matches: usize,
}

const FONT_WALK_LIMITS: FontWalkLimits = FontWalkLimits {
    max_entries: 65_536,
    max_dirs: 4_096,
    max_matches: 128,
};

/// All font files under `dirs` (walked recursively, bounded depth
/// and breadth so a huge system font tree stays cheap) whose
/// lowercase file name satisfies `pred`, in deterministic order.
fn font_files_matching(dirs: &[PathBuf], pred: impl Fn(&str) -> bool) -> Vec<PathBuf> {
    font_files_matching_with_limits(dirs, pred, FONT_WALK_LIMITS)
}

/// [`font_files_matching`] with explicit limits (split out so
/// tests can exercise the entry/dir caps on small fixtures).
fn font_files_matching_with_limits(
    dirs: &[PathBuf],
    pred: impl Fn(&str) -> bool,
    limits: FontWalkLimits,
) -> Vec<PathBuf> {
    struct Budget {
        limits: FontWalkLimits,
        entries_scanned: usize,
        dirs_attempted: usize,
    }
    impl Budget {
        fn exhausted(&self, matches: usize) -> bool {
            self.entries_scanned >= self.limits.max_entries || matches >= self.limits.max_matches
        }
    }
    fn walk(
        dir: &std::path::Path,
        depth: usize,
        pred: &impl Fn(&str) -> bool,
        // Canonical dir -> greatest remaining depth it was walked
        // with. A symlinked dir pointing at an ancestor (a common
        // way to share a font collection) would otherwise be
        // re-walked at every level: the depth bound stops it, but
        // branching multiplies the scan and registers the same
        // faces many times over at startup.
        visited: &mut std::collections::HashMap<PathBuf, usize>,
        budget: &mut Budget,
        out: &mut Vec<PathBuf>,
    ) {
        if budget.exhausted(out.len()) || budget.dirs_attempted >= budget.limits.max_dirs {
            return;
        }
        budget.dirs_attempted += 1;
        let Ok(canonical) = std::fs::canonicalize(dir) else {
            return;
        };
        if visited.get(&canonical).is_some_and(|&seen| seen >= depth) {
            return;
        }
        visited.insert(canonical, depth);
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries {
            if budget.exhausted(out.len()) {
                return;
            }
            // Count error entries too: a failing iterator must not
            // spin past the bound.
            budget.entries_scanned += 1;
            let Ok(entry) = entry else {
                continue;
            };
            let path = entry.path();
            // `file_type` comes from the directory entry itself;
            // only symlinks need a stat to learn whether they
            // point at a directory. Statting every entry made a
            // huge font dir (or one on a slow/network mount) a
            // startup hang even when nothing matched.
            let is_dir = match entry.file_type() {
                Ok(file_type) if file_type.is_symlink() => path.is_dir(),
                Ok(file_type) => file_type.is_dir(),
                Err(_) => path.is_dir(),
            };
            if is_dir {
                if depth > 0 {
                    walk(&path, depth - 1, pred, visited, budget, out);
                }
            } else if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                if pred(&name.to_ascii_lowercase()) {
                    out.push(path);
                }
            }
        }
    }
    let mut out = Vec::new();
    let mut visited = std::collections::HashMap::new();
    let mut budget = Budget {
        limits,
        entries_scanned: 0,
        dirs_attempted: 0,
    };
    for dir in dirs {
        if budget.exhausted(out.len()) {
            break;
        }
        walk(dir, 4, &pred, &mut visited, &mut budget, &mut out);
    }
    out.sort();
    out.dedup();
    out
}

/// Font container extensions fontique can register. `.otf`/`.ttc`
/// matter for user-installed faces (some distro/user packages ship
/// Liberation/Arimo only as OpenType); matching `.ttf` alone would
/// silently skip them and keep the wide system fallback.
fn has_font_extension(lower_name: &str) -> bool {
    [".ttf", ".otf", ".ttc"]
        .iter()
        .any(|ext| lower_name.ends_with(ext))
}

/// Whether a lowercase file name is a Segoe face (`segoeui.ttf`,
/// `segoeuib.ttf`, `segoeui-vf.ttf`, ...).
fn is_segoe_file(lower_name: &str) -> bool {
    lower_name.starts_with("segoe") && has_font_extension(lower_name)
}

/// Whether a lowercase file name is a genuine Microsoft Sans Serif
/// face (Windows `micross.ttf`, macOS Supplemental
/// `Microsoft Sans Serif.ttf`).
fn is_real_ms_sans_serif_file(lower_name: &str) -> bool {
    const STEMS: &[&str] = &[
        "microsoft sans serif",
        "micross",
        "microssbd",
        "mssansserif",
    ];
    has_font_extension(lower_name)
        && STEMS.iter().any(|stem| {
            lower_name
                .strip_prefix(stem)
                .is_some_and(|rest| rest.starts_with('.'))
        })
}

/// Substitute priority for a lowercase file name, lower is better:
/// Tahoma, then Liberation Sans, then Arimo (see
/// `register_ms_sans_serif_into`). The `name[` forms are variable-font
/// downloads (`Arimo[wght].ttf`, `LiberationSans[wght].ttf`), and
/// the plain `name.` forms are a lone face installed under the
/// bare family file name (`LiberationSans.ttf`, `Arimo.ttf`) with
/// no weight suffix.
fn substitute_priority(lower_name: &str) -> Option<usize> {
    if !has_font_extension(lower_name) {
        return None;
    }
    if lower_name.starts_with("tahoma") {
        Some(0)
    } else if lower_name.starts_with("liberationsans-")
        || lower_name.starts_with("liberationsans[")
        || lower_name.starts_with("liberationsans.")
    {
        Some(1)
    } else if lower_name.starts_with("arimo-")
        || lower_name.starts_with("arimo[")
        || lower_name.starts_with("arimo.")
    {
        Some(2)
    } else {
        None
    }
}

/// Largest font file we will load. The faces probed here are all
/// well under a few MiB (even as `.ttc` collections); anything bigger
/// is not one of them.
const MAX_FONT_FILE_BYTES: u64 = 32 * 1024 * 1024;

/// Read a candidate font file, bounded. Only regular files are read:
/// a FIFO, device or socket that happens to carry a font file name
/// (or a symlink to one, e.g. `/dev/zero`) must not hang or OOM
/// startup before the first window opens, and neither must a huge
/// regular file. The `take` bound also covers a file that grows
/// between the metadata check and the read.
pub(crate) fn read_font_file(path: &Path) -> Option<Vec<u8>> {
    use std::io::Read;
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > MAX_FONT_FILE_BYTES {
        return None;
    }
    let mut data = Vec::with_capacity(metadata.len() as usize);
    std::fs::File::open(path)
        .ok()?
        .take(MAX_FONT_FILE_BYTES + 1)
        .read_to_end(&mut data)
        .ok()?;
    (data.len() as u64 <= MAX_FONT_FILE_BYTES).then_some(data)
}

/// Aggregate bytes one startup registration may read and parse.
/// The walk caps matches at 128 and [`read_font_file`] caps each
/// file at 32 MiB, but nothing capped the total: a font dir full
/// of large matching copies was read and parsed in full before
/// the first window (128 x 32 MiB worst case). This sits far
/// above any real set — the whole Segoe family including emoji
/// is well under it, a substitute tier is a handful of faces —
/// and past it later files are skipped, keeping what registered.
const MAX_FONT_REGISTRATION_BYTES: u64 = 64 * 1024 * 1024;

/// Identity of an underlying font file for dedupe. Canonical
/// paths collapse symlinks but not hard links: the same file
/// under several names (a font dir full of hard-linked copies)
/// has a distinct canonical path per alias, so each alias was
/// re-read and re-registered, burning the aggregate budget that
/// later distinct faces needed. On Unix the (device, inode)
/// pair identifies the file itself; on Windows the (volume
/// serial, file index) pair from `GetFileInformationByHandle`
/// does the same. Where no identity can be read (missing file,
/// a filesystem reporting a zero Windows file index, any other
/// failure) the canonical path remains the key, exactly as
/// before identity dedupe.
#[derive(PartialEq, Eq, Hash)]
enum FontFileKey {
    #[cfg(any(unix, windows, test))]
    Identity {
        /// Device (Unix) or volume serial (Windows).
        scope: u64,
        /// Inode (Unix) or file index (Windows).
        id: u64,
    },
    Path(PathBuf),
}

/// Dedupe key for one registration attempt: the file identity
/// plus the collection scope and family presentation, so the
/// same file presented differently is a distinct registration
/// (see [`RegistrationBudget`]).
fn registration_key(
    file_key: FontFileKey,
    scope: &'static str,
    family_override: Option<&str>,
) -> (FontFileKey, &'static str, Option<String>) {
    (file_key, scope, family_override.map(str::to_string))
}

/// Windows identity key from a `BY_HANDLE_FILE_INFORMATION`
/// volume serial and file index. A zero file index is how
/// filesystems without file indices (FAT) report: unknown, not
/// an identity every file on the volume shares, so it yields
/// `None` and the caller falls back to path dedupe. Pure (raw
/// `u32`s, no Win32 types) so the alias-dedupe decision is
/// testable on any platform.
#[cfg(any(windows, test))]
fn windows_font_file_key(
    volume_serial_number: u32,
    file_index_high: u32,
    file_index_low: u32,
) -> Option<FontFileKey> {
    let index = (u64::from(file_index_high) << 32) | u64::from(file_index_low);
    (index != 0).then_some(FontFileKey::Identity {
        scope: u64::from(volume_serial_number),
        id: index,
    })
}

/// Windows file identity of the regular file at `canonical`
/// (already canonicalised, so symlinks are resolved and the
/// verbatim path form also covers names past `MAX_PATH`), or
/// `None` on any failure. Only regular files are opened: a
/// directory, pipe or device carrying a font file name must
/// not be opened here any more than in [`read_font_file`], and
/// the metadata check keeps that gate ahead of the open. The
/// handle asks for attribute access only (identity needs no
/// data read, so an unreadable or write-only face still
/// dedupes) with full sharing, so probing never blocks or is
/// blocked by a concurrent reader/writer/deleter; a failure
/// (locked file, access denied, zero file index) simply
/// leaves the caller on path dedupe.
#[cfg(windows)]
fn windows_font_file_key_for_path(canonical: &Path) -> Option<FontFileKey> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_NORMAL,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    if !std::fs::metadata(canonical)
        .map(|m| m.is_file())
        .unwrap_or(false)
    {
        return None;
    }
    let wide: Vec<u16> = canonical
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: `wide` is NUL-terminated and outlives the call;
    // the remaining arguments are plain values/null pointers as
    // CreateFileW documents. The handle is closed on every path
    // below.
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_BACKUP_SEMANTICS,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return None;
    }
    // SAFETY: BY_HANDLE_FILE_INFORMATION is plain data; zeroed
    // is a valid initial value and the call fills it on success.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: `handle` is a live file handle and `info` is a
    // valid, writable BY_HANDLE_FILE_INFORMATION.
    let ok = unsafe { GetFileInformationByHandle(handle, &mut info) } != 0;
    // SAFETY: `handle` came from the successful CreateFileW
    // above and is owned solely by this function.
    unsafe { CloseHandle(handle) };
    if !ok {
        return None;
    }
    windows_font_file_key(
        info.dwVolumeSerialNumber,
        info.nFileIndexHigh,
        info.nFileIndexLow,
    )
}

fn font_file_key(path: &Path) -> FontFileKey {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // `metadata` follows symlinks, so symlink and hard-link
        // aliases of one file share a key.
        if let Ok(metadata) = std::fs::metadata(path) {
            return FontFileKey::Identity {
                scope: metadata.dev(),
                id: metadata.ino(),
            };
        }
    }
    #[cfg(windows)]
    {
        // Canonicalise first (as the path key always did), then
        // upgrade to the file identity where one can be read;
        // hard-link aliases share an identity although their
        // canonical paths differ.
        if let Ok(canonical) = std::fs::canonicalize(path) {
            return windows_font_file_key_for_path(&canonical)
                .unwrap_or(FontFileKey::Path(canonical));
        }
    }
    // A path that cannot be canonicalised falls back to itself
    // (the read below then fails as before).
    FontFileKey::Path(std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()))
}

/// Shared registration budget: aggregate bytes plus the files
/// already attempted, so the same underlying file reached
/// through several names (symlinked font dirs, hard-link
/// aliases, a real-face file that is also a substitute
/// candidate) is read and registered once, not once per alias.
/// The family override is part of the dedupe key: the same file
/// presented under a different family name is a distinct
/// registration (e.g. hard-linked as both a Segoe face and a
/// Tahoma substitute), while the byte budget still bounds the
/// total. So is the collection scope: the real-face probe
/// validates in a throwaway collection, so a file already
/// registered in the main collection (hard-linked under a
/// Segoe name) must still be probed, or a usable real face
/// would look absent and a substitute would wrongly register. One budget spans all of startup registration (see
/// [`register_startup_fonts`]), not one per batch.
struct RegistrationBudget {
    remaining_bytes: u64,
    seen: std::collections::HashSet<(FontFileKey, &'static str, Option<String>)>,
}

impl RegistrationBudget {
    fn new() -> Self {
        Self {
            remaining_bytes: MAX_FONT_REGISTRATION_BYTES,
            seen: std::collections::HashSet::new(),
        }
    }
}

/// Register `files` against an explicit collection, optionally
/// under an overridden family name (split out so tests can use a
/// private collection instead of initialising the platform
/// backend via the shared one). Returns how many files actually
/// contributed a face: a corrupt/empty file that fontique
/// rejects must not count, or it would block the fallback chain
/// in `register_ms_sans_serif_into` (a broken `tahoma.ttf`
/// preventing Liberation Sans from ever being tried).
#[cfg(test)]
fn register_files_into(
    collection: &mut slint::fontique_011::fontique::Collection,
    files: &[PathBuf],
    family_override: Option<&str>,
) -> usize {
    register_files_into_with_budget(
        collection,
        files,
        family_override,
        "main",
        &mut RegistrationBudget::new(),
    )
}

/// `register_files_into` against a shared [`RegistrationBudget`].
/// `scope` names the destination collection for dedupe (see
/// [`RegistrationBudget`]).
fn register_files_into_with_budget(
    collection: &mut slint::fontique_011::fontique::Collection,
    files: &[PathBuf],
    family_override: Option<&str>,
    scope: &'static str,
    budget: &mut RegistrationBudget,
) -> usize {
    use slint::fontique_011::fontique::{self, FontInfoOverride};
    let mut registered = 0;
    for path in files {
        // Drop aliases of a file already attempted under the
        // same family presentation.
        let key = registration_key(font_file_key(path), scope, family_override);
        if !budget.seen.insert(key) {
            continue;
        }
        // Skip (without reading) a file that no longer fits the
        // aggregate budget; a smaller later face still can.
        if std::fs::metadata(path)
            .map(|m| m.len() > budget.remaining_bytes)
            .unwrap_or(false)
        {
            continue;
        }
        let Some(data) = read_font_file(path) else {
            continue;
        };
        // The file may have grown since the metadata check.
        let len = data.len() as u64;
        if len > budget.remaining_bytes {
            continue;
        }
        budget.remaining_bytes -= len;
        let blob = fontique::Blob::new(Arc::new(data));
        let override_info = family_override.map(|family_name| FontInfoOverride {
            family_name: Some(family_name),
            ..Default::default()
        });
        let families = collection.register_fonts(blob, override_info);
        if families.iter().any(|(_, fonts)| !fonts.is_empty()) {
            registered += 1;
        }
    }
    registered
}

/// Register the startup faces into Slint's shared font
/// collection: every `segoe*.ttf` found on disk (the toolbar
/// labels request "Segoe UI"; 0 registered means the family
/// stays unresolved and Slint uses its normal fallback), then
/// the "Microsoft Sans Serif" substitute described on
/// `register_ms_sans_serif_into`. Both batches share one
/// [`RegistrationBudget`]: with a fresh budget per batch the
/// aggregate cap was really twice
/// [`MAX_FONT_REGISTRATION_BYTES`] before the first window.
/// Registration order is unchanged (Segoe first, then the
/// substitute tiers), so which faces win is unchanged whenever
/// the combined set fits the budget. Returns how many files
/// each batch registered.
pub fn register_startup_fonts() -> (usize, usize) {
    let dirs = candidate_dirs();
    let segoe_files = font_files_matching(&dirs, is_segoe_file);
    let ms_files = font_files_matching(&dirs, |name| {
        is_real_ms_sans_serif_file(name) || substitute_priority(name).is_some()
    });
    let mut collection = slint::fontique_011::shared_collection();
    register_startup_fonts_into_with_budget(
        &mut collection,
        &segoe_files,
        &ms_files,
        &mut RegistrationBudget::new(),
    )
}

/// [`register_startup_fonts`] against an explicit collection and
/// file lists (split out so tests can use a private collection).
#[cfg(test)]
fn register_startup_fonts_into(
    collection: &mut slint::fontique_011::fontique::Collection,
    segoe_files: &[PathBuf],
    ms_files: &[PathBuf],
) -> (usize, usize) {
    register_startup_fonts_into_with_budget(
        collection,
        segoe_files,
        ms_files,
        &mut RegistrationBudget::new(),
    )
}

/// `register_startup_fonts_into` against a shared budget.
fn register_startup_fonts_into_with_budget(
    collection: &mut slint::fontique_011::fontique::Collection,
    segoe_files: &[PathBuf],
    ms_files: &[PathBuf],
    budget: &mut RegistrationBudget,
) -> (usize, usize) {
    let segoe = register_files_into_with_budget(collection, segoe_files, None, "main", budget);
    let ms = register_ms_sans_serif_into_with_budget(collection, ms_files, budget);
    (segoe, ms)
}

/// Register a metric-compatible substitute under the family name
/// "Microsoft Sans Serif". the desktop UI dialogs and the command list
/// request MS Sans Serif; macOS/Linux have no such face so Slint was
/// falling back to an unrelated, wider system font that clipped the
/// fixed-layout dialog captions. Preference order:
///
/// 1. `tahoma*.ttf` — Wine substitutes MS Sans Serif with Tahoma
///    (matching metrics), so presenting Tahoma under the requested
///    family name makes our rasterization track the reference's.
///    `tahomabd` carries the bold weight so fontique matches it for
///    bold runs automatically.
/// 2. Liberation Sans (then Arimo) — Arial-metric faces commonly
///    installed on Linux; much closer to MS Sans Serif widths than
///    the Noto/DejaVu default fallback.
///
/// Skipped when the REAL `Microsoft Sans Serif` face is present
/// and usable (macOS ships `Microsoft Sans Serif.ttf` under
/// `/System/Library/Fonts/Supplemental`; Windows resolves the family
/// from its own system collection): registering a substitute under
/// the same family name would give fontique two claimants and could
/// silently re-break the round-24 font fix. Candidates are found by
/// filename (fontique family queries can't run before registration
/// completes) but must actually contribute a face: a corrupt/empty
/// real-face file in a user font dir must not suppress the
/// substitute, exactly like a broken substitute tier falls through
/// to the next tier instead of leaving the wide system fallback in
/// place.
#[cfg(test)]
fn register_ms_sans_serif_into(
    collection: &mut slint::fontique_011::fontique::Collection,
    files: &[PathBuf],
) -> usize {
    register_ms_sans_serif_into_with_budget(collection, files, &mut RegistrationBudget::new())
}

/// `register_ms_sans_serif_into` against a shared budget (the
/// real-face probe and every substitute tier draw on it too).
fn register_ms_sans_serif_into_with_budget(
    collection: &mut slint::fontique_011::fontique::Collection,
    files: &[PathBuf],
    budget: &mut RegistrationBudget,
) -> usize {
    let mut real: Vec<PathBuf> = Vec::new();
    let mut tiers: [Vec<PathBuf>; 3] = Default::default();
    for file in files {
        let Some(name) = file
            .file_name()
            .and_then(|n| n.to_str())
            .map(|n| n.to_ascii_lowercase())
        else {
            continue;
        };
        if is_real_ms_sans_serif_file(&name) {
            real.push(file.clone());
        } else if let Some(priority) = substitute_priority(&name) {
            tiers[priority].push(file.clone());
        }
    }
    if !real.is_empty() {
        // Only a candidate that actually contributes a face counts
        // as the real face being present. Validate in a throwaway
        // collection so a usable real face keeps the old behaviour
        // exactly (nothing registered here — the system collection
        // already resolves it); broken candidates fall through to
        // the substitute tiers below.
        use slint::fontique_011::fontique::{Collection, CollectionOptions};
        let mut probe = Collection::new(CollectionOptions {
            shared: false,
            system_fonts: false,
        });
        if register_files_into_with_budget(&mut probe, &real, None, "probe", budget) > 0 {
            return 0;
        }
    }
    for tier in &tiers {
        let registered = register_files_into_with_budget(
            collection,
            tier,
            Some("Microsoft Sans Serif"),
            "main",
            budget,
        );
        if registered > 0 {
            return registered;
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidate_dirs_are_absolute_and_unique() {
        let dirs = candidate_dirs();
        assert!(!dirs.is_empty());
        assert!(dirs.iter().all(|d| d.is_absolute()));
        let mut deduped = dirs.clone();
        deduped.sort();
        deduped.dedup();
        assert_eq!(deduped.len(), dirs.len());
    }

    #[test]
    fn candidate_dirs_reject_empty_or_relative_home_and_xdg() {
        // A blank/relative HOME must not yield CWD-relative probe
        // dirs; a relative XDG_DATA_HOME is invalid per spec.
        for home in [None, Some(Path::new("")), Some(Path::new("relative"))] {
            let dirs = candidate_dirs_from(home, Some(Path::new("also/relative")), vec![]);
            assert!(dirs.iter().all(|d| d.is_absolute()), "home {home:?}");
            assert!(
                !dirs.iter().any(|d| d.ends_with(".local/share/fonts")),
                "home {home:?}"
            );
        }
        // HOME=/ would repeat /Library/Fonts without dedup.
        let dirs = candidate_dirs_from(Some(Path::new("/")), None, vec![]);
        let mut deduped = dirs.clone();
        deduped.sort();
        deduped.dedup();
        assert_eq!(deduped.len(), dirs.len());
        // Absolute XDG_DATA_HOME is probed even without a HOME.
        let dirs = candidate_dirs_from(None, Some(Path::new("/xdg/data")), vec![]);
        assert!(dirs.contains(&PathBuf::from("/xdg/data/fonts")));
        let dirs = candidate_dirs_from(
            Some(Path::new("/home/u")),
            Some(Path::new("/xdg/data")),
            vec![],
        );
        assert!(dirs.contains(&PathBuf::from("/xdg/data/fonts")));
        assert!(dirs.contains(&PathBuf::from("/home/u/.local/share/fonts")));
    }

    #[test]
    fn font_name_matchers_cover_containers_and_variable_fonts() {
        assert!(is_segoe_file("segoeui.ttf"));
        assert!(is_segoe_file("segoeuib.otf"));
        assert!(!is_segoe_file("segoeui.txt"));
        assert!(is_real_ms_sans_serif_file("microsoft sans serif.ttf"));
        assert!(is_real_ms_sans_serif_file("micross.ttf"));
        assert!(is_real_ms_sans_serif_file("mssansserif.ttc"));
        assert!(!is_real_ms_sans_serif_file("micross2.ttf"));
        assert_eq!(substitute_priority("tahoma.ttf"), Some(0));
        assert_eq!(substitute_priority("tahomabd.ttf"), Some(0));
        assert_eq!(substitute_priority("liberationsans-regular.otf"), Some(1));
        assert_eq!(substitute_priority("liberationsans[wght].ttf"), Some(1));
        assert_eq!(substitute_priority("arimo-regular.ttf"), Some(2));
        assert_eq!(substitute_priority("arimo[wght].ttf"), Some(2));
        // Wider defaults and unrelated faces stay unregistered.
        assert_eq!(substitute_priority("dejavusans.ttf"), None);
        assert_eq!(substitute_priority("notosans-regular.ttf"), None);
        assert_eq!(substitute_priority("liberationserif-regular.ttf"), None);
        assert_eq!(substitute_priority("arimo-regular.txt"), None);
    }

    #[test]
    fn register_files_does_not_count_garbage() {
        // A corrupt/empty substitute file must report 0 so the
        // fallback chain moves on to the next tier. Uses a private
        // collection: the shared one initialises the platform
        // backend and needs a display.
        use slint::fontique_011::fontique::{Collection, CollectionOptions};
        let mut collection = Collection::new(CollectionOptions {
            shared: false,
            system_fonts: false,
        });
        let root =
            std::env::temp_dir().join(format!("openrecorder-fonts-garbage-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let garbage = root.join("tahoma.ttf");
        std::fs::write(&garbage, b"not a font").unwrap();
        let empty = root.join("tahomabd.ttf");
        std::fs::write(&empty, b"").unwrap();
        let registered = register_files_into(
            &mut collection,
            &[garbage, empty],
            Some("Microsoft Sans Serif"),
        );
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(registered, 0);
        // Positive control where a real face is on disk.
        let real = Path::new("/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf");
        if real.exists() {
            assert_eq!(
                register_files_into(
                    &mut collection,
                    &[real.to_path_buf()],
                    Some("Microsoft Sans Serif")
                ),
                1
            );
        }
    }

    #[test]
    fn font_files_matching_walks_subdirs() {
        let root =
            std::env::temp_dir().join(format!("openrecorder-fonts-test-{}", std::process::id()));
        let nested = root.join("truetype").join("liberation");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("LiberationSans-Regular.ttf"), b"x").unwrap();
        std::fs::write(nested.join("LiberationSans-Bold.ttf"), b"x").unwrap();
        std::fs::write(nested.join("DejaVuSans.ttf"), b"x").unwrap();
        let files = font_files_matching(std::slice::from_ref(&root), |name| {
            name.starts_with("liberationsans-") && name.ends_with(".ttf")
        });
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(files.len(), 2);
    }

    #[test]
    fn read_font_file_rejects_non_regular_and_oversized() {
        let root =
            std::env::temp_dir().join(format!("openrecorder-fonts-bounded-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        // A directory carrying a font name is not a regular file.
        let dir = root.join("tahoma.ttf");
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(read_font_file(&dir), None);
        // Oversized regular file (sparse, so this stays cheap).
        let huge = root.join("segoeui.ttf");
        let file = std::fs::File::create(&huge).unwrap();
        file.set_len(MAX_FONT_FILE_BYTES + 1).unwrap();
        drop(file);
        assert_eq!(read_font_file(&huge), None);
        // Ordinary small file still reads.
        let small = root.join("arimo-regular.ttf");
        std::fs::write(&small, b"font bytes").unwrap();
        assert_eq!(read_font_file(&small).as_deref(), Some(&b"font bytes"[..]));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn font_files_matching_bounds_collected_matches() {
        // Depth and symlink cycles were already bounded, but the
        // breadth was not: a font dir stuffed with matching files
        // (duplicated Segoe/Tahoma copies, a pathological user font
        // dir) was collected in full at startup, then every file
        // was read and registered. The walk must stop collecting
        // past a generous bound no real Segoe/substitute set
        // approaches.
        let root =
            std::env::temp_dir().join(format!("openrecorder-fonts-breadth-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        for i in 0..200 {
            std::fs::write(root.join(format!("segoe{i:03}.ttf")), b"x").unwrap();
        }
        let files = font_files_matching(std::slice::from_ref(&root), is_segoe_file);
        let _ = std::fs::remove_dir_all(&root);
        assert!(!files.is_empty(), "{files:?}");
        assert!(files.len() <= 128, "collected {} matches", files.len());
    }

    #[test]
    fn font_files_matching_bounds_entries_and_dirs_scanned() {
        // The entry and dir caps, exercised at small limits: a
        // font tree with far more entries/subdirs than the budget
        // must stop scanning instead of walking it all at startup,
        // while still returning what it found within the budget.
        let root =
            std::env::temp_dir().join(format!("openrecorder-fonts-caps-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        for i in 0..20 {
            std::fs::write(root.join(format!("segoe{i:02}.ttf")), b"x").unwrap();
        }
        // Every entry matches, so the entry cap is directly
        // visible in the result count.
        let files = font_files_matching_with_limits(
            std::slice::from_ref(&root),
            is_segoe_file,
            FontWalkLimits {
                max_entries: 5,
                max_dirs: 100,
                max_matches: 100,
            },
        );
        assert_eq!(files.len(), 5, "{files:?}");

        // One matching file per subdir: the dir cap (root counts
        // as the first attempted dir) bounds how many subdirs are
        // entered, however many exist.
        let _ = std::fs::remove_dir_all(&root);
        for i in 0..20 {
            let sub = root.join(format!("family{i:02}"));
            std::fs::create_dir_all(&sub).unwrap();
            std::fs::write(sub.join("segoeui.ttf"), b"x").unwrap();
        }
        let files = font_files_matching_with_limits(
            std::slice::from_ref(&root),
            is_segoe_file,
            FontWalkLimits {
                max_entries: 10_000,
                max_dirs: 3,
                max_matches: 100,
            },
        );
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(files.len(), 2, "{files:?}");
    }

    #[cfg(unix)]
    #[test]
    fn font_files_matching_does_not_rewalk_symlink_cycles() {
        let root =
            std::env::temp_dir().join(format!("openrecorder-fonts-cycle-{}", std::process::id()));
        let nested = root.join("truetype");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("LiberationSans-Regular.ttf"), b"x").unwrap();
        // Symlinked dir back to the root: without the visited set
        // the same face is collected once per cycle level.
        std::os::unix::fs::symlink(&root, nested.join("loop")).unwrap();
        std::os::unix::fs::symlink(&nested, root.join("alias")).unwrap();
        let files = font_files_matching(std::slice::from_ref(&root), |name| {
            name.starts_with("liberationsans-") && name.ends_with(".ttf")
        });
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(files.len(), 1, "{files:?}");
    }

    #[test]
    fn substitute_priority_covers_plain_stem_files() {
        // A lone face installed under the plain family file name
        // (no `-Regular` suffix, no variable-font bracket) is
        // still that family: skipping it kept the wide system
        // fallback that clips the fixed-layout dialogs.
        assert_eq!(substitute_priority("liberationsans.ttf"), Some(1));
        assert_eq!(substitute_priority("liberationsans.otf"), Some(1));
        assert_eq!(substitute_priority("arimo.ttf"), Some(2));
        assert_eq!(substitute_priority("arimo.ttc"), Some(2));
        // Neighbouring families sharing the stem prefix stay out.
        assert_eq!(substitute_priority("liberationsansnarrow.ttf"), None);
        assert_eq!(substitute_priority("arimobold.ttf"), None);
    }

    #[test]
    fn register_files_bounds_aggregate_bytes_and_drops_duplicates() {
        // The walk caps matches (128) and each file (32 MiB), but
        // nothing capped the aggregate: a font dir full of large
        // matching copies/aliases was read and parsed in full
        // before the first window (128 x 32 MiB worst case), and
        // the same underlying file under several names was read
        // and registered once per alias.
        use slint::fontique_011::fontique::{Collection, CollectionOptions};
        let real = Path::new("/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf");
        if !real.exists() {
            return;
        }
        let root = std::env::temp_dir().join(format!(
            "openrecorder-fonts-aggregate-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        // Hard links to one local copy: many matching paths, no
        // data copies (temp dir may be another filesystem).
        let local = root.join("source.ttf");
        std::fs::copy(real, &local).unwrap();
        let mut files = Vec::new();
        for i in 0..200 {
            let path = root.join(format!("segoe{i:03}.ttf"));
            std::fs::hard_link(&local, &path).unwrap();
            files.push(path);
        }
        let mut collection = Collection::new(CollectionOptions {
            shared: false,
            system_fonts: false,
        });
        let registered = register_files_into(&mut collection, &files, None);
        let _ = std::fs::remove_dir_all(&root);
        // All 200 paths are hard links to one inode, so exactly
        // one registration survives dedupe (the aggregate cap
        // alone used to let ~160 of them through).
        assert_eq!(registered, 1);
    }

    #[cfg(unix)]
    #[test]
    fn register_files_drops_symlink_aliases_of_same_file() {
        use slint::fontique_011::fontique::{Collection, CollectionOptions};
        let real = Path::new("/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf");
        if !real.exists() {
            return;
        }
        let root =
            std::env::temp_dir().join(format!("openrecorder-fonts-alias-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let alias = root.join("segoeui.ttf");
        std::os::unix::fs::symlink(real, &alias).unwrap();
        let mut collection = Collection::new(CollectionOptions {
            shared: false,
            system_fonts: false,
        });
        let registered = register_files_into(&mut collection, &[real.to_path_buf(), alias], None);
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(registered, 1);
    }

    #[test]
    fn register_files_drops_hard_link_aliases_of_same_file() {
        // Hard links have distinct canonical paths, so path-based
        // dedupe re-read and re-registered the same underlying
        // file once per alias, burning the aggregate budget that
        // later distinct faces needed.
        use slint::fontique_011::fontique::{Collection, CollectionOptions};
        let real = Path::new("/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf");
        if !real.exists() {
            return;
        }
        let root = std::env::temp_dir().join(format!(
            "openrecorder-fonts-hardlink-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let local = root.join("source.ttf");
        std::fs::copy(real, &local).unwrap();
        let mut files = Vec::new();
        for i in 0..3 {
            let path = root.join(format!("segoe{i}.ttf"));
            std::fs::hard_link(&local, &path).unwrap();
            files.push(path);
        }
        let mut collection = Collection::new(CollectionOptions {
            shared: false,
            system_fonts: false,
        });
        let registered = register_files_into(&mut collection, &files, None);
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(registered, 1);
    }

    #[test]
    fn startup_batches_share_one_registration_budget() {
        // The Segoe and MS Sans Serif batches each used to get a
        // fresh aggregate budget, so startup could read and parse
        // twice the cap before the first window. One shared
        // budget must span both, in the original order.
        use slint::fontique_011::fontique::{Collection, CollectionOptions};
        let real = Path::new("/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf");
        if !real.exists() {
            return;
        }
        let root = std::env::temp_dir().join(format!(
            "openrecorder-fonts-shared-budget-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        // Distinct inodes (copies, not links) with identical
        // content, one per batch.
        let segoe = root.join("segoeui.ttf");
        std::fs::copy(real, &segoe).unwrap();
        let tahoma = root.join("tahoma.ttf");
        std::fs::copy(real, &tahoma).unwrap();
        let file_len = std::fs::metadata(real).unwrap().len();

        // Budget for exactly one file: Segoe (first) registers,
        // the substitute no longer fits.
        let mut collection = Collection::new(CollectionOptions {
            shared: false,
            system_fonts: false,
        });
        let mut budget = RegistrationBudget {
            remaining_bytes: file_len,
            seen: Default::default(),
        };
        let counts = register_startup_fonts_into_with_budget(
            &mut collection,
            std::slice::from_ref(&segoe),
            std::slice::from_ref(&tahoma),
            &mut budget,
        );
        assert_eq!(counts, (1, 0));
        assert_eq!(budget.remaining_bytes, 0);

        // With room for both, both register: sharing the budget
        // does not change which faces win.
        let mut collection = Collection::new(CollectionOptions {
            shared: false,
            system_fonts: false,
        });
        let counts = register_startup_fonts_into(
            &mut collection,
            std::slice::from_ref(&segoe),
            std::slice::from_ref(&tahoma),
        );
        assert_eq!(counts, (1, 1));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn windows_font_identity_dedupes_hard_link_aliases() {
        // Windows hard links have distinct canonical paths, so
        // path-based dedupe re-read and re-registered the same
        // underlying font file once per alias, burning the shared
        // aggregate budget. The (volume serial, file index) pair
        // from GetFileInformationByHandle identifies the file
        // itself: two aliases report the same pair and must
        // collapse under the same scope/family presentation,
        // while a different presentation of the same file stays
        // a distinct registration.
        let mut budget = RegistrationBudget::new();
        let alias_a = windows_font_file_key(0x1234_5678, 0, 42).unwrap();
        assert!(budget.seen.insert(registration_key(alias_a, "main", None)));
        // Second hard-link alias: same identity, same
        // presentation -> dropped.
        let alias_b = windows_font_file_key(0x1234_5678, 0, 42).unwrap();
        assert!(!budget.seen.insert(registration_key(alias_b, "main", None)));
        // Same file under a family override, and in the probe
        // scope, are distinct registrations (see
        // RegistrationBudget).
        let alias_c = windows_font_file_key(0x1234_5678, 0, 42).unwrap();
        assert!(budget.seen.insert(registration_key(
            alias_c,
            "main",
            Some("Microsoft Sans Serif")
        )));
        let alias_d = windows_font_file_key(0x1234_5678, 0, 42).unwrap();
        assert!(budget.seen.insert(registration_key(alias_d, "probe", None)));
        // A different volume or a different file index is a
        // different file, however the index splits across the
        // high/low DWORDs.
        for (volume, high, low) in [
            (0x8765_4321, 0, 42),
            (0x1234_5678, 0, 43),
            (0x1234_5678, 1, 42),
            (0x1234_5678, 42, 0),
        ] {
            let other = windows_font_file_key(volume, high, low).unwrap();
            assert!(
                budget.seen.insert(registration_key(other, "main", None)),
                "volume {volume:#x} index {high}:{low}"
            );
        }
        // A zero file index is how filesystems without file
        // indices (FAT) report: unknown, not an identity every
        // file on the volume shares, so the caller falls back
        // to path dedupe.
        assert!(windows_font_file_key(0x1234_5678, 0, 0).is_none());
    }

    #[test]
    fn broken_real_face_file_does_not_block_substitute() {
        // Presence of the real face is checked by filename, so a
        // corrupt/empty `micross.ttf` in a user font dir used to
        // suppress the substitute entirely — the same failure the
        // tier fall-through already guards against for a broken
        // `tahoma.ttf` — leaving the wide system fallback in
        // place. A real-face file that contributes no face must
        // fall through to the substitute tiers.
        use slint::fontique_011::fontique::{Collection, CollectionOptions};
        let real = Path::new("/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf");
        if !real.exists() {
            return;
        }
        let mut collection = Collection::new(CollectionOptions {
            shared: false,
            system_fonts: false,
        });
        let root = std::env::temp_dir().join(format!(
            "openrecorder-fonts-broken-real-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let broken = root.join("micross.ttf");
        std::fs::write(&broken, b"not a font").unwrap();
        let empty = root.join("Microsoft Sans Serif.ttf");
        std::fs::write(&empty, b"").unwrap();
        let registered =
            register_ms_sans_serif_into(&mut collection, &[broken, empty, real.to_path_buf()]);
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(registered, 1);
    }
}
