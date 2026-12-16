//! Windows GDI screen-capture primitives — the `#[cfg(windows)]` host-side
//! half of the `screen_match.rs` helpers (implementation of
//! `WindowsBackend.CaptureRegion` / `GetPixelRgb` / `ScreenWidth` /
//! `ScreenHeight` and the `GetForegroundWindowRect` delegate in
//! the specification).
//!
//! wired by parent: add `pub mod screen;` inside `backends/windows` and
//! delegate the `PlatformHost` methods to these functions:
//!   `screen_width`  -> [`screen_width`]
//!   `screen_height` -> [`screen_height`]
//!   `capture_screen_rgb24` -> [`capture_screen_rgb24`]
//!   `get_pixel_rgb`       -> [`get_pixel_rgb`]
//!   `get_foreground_window_rect` -> [`foreground_window_rect`]
//! (`is_foreground_window_special` stays with the windows/system agent;
//!  cursor parking is already host-agnostic in `screen_match.rs`.)
//!
//! All coordinates are global screen pixels in virtual-screen space
//! (top-left origin of the *primary* monitor is (0,0); secondary monitors
//! to the left/above have negative origins — `GetDC(NULL)`/`BitBlt`
//! already operate in that space, so negative `rect` origins need no
//! special handling).
//!
//! DPI awareness: `WindowsHost::new` calls
//! `SetProcessDpiAwarenessContext(PER_MONITOR_AWARE)` once (matching the
//! C# manifest's `dpiAware`), so capture and pixel reads share the
//! per-monitor coordinate space with `GetCursorPos`/`SetCursorPos`.

#[cfg(windows)]
use crate::host::{ScreenCapture, ScreenCaptureRgb24};
#[cfg(windows)]
use crate::primitives::Rect;

#[cfg(windows)]
use crate::backends::screen_iface::{
    bgr24_dib_to_rgb24, bgr24_stride, clamped_capture_rect, switch_color_format_bgr_rgb,
};
#[cfg(windows)]
use crate::backends::windows_pure::{dib_getdibits_fully_read, virtual_bounds_from_metrics};

// ---------------------------------------------------------------------------
// Pure / metric helpers (compiled on every platform so `cargo check` stays
// green on macOS; only the Win32 FFI section below is cfg-gated).
// ---------------------------------------------------------------------------

/// `GetSystemMetrics` indices (winuser.h).
#[cfg(windows)]
mod metrics {
    pub const CXSCREEN: i32 = 0; // SM_CXSCREEN
    pub const CYSCREEN: i32 = 1; // SM_CYSCREEN
    pub const XVIRTUALSCREEN: i32 = 76; // SM_XVIRTUALSCREEN
    pub const YVIRTUALSCREEN: i32 = 77; // SM_YVIRTUALSCREEN
    pub const CXVIRTUALSCREEN: i32 = 78; // SM_CXVIRTUALSCREEN
    pub const CYVIRTUALSCREEN: i32 = 79; // SM_CYVIRTUALSCREEN
}

/// Primary-monitor width — implementation of `Host.ScreenWidth =
/// GetSystemMetrics(SM_CXSCREEN)`. Note this is the
/// *primary* monitor only, matching the specified exactly; screen
/// SEARCHES use [`virtual_screen_bounds`] instead (see there).
#[cfg(windows)]
pub fn screen_width() -> i32 {
    // SAFETY: GetSystemMetrics has no preconditions and cannot fail.
    unsafe { win::GetSystemMetrics(metrics::CXSCREEN) }
}

/// Primary-monitor height — `SM_CYSCREEN`, see [`screen_width`].
#[cfg(windows)]
pub fn screen_height() -> i32 {
    // SAFETY: GetSystemMetrics has no preconditions and cannot fail.
    unsafe { win::GetSystemMetrics(metrics::CYSCREEN) }
}

