//! Direct `CGWindowListCopyWindowInfo` access — a implementation of cross-platform design
//! `MacOSBackend.GetOnscreenWindows`/`WindowInfo`. xcap's `Window` API
//! does not expose `kCGWindowLayer` (needed for the specified
//! `GetFrontWindow`/`GetWindowTitles` layer-0 filter) and its capture
//! path uses `kCGWindowListOptionAll` instead of the specified'
//! `kCGWindowListOptionOnScreenOnly`.

use std::ffi::c_void;

use core_foundation::base::TCFType;
use core_foundation::dictionary::CFDictionary;
use core_foundation::number::CFNumber;
use core_foundation::string::CFString;
use core_graphics::display::CGDisplay;
use core_graphics::window::{
    kCGWindowListExcludeDesktopElements, kCGWindowListOptionAll, kCGWindowListOptionOnScreenOnly,
    CGWindowListOption,
};

/// One `CGWindowListCopyWindowInfo` row — cross-platform design `WindowInfo`.
#[derive(Debug, Clone)]
pub struct WindowEntry {
    /// `kCGWindowOwnerName` (the app name used by activate/AppleScript).
    pub owner: String,
    /// `kCGWindowOwnerPID` — the owning process id. The process-identity
    /// analogue of the specified `foregroundWindow == this.Handle` /
    /// own-process checks: robust where `owner` (a display name) is not
    /// — a renamed binary or localized app name cannot spoof it
    /// (w2-backend-semantics 6.3 / bead `open-recorder-rs-qa3`). `-1`
    /// when the key is absent (never happens for real windows).
    pub owner_pid: i32,
    /// `kCGWindowName` — may be empty.
    pub name: String,
    /// `kCGWindowLayer` — 0 for ordinary app windows.
    pub layer: i32,
    /// `kCGWindowBounds` as `(x, y, width, height)` in points; `None`
    /// when the key is absent (the specified `WindowInfo` defaults all four
    /// fields to 0 in that case).
    pub bounds: Option<(f64, f64, f64, f64)>,
}

impl WindowEntry {
    /// `GetFrontWindowBounds`: `(int)X, (int)Y, (int)(X+Width),
    /// (int)(Y+Height)` — each component truncated independently, and a
    /// missing bounds dict yields the all-zero rect, not `None`.
    pub fn bounds_rect(&self) -> crate::primitives::Rect {
        let (x, y, w, h) = self.bounds.unwrap_or((0.0, 0.0, 0.0, 0.0));
        crate::primitives::Rect::new(x as i32, y as i32, (x + w) as i32, (y + h) as i32)
    }
}

fn dict_value(dict: &CFDictionary, key: &str) -> Option<*const c_void> {
    let k = CFString::new(key);
    dict.find(k.as_concrete_TypeRef() as *const c_void)
        .map(|item| *item)
}

fn number_f64(dict: &CFDictionary, key: &str) -> Option<f64> {
    let ptr = dict_value(dict, key)?;
    if ptr.is_null() {
        return None;
    }
    // SAFETY: window-info values for these keys are always CFNumber.
    let n = unsafe { CFNumber::wrap_under_get_rule(ptr as _) };
    n.to_f64()
}

fn number_i32(dict: &CFDictionary, key: &str) -> Option<i32> {
    let ptr = dict_value(dict, key)?;
    if ptr.is_null() {
        return None;
    }
    // SAFETY: pid/layer-style values are CFNumber.
    let n = unsafe { CFNumber::wrap_under_get_rule(ptr as _) };
    n.to_i32()
}

fn string_value(dict: &CFDictionary, key: &str) -> String {
    let Some(ptr) = dict_value(dict, key) else {
        return String::new();
    };
    if ptr.is_null() {
        return String::new();
    }
    // SAFETY: name/owner values are CFString (or absent).
    let s = unsafe { CFString::wrap_under_get_rule(ptr as _) }.to_string();
    // Apply the title bound every backend shares, in characters.
    // A long title is truncated at that bound, never dropped
    // whole: dropping it made the window invisible to title
    // matching (and to the front-window check) once its UTF-8
    // form passed ~1 KiB, while other platforms still matched
    // the same title.
    crate::backends::window_title::bound_window_title(s)
}

fn parse_entry(dict: &CFDictionary) -> WindowEntry {
    let bounds = dict_value(dict, "kCGWindowBounds").and_then(|ptr| {
        if ptr.is_null() {
            return None;
        }
        // SAFETY: kCGWindowBounds is a CFDictionary of X/Y/Width/Height.
        let b = unsafe { CFDictionary::wrap_under_get_rule(ptr as _) };
        // `CFDictGetDouble` defaults each missing key to 0 — a
        // partial bounds dict keeps the present components, it does
        // NOT collapse the whole rect to all-zero.
        Some((
            number_f64(&b, "X").unwrap_or(0.0),
            number_f64(&b, "Y").unwrap_or(0.0),
            number_f64(&b, "Width").unwrap_or(0.0),
            number_f64(&b, "Height").unwrap_or(0.0),
        ))
    });
    WindowEntry {
        owner: string_value(dict, "kCGWindowOwnerName"),
        owner_pid: number_i32(dict, "kCGWindowOwnerPID").unwrap_or(-1),
        name: string_value(dict, "kCGWindowName"),
        // `(int)CFDictGetDouble(...)` — truncate like `as i32`.
        layer: number_f64(dict, "kCGWindowLayer").unwrap_or(0.0) as i32,
        bounds,
    }
}

