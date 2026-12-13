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

use std::path::PathBuf;
use std::sync::Arc;

/// Directories that may contain Windows font files, in probe order.
fn candidate_dirs() -> Vec<PathBuf> {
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
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        dirs.push(home.join("Library/Fonts"));
        dirs.push(home.join(".local/share/fonts"));
        dirs.push(home.join(".fonts"));
        // Wine prefixes commonly carry the real Segoe UI files.
        dirs.push(home.join(".wine-mr/drive_c/windows/Fonts"));
        dirs.push(home.join(".wine/drive_c/windows/Fonts"));
    }
    // Bundled Wine builds keep Windows fonts under share/wine/fonts
    // inside the .app (e.g. MetaTrader's shared Wine ships segoeui.ttf).
    if let Ok(apps) = std::fs::read_dir("/Applications") {
        for app in apps.flatten() {
            let path = app.path();
            if path.extension().and_then(|e| e.to_str()) != Some("app") {
                continue;
            }
            dirs.push(path.join("Contents/SharedSupport/wine/share/wine/fonts"));
            dirs.push(path.join("Contents/Resources/wine/share/wine/fonts"));
        }
    }
    dirs
}

/// All font files under `dirs` (walked recursively, bounded depth so a
/// huge system font tree stays cheap) whose lowercase file name
/// satisfies `pred`, in deterministic order.
fn font_files_matching(dirs: &[PathBuf], pred: impl Fn(&str) -> bool) -> Vec<PathBuf> {
    fn walk(
        dir: &std::path::Path,
        depth: usize,
        pred: &impl Fn(&str) -> bool,
        out: &mut Vec<PathBuf>,
    ) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if depth > 0 {
                    walk(&path, depth - 1, pred, out);
                }
            } else if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                if pred(&name.to_ascii_lowercase()) {
                    out.push(path);
                }
            }
        }
    }
    let mut out = Vec::new();
    for dir in dirs {
        walk(dir, 4, &pred, &mut out);
    }
    out.sort();
    out.dedup();
    out
}

/// Register every file in `files` into the shared collection,
/// optionally under an overridden family name. Returns how many were
/// registered.
fn register_files(files: &[PathBuf], family_override: Option<&str>) -> usize {
    use slint::fontique_011::fontique::{self, FontInfoOverride};
    let mut registered = 0;
    for path in files {
        let Ok(data) = std::fs::read(path) else {
            continue;
        };
        let blob = fontique::Blob::new(Arc::new(data));
        let override_info = family_override.map(|family_name| FontInfoOverride {
            family_name: Some(family_name),
            ..Default::default()
        });
        let mut collection = slint::fontique_011::shared_collection();
        collection.register_fonts(blob, override_info);
        registered += 1;
    }
    registered
}

/// Register every `segoe*.ttf` found on disk into Slint's shared font
/// collection. Returns the number of font files registered; 0 means the
/// family stays unresolved and Slint uses its normal fallback.
pub fn register_segoe_ui() -> usize {
    let files = font_files_matching(&candidate_dirs(), |name| {
        name.starts_with("segoe") && name.ends_with(".ttf")
    });
    register_files(&files, None)
}

/// Whether a genuine `Microsoft Sans Serif`/`micross` face exists on
/// disk — checked by filename in the system font dirs (fontique family
/// queries can't run before registration completes).
fn real_ms_sans_serif_present() -> bool {
    const NAMES: &[&str] = &["microsoft sans serif.ttf", "micross.ttf", "microssbd.ttf"];
    !font_files_matching(&candidate_dirs(), |name| NAMES.contains(&name)).is_empty()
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
/// Skipped entirely when the REAL `Microsoft Sans Serif` face is
/// present (macOS ships `MSSansSerif.ttf` under
/// `/System/Library/Fonts/Supplemental`; Windows resolves the family
/// from its own system collection): registering a substitute under
/// the same family name would give fontique two claimants and could
/// silently re-break the round-24 font fix.
/// Returns the number of font files registered.
pub fn register_ms_sans_serif() -> usize {
    if real_ms_sans_serif_present() {
        return 0;
    }
    let dirs = candidate_dirs();
    for prefix in ["tahoma", "liberationsans-", "arimo-"] {
        let files = font_files_matching(&dirs, |name| {
            name.starts_with(prefix) && name.ends_with(".ttf")
        });
        let registered = register_files(&files, Some("Microsoft Sans Serif"));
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
}