/// Whole virtual screen (all monitors, possibly negative origin) —
/// the bounds screen searches may cover. The specified behaviour
/// bounded FIND PIXEL / IF PIXEL FOUND / FIND IMAGE to the primary
/// monitor, so a pixel on a secondary display never matched even
/// with an explicit search rect or foreground-window-only on that
/// display (the clamp discarded it). macOS/Linux already search
/// the monitor union; Windows now does the same via
/// `SM_*VIRTUALSCREEN`. `BitBlt` from `GetDC(NULL)` already
/// operates in virtual-screen coordinates, so capture needs no
/// change. Falls back to the primary rect when the virtual
/// metrics report an empty size (single-monitor drivers always
/// report the primary as the virtual screen, so this is only a
/// guard).
#[cfg(windows)]
pub fn virtual_screen_bounds() -> Rect {
    // SAFETY: GetSystemMetrics has no preconditions and cannot fail.
    unsafe {
        let x = win::GetSystemMetrics(metrics::XVIRTUALSCREEN);
        let y = win::GetSystemMetrics(metrics::YVIRTUALSCREEN);
        let w = win::GetSystemMetrics(metrics::CXVIRTUALSCREEN);
        let h = win::GetSystemMetrics(metrics::CYVIRTUALSCREEN);
        let (l, t, r, b) = virtual_bounds_from_metrics(x, y, w, h, screen_width(), screen_height());
        Rect::new(l, t, r, b)
    }
}

/// Per-monitor rects (`EnumDisplayMonitors` rcMonitor, virtual-
/// screen coords) for dead-zone masking: the virtual-screen
/// bounding box of offset monitors includes area no display
/// covers, which `BitBlt` reports black. `None` when enumeration
/// fails or yields nothing — searches then keep bounding-box
/// behaviour.
#[cfg(windows)]
pub fn monitor_rects() -> Option<Vec<Rect>> {
    unsafe extern "system" fn collect(
        _monitor: win::Hmonitor,
        _dc: win::Hdc,
        rect: *mut win::Rect,
        data: isize,
    ) -> i32 {
        // SAFETY: `data` is the `&mut Vec<Rect>` passed below,
        // alive for the whole enumeration; `rect` is the
        // callback's monitor rect, valid for the call.
        let rects = unsafe { &mut *(data as *mut Vec<Rect>) };
        if !rect.is_null() {
            let r = unsafe { &*rect };
            if r.right > r.left && r.bottom > r.top {
                rects.push(Rect::new(r.left, r.top, r.right, r.bottom));
            }
        }
        1 // continue enumeration
    }
    let mut rects: Vec<Rect> = Vec::new();
    // SAFETY: NULL dc/clip enumerates every display monitor;
    // `collect` only writes through the data pointer above.
    let ok = unsafe {
        win::EnumDisplayMonitors(
            std::ptr::null_mut(),
            std::ptr::null(),
            collect,
            &mut rects as *mut Vec<Rect> as isize,
        )
    };
    (ok != 0 && !rects.is_empty()).then_some(rects)
}

// ---------------------------------------------------------------------------
// Win32 FFI (minimal hand-rolled bindings — no `windows` crate dependency
// so this file adds zero Cargo.toml surface).
// ---------------------------------------------------------------------------

#[cfg(windows)]
mod win {
    use core::ffi::c_void;

    pub type Hwnd = *mut c_void;
    pub type Hdc = *mut c_void;
    pub type Hbitmap = *mut c_void;
    pub type Hgdiobj = *mut c_void;

    /// `COLORREF` failure sentinel returned by `GetPixel` — documented
    /// here for readers; `get_pixel_rgb` no longer branches on it (the
    /// reference swaps it unchecked into `0x00FF00FF`).
    #[allow(dead_code)]
    pub const CLR_INVALID: u32 = 0xFFFF_FFFF;
    /// `BitBlt` raster op `SRCCOPY`.
    pub const SRCCOPY: u32 = 0x00CC_0020;
    /// `GetDIBits` usage `DIB_RGB_COLORS`.
    pub const DIB_RGB_COLORS: u32 = 0;