/// `None` when the window server gave no answer at all — kept
/// distinct from a successful empty list so callers can warn
/// "lookup unavailable" instead of silently reporting every
/// title as not found.
fn windows_with_options(option: CGWindowListOption) -> Option<Vec<WindowEntry>> {
    let arr = CGDisplay::window_list_info(option, None)?;
    Some(
        arr.iter()
            .filter_map(|item| {
                let ptr = *item;
                if ptr.is_null() {
                    return None;
                }
                // SAFETY: each element is a CFDictionaryRef.
                let dict = unsafe { CFDictionary::wrap_under_get_rule(ptr as _) };
                Some(parse_entry(&dict))
            })
            .collect(),
    )
}

/// `GetOnscreenWindows` — every on-screen window in z-order
/// (front-to-back), all layers. Minimized (Dock-icon) windows are
/// absent; use [`all_windows`] for the `EnumDesktopWindows`-equivalent
/// set that includes them.
pub fn onscreen_windows() -> Option<Vec<WindowEntry>> {
    windows_with_options(kCGWindowListOptionOnScreenOnly)
}

/// The `EnumDesktopWindows` + `IsWindowVisible` analogue (W4-M3): every
/// top-level window the WindowServer tracks — on-screen windows PLUS
/// minimized-to-Dock windows, which `kCGWindowListOptionOnScreenOnly`
/// drops. `CGWindowListCopyWindowInfo` has no "on-screen-or-minimized"
/// option, so `kCGWindowListOptionAll` is the only way to see iconic
/// windows; it also surfaces windows on inactive Spaces and hidden
/// apps — over-inclusive vs the Windows input-desktop scope, but
/// strictly better than missing minimized windows entirely (WINDOW
/// EXISTS / WAIT FOR WINDOW / SWITCH|CLOSE|MOVE WINDOW all operate on
/// iconic windows in the specified behaviour). Desktop elements are excluded.
pub fn all_windows() -> Option<Vec<WindowEntry>> {
    windows_with_options(kCGWindowListOptionAll | kCGWindowListExcludeDesktopElements)
}

/// `GetFrontWindow` — first z-order window with `Layer == 0` and a
/// non-empty name. Stays on-screen-only: a minimized window is never
/// the frontmost window (same as `GetForegroundWindow`, which never
/// returns an iconic HWND).
pub fn front_window() -> Option<WindowEntry> {
    front_window_checked().flatten()
}

/// [`front_window`] keeping "enumeration failed" (`None`)
/// distinct from "no front window" (`Some(None)`) — IF WINDOW
/// IN FOCUS must warn unavailable for the former instead of
/// silently reporting not-in-focus forever.
pub fn front_window_checked() -> Option<Option<WindowEntry>> {
    Some(
        onscreen_windows()?
            .into_iter()
            .find(|w| w.layer == 0 && !w.name.is_empty()),
    )
}

/// `GetWindowTitles` — layer-0 named windows, distinct titles in
/// z-order. Uses [`all_windows`] like the Windows backend's
/// `GetDesktopWindowsTitles` (EnumDesktopWindows + IsWindowVisible
/// includes iconic windows), so minimized windows' titles are offered.
/// `GetWindowTitles` keeping "enumeration failed" (`None`)
/// distinct from "no titled windows" (`Some([])`).
pub fn window_titles_checked() -> Option<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    for w in all_windows()? {
        if w.layer == 0 && !w.name.is_empty() && !out.contains(&w.name) {
            out.push(w.name);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Invariants that hold even on a headless/minimal session: every
    /// parsed entry has sane geometry and the layer-0 filters behave.
    #[test]
    fn window_list_parses_and_filters() {
        let all = onscreen_windows().unwrap_or_default();
        for w in &all {
            assert!(w.bounds.is_none_or(|(_, _, wd, ht)| wd >= 0.0 && ht >= 0.0));
        }
        // `front_window` is the first layer-0 named window in z-order.
        let expected = all.iter().find(|w| w.layer == 0 && !w.name.is_empty());
        let front = front_window();
        match (front.as_ref(), expected) {
            (Some(f), Some(e)) => assert_eq!(
                (f.owner.as_str(), f.name.as_str()),
                (e.owner.as_str(), e.name.as_str())
            ),
            (None, None) => {}
            _ => panic!(
                "front_window mismatch: {:?} vs {:?}",
                front.as_ref().map(|w| w.name.as_str()),
                expected.map(|w| w.name.as_str())
            ),
        }
        let titles = window_titles_checked().unwrap_or_default();
        assert_eq!(titles.len(), {
            let mut d = titles.clone();
            d.sort();
            d.dedup();
            d.len()
        });
        assert!(titles.iter().all(|t| !t.is_empty()));
    }
}