    #[repr(C)]
    pub struct Rect {
        pub left: i32,
        pub top: i32,
        pub right: i32,
        pub bottom: i32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct BitmapInfoHeader {
        pub bi_size: u32,
        pub bi_width: i32,
        pub bi_height: i32, // negative => top-down rows
        pub bi_planes: u16,
        pub bi_bit_count: u16,
        pub bi_compression: u32, // BI_RGB = 0
        pub bi_size_image: u32,
        pub bi_x_pels_per_meter: i32,
        pub bi_y_pels_per_meter: i32,
        pub bi_clr_used: u32,
        pub bi_clr_important: u32,
    }

    #[repr(C)]
    pub struct BitmapInfo {
        pub bmi_header: BitmapInfoHeader,
        pub bmi_colors: [u32; 1],
    }

    extern "system" {
        pub fn GetDC(hwnd: Hwnd) -> Hdc;
        pub fn ReleaseDC(hwnd: Hwnd, hdc: Hdc) -> i32;
        pub fn CreateCompatibleDC(hdc: Hdc) -> Hdc;
        pub fn CreateCompatibleBitmap(hdc: Hdc, width: i32, height: i32) -> Hbitmap;
        pub fn SelectObject(hdc: Hdc, obj: Hgdiobj) -> Hgdiobj;
        pub fn BitBlt(
            dst: Hdc,
            x: i32,
            y: i32,
            width: i32,
            height: i32,
            src: Hdc,
            src_x: i32,
            src_y: i32,
            rop: u32,
        ) -> i32;
        pub fn GetDIBits(
            hdc: Hdc,
            bitmap: Hbitmap,
            start_scan: u32,
            num_scans: u32,
            bits: *mut u8,
            info: *mut BitmapInfo,
            usage: u32,
        ) -> i32;
        pub fn DeleteObject(obj: Hgdiobj) -> i32;
        pub fn DeleteDC(hdc: Hdc) -> i32;
        pub fn GetPixel(hdc: Hdc, x: i32, y: i32) -> u32;
        pub fn GetSystemMetrics(index: i32) -> i32;
        pub fn GetForegroundWindow() -> Hwnd;
        pub fn GetWindowRect(hwnd: Hwnd, rect: *mut Rect) -> i32;
        pub fn EnumDisplayMonitors(
            hdc: Hdc,
            clip: *const Rect,
            proc_: unsafe extern "system" fn(Hmonitor, Hdc, *mut Rect, isize) -> i32,
            data: isize,
        ) -> i32;
    }

    pub type Hmonitor = *mut c_void;

    pub fn is_null<T>(p: *mut T) -> bool {
        p.is_null()
    }
}

// ---------------------------------------------------------------------------
// Public host primitives.
// ---------------------------------------------------------------------------

/// Capture `rect` (global screen coords, any sign) as packed RGB24 —
/// implementation of `WindowsBackend.CaptureRegion`.
///
/// Pipeline: `GetDC(NULL)` -> `CreateCompatibleDC` ->
/// `CreateCompatibleBitmap` -> `BitBlt(SRCCOPY)` -> `GetDIBits` requesting
/// 24bpp top-down (`biHeight = -h`) BI_RGB. Requesting 24bpp makes GDI do
/// the 32bpp-screen -> 24bpp conversion for us; the returned rows are BGR
/// with 4-byte-aligned stride, which [`bgr24_dib_to_rgb24`] unpacks.
///
/// Returns `None` for empty/inverted rects, allocation failure, or any GDI
/// error — the specified `catch { return null; }` equivalent.
///
/// Strict variant: a rect that had to be clamped to the virtual
/// screen would shift the buffer origin, which this method's
/// contract forbids — return `None` and let origin-aware callers
/// use [`capture_screen_rgb24_located`] (the Linux backend's
/// semantics). The reference left out-of-bounds edges to `BitBlt`
/// clipping, which leaves the off-screen strip's pixels undefined
/// (in practice black): a FIND IMAGE region straddling a screen
/// edge could match a dark needle partly off-screen, and a fully
/// off-screen capture could report invented black pixels instead
/// of failing. Clamping first (like Linux/macOS) removes both.
///
/// UNVERIFIED on real Windows hardware (bead open-recorder-rs-jun /
/// the Windows smoke checklist §10): whether `BitBlt(SRCCOPY)` from
/// `GetDC(NULL)` composites identically to the reference's
/// `Graphics.CopyFromScreen` for the cursor sprite,
/// layered/transparent windows and hardware-accelerated surfaces
/// (expected: yes — `CopyFromScreen` lowers to the same `BitBlt`,
/// and neither captures the cursor layer).
#[cfg(windows)]
pub fn capture_screen_rgb24(rect: Rect) -> Option<ScreenCaptureRgb24> {
    let cap = capture_screen_rgb24_located(rect)?;
    (cap.origin_x == rect.left
        && cap.origin_y == rect.top
        && cap.image.width == rect.width()
        && cap.image.height == rect.height())
    .then_some(cap.image)
}

/// Origin-aware variant: the rect is clamped to the virtual screen
/// and the clamped top-left is reported as the capture origin,
/// never silently shifted. `None` for inverted/empty rects, rects
/// with no on-screen intersection, or any GDI error.
#[cfg(windows)]
pub fn capture_screen_rgb24_located(rect: Rect) -> Option<ScreenCapture> {
    // Inverted SEARCH AREA/REGION must yield NO capture (the
    // reference returns null for `w <= 0 || h <= 0`); the clamp
    // also enforces MAX_CAPTURE_PIXELS on the on-screen part so a
    // crafted huge region can't drive the GDI bitmap /
    // `vec![0u8; stride*h]` / `w*h*3` allocations into an
    // uncatchable alloc abort (the specified threw
    // OutOfMemoryException into the command error path instead).
    let rect = clamped_capture_rect(rect, virtual_screen_bounds())?;
    let (w, h) = (rect.width(), rect.height());

    // Safety: all calls below are plain Win32 GDI; every handle is checked
    // and released in the same order as the specified `finally`.
    unsafe {
        let screen_dc = win::GetDC(std::ptr::null_mut());
        if win::is_null(screen_dc) {
            return None;
        }
        let mut mem_dc = std::ptr::null_mut();
        let mut bmp: win::Hbitmap = std::ptr::null_mut();
        let mut old: win::Hgdiobj = std::ptr::null_mut();
        let result = (|| -> Option<ScreenCaptureRgb24> {
            mem_dc = win::CreateCompatibleDC(screen_dc);
            if win::is_null(mem_dc) {
                return None;
            }
            bmp = win::CreateCompatibleBitmap(screen_dc, w, h);
            if win::is_null(bmp) {
                return None;
            }
            old = win::SelectObject(mem_dc, bmp);
            if win::BitBlt(
                mem_dc,
                0,
                0,
                w,
                h,
                screen_dc,
                rect.left,
                rect.top,
                win::SRCCOPY,
            ) == 0
            {
                return None;
            }

            let mut info = win::BitmapInfo {
                bmi_header: win::BitmapInfoHeader {
                    bi_size: core::mem::size_of::<win::BitmapInfoHeader>() as u32,
                    bi_width: w,
                    bi_height: -h, // negative => top-down rows
                    bi_planes: 1,
                    bi_bit_count: 24,
                    bi_compression: 0, // BI_RGB
                    bi_size_image: 0,
                    bi_x_pels_per_meter: 0,
                    bi_y_pels_per_meter: 0,
                    bi_clr_used: 0,
                    bi_clr_important: 0,
                },
                bmi_colors: [0],
            };
            let stride = bgr24_stride(w) as usize;
            let mut dib = vec![0u8; stride * h as usize];
            let lines = win::GetDIBits(
                mem_dc,
                bmp,
                0,
                h as u32,
                dib.as_mut_ptr(),
                &mut info,
                win::DIB_RGB_COLORS,
            );
            // GetDIBits returns the number of scan lines written. A short
            // read (0 < lines < h) would leave the zeroed tail of `dib` as
            // black pixels — false FIND PIXEL 000000 hits — so require the
            // full frame, not just "not a total failure" (predicate in
            // windows_pure, unit-tested off-Windows).
            if !dib_getdibits_fully_read(lines, h) {
                return None;
            }
            let rgb24 = bgr24_dib_to_rgb24(&dib, w, h)?;
            Some(ScreenCaptureRgb24 {
                width: w,
                height: h,
                rgb24,
            })
        })();

        // Same release order as the specified `finally`.
        if !win::is_null(old) {
            win::SelectObject(mem_dc, old);
        }
        if !win::is_null(bmp) {
            win::DeleteObject(bmp);
        }
        if !win::is_null(mem_dc) {
            win::DeleteDC(mem_dc);
        }
        win::ReleaseDC(std::ptr::null_mut(), screen_dc);
        result.map(|image| ScreenCapture {
            origin_x: rect.left,
            origin_y: rect.top,
            image,
        })
    }
}

/// 0xRRGGBB of one screen pixel via `GetPixel` — implementation of
/// `WinApi.GetPixelUintColor` + `Extensions.SwitchColorFormatBGRRGB`
///.
///
/// The reference NEVER checks the Win32 results: `GetDC`/`GetPixel`/
/// `ReleaseDC` return values are all ignored, so a failed `GetDC` or an
/// off-screen coordinate still yields `GetPixel`'s `CLR_INVALID`
/// (`0xFFFFFFFF`), which `SwitchColorFormatBGRRGB` swaps — unchecked —
/// to `0x00FF00FF`. That is the value `IF PIXEL COLOR EQUALS` compares
/// against for invalid reads. This
/// function therefore always returns `Some`; `None` is reserved for the
/// trait contract (non-Windows/mock backends may still decline).
///
/// The `get_pixel_color` 1×1 capture fallback is unreachable here
/// (this always returns `Some`); were it reached, the virtual-screen
/// clamp in [`capture_screen_rgb24_located`] makes an off-screen
/// probe `None` → the same `0x00FF00FF` sentinel, never black.
#[cfg(windows)]
pub fn get_pixel_rgb(x: i32, y: i32) -> Option<u32> {
    unsafe {
        // `GetPixel` on a NULL DC fails with `CLR_INVALID` — the same
        // value the reference's unchecked `GetPixel(NULL, ...)` produces.
        let dc = win::GetDC(std::ptr::null_mut());
        let c = win::GetPixel(dc, x, y);
        if !win::is_null(dc) {
            win::ReleaseDC(std::ptr::null_mut(), dc);
        }
        Some(switch_color_format_bgr_rgb(c))
    }
}

/// Rect of the foreground window via `GetForegroundWindow` +
/// `GetWindowRect` — implementation of `Host.GetForegroundWindowRect`
///. The screen_match foreground-window-only path
/// consumes this through `PlatformHost::get_foreground_window_rect`.
/// `None` when there is no foreground window or the rect query fails.
/// (The windows/system agent may already provide this for window ops;
/// delegating is trivial either way — keep one canonical impl.)
#[cfg(windows)]
pub fn foreground_window_rect() -> Option<Rect> {
    unsafe {
        let hwnd = win::GetForegroundWindow();
        if win::is_null(hwnd) {
            return None;
        }
        let mut r = win::Rect {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        if win::GetWindowRect(hwnd, &mut r) == 0 {
            return None;
        }
        Some(Rect::new(r.left, r.top, r.right, r.bottom))
    }
}

/// Tri-state variant of [`foreground_window_rect`] for
/// `PlatformHost::foreground_window_rect_strict`.
#[cfg(windows)]
pub fn foreground_window_rect_strict() -> Option<Option<Rect>> {
    unsafe {
        let hwnd = win::GetForegroundWindow();
        if win::is_null(hwnd) {
            return None;
        }
        let mut r = win::Rect {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        if win::GetWindowRect(hwnd, &mut r) == 0 {
            return Some(None);
        }
        Some(Some(Rect::new(r.left, r.top, r.right, r.bottom)))
    }
}
