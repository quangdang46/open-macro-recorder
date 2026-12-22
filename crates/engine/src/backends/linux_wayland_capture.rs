//! Native Wayland screen capture: ScreenCast portal stream frames
//! over PipeWire (ENG-10 Wayland-native slice 4).
//!
//! The stream comes from the combined RemoteDesktop + ScreenCast
//! session `linux_wayland.rs` already establishes for injection:
//! `ScreenCast.OpenPipeWireRemote` on that session yields the
//! PipeWire remote fd, and this module connects a capture stream to
//! the granted monitor node and keeps the latest frame, so FIND
//! PIXEL/IMAGE, IF PIXEL/IMAGE and `get_pixel_color` crop from
//! memory instead of round-tripping per poll. Consent is therefore
//! the one dialog the user already answered (restore token after),
//! never a second prompt for capture.
//!
//! The Screenshot portal was considered and rejected for this job:
//! one PNG file per shot, `interactive=false` gated on a
//! permission-store grant whose prompting/remembering varies by
//! desktop, and a D-Bus + file write + decode per FIND-loop poll.
//! A durable stream with a restore token is the right shape for a
//! macro that polls the screen repeatedly.
//!
//! PipeWire itself is reached by `dlopen("libpipewire-0.3.so.0")`,
//! deliberately not by linking the `pipewire` crate: a hard link
//! would make every engine binary (GUI, runner, compiled macros)
//! fail to start on a Linux box without libpipewire and require its
//! dev headers to build, where today those binaries degrade to
//! warned no-ops. The FFI surface used here is small and ABI-stable
//! (main loop, context, stream events, SPA pods/buffers — layouts
//! taken from the pipewire/spa headers), and a missing library is a
//! clean "capture unavailable", exactly like a missing portal.
//!
//! Honest limits: one stream (the monitor the user granted;
//! `multiple=false`), MemFd/MemPtr buffers only (no DmaBuf modifier
//! negotiation — a compositor that will only share DmaBuf makes
//! capture unavailable, reported, not faked), frames converted to
//! RGB24 on arrival, and logical-vs-pixel scale handled by
//! nearest-neighbour resampling the crop to the requested rect (a
//! scaled monitor's frames are physical pixels; macro coordinates
//! are logical). Real GNOME/KDE consent + frame behaviour is a
//! DOC-20 item; the frame path is verified against a real PipeWire
//! daemon + videotestsrc node on the VM, the portal half against a
//! fake portal.

use std::ffi::{c_char, c_int, c_void, CString};
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::linux_wayland::PortalStream;
use crate::host::{ScreenCapture, ScreenCaptureRgb24};
use crate::primitives::Rect;

// ---- SPA constants (spa/param, spa/pod, spa/buffer headers) ----

const SPA_TYPE_ID: u32 = 3;
const SPA_TYPE_INT: u32 = 4;
const SPA_TYPE_RECTANGLE: u32 = 10;
const SPA_TYPE_FRACTION: u32 = 11;
const SPA_TYPE_OBJECT: u32 = 15;
const SPA_TYPE_CHOICE: u32 = 19;
const SPA_TYPE_OBJECT_FORMAT: u32 = 0x40003;
const SPA_TYPE_OBJECT_PARAM_BUFFERS: u32 = 0x40004;

const SPA_PARAM_ENUM_FORMAT: u32 = 3;
const SPA_PARAM_FORMAT: u32 = 4;
const SPA_PARAM_BUFFERS: u32 = 5;

const SPA_FORMAT_MEDIA_TYPE: u32 = 1;
const SPA_FORMAT_MEDIA_SUBTYPE: u32 = 2;
const SPA_MEDIA_TYPE_VIDEO: u32 = 2;
const SPA_MEDIA_SUBTYPE_RAW: u32 = 1;
const SPA_FORMAT_VIDEO_FORMAT: u32 = 0x20001;
const SPA_FORMAT_VIDEO_SIZE: u32 = 0x20003;
const SPA_FORMAT_VIDEO_FRAMERATE: u32 = 0x20004;

const SPA_PARAM_BUFFERS_BUFFERS: u32 = 1;
const SPA_PARAM_BUFFERS_BLOCKS: u32 = 2;
const SPA_PARAM_BUFFERS_SIZE: u32 = 3;
const SPA_PARAM_BUFFERS_STRIDE: u32 = 4;
const SPA_PARAM_BUFFERS_ALIGN: u32 = 5;
const SPA_PARAM_BUFFERS_DATA_TYPE: u32 = 6;

const SPA_CHOICE_RANGE: u32 = 1;
const SPA_CHOICE_ENUM: u32 = 3;
const SPA_CHOICE_FLAGS: u32 = 4;

/// `spa_video_format` values we can convert (raw.h order).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VideoFormat {
    Rgbx,
    Bgrx,
    Xrgb,
    Xbgr,
    Rgba,
    Bgra,
    Argb,
    Abgr,
    Rgb,
    Bgr,
}

impl VideoFormat {
    fn from_id(id: u32) -> Option<Self> {
        // UNKNOWN=0 ENCODED=1 I420=2 YV12=3 YUY2=4 UYVY=5 AYUV=6
        // RGBx=7 BGRx=8 xRGB=9 xBGR=10 RGBA=11 BGRA=12 ARGB=13
        // ABGR=14 RGB=15 BGR=16
        Some(match id {
            7 => Self::Rgbx,
            8 => Self::Bgrx,
            9 => Self::Xrgb,
            10 => Self::Xbgr,
            11 => Self::Rgba,
            12 => Self::Bgra,
            13 => Self::Argb,
            14 => Self::Abgr,
            15 => Self::Rgb,
            16 => Self::Bgr,
            _ => return None,
        })
    }

    fn id(self) -> u32 {
        match self {
            Self::Rgbx => 7,
            Self::Bgrx => 8,
            Self::Xrgb => 9,
            Self::Xbgr => 10,
            Self::Rgba => 11,
            Self::Bgra => 12,
            Self::Argb => 13,
            Self::Abgr => 14,
            Self::Rgb => 15,
            Self::Bgr => 16,
        }
    }

    fn bytes_per_pixel(self) -> usize {
        match self {
            Self::Rgb | Self::Bgr => 3,
            _ => 4,
        }
    }

    /// Byte offsets of (R, G, B) within one pixel, in memory order.
    fn rgb_offsets(self) -> (usize, usize, usize) {
        match self {
            Self::Rgbx | Self::Rgba | Self::Rgb => (0, 1, 2),
            Self::Bgrx | Self::Bgra | Self::Bgr => (2, 1, 0),
            Self::Xrgb | Self::Argb => (1, 2, 3),
            Self::Xbgr | Self::Abgr => (3, 2, 1),
        }
    }
}

/// Formats offered in EnumFormat, most-preferred first: BGRx is what
/// GNOME/KDE screencast nodes normally produce.
const OFFERED_FORMATS: [VideoFormat; 8] = [
    VideoFormat::Bgrx,
    VideoFormat::Bgra,
    VideoFormat::Rgbx,
    VideoFormat::Rgba,
    VideoFormat::Xrgb,
    VideoFormat::Argb,
    VideoFormat::Rgb,
    VideoFormat::Bgr,
];

// ---- SPA pod building (pure; spa_pod is size+type+body, 8-aligned) ----

fn pod_align(buf: &mut Vec<u8>) {
    while buf.len() % 8 != 0 {
        buf.push(0);
    }
}

fn push_pod_header(buf: &mut Vec<u8>, body_size: u32, ty: u32) {
    buf.extend_from_slice(&body_size.to_ne_bytes());
    buf.extend_from_slice(&ty.to_ne_bytes());
}

fn push_id_pod(buf: &mut Vec<u8>, value: u32) {
    push_pod_header(buf, 4, SPA_TYPE_ID);
    buf.extend_from_slice(&value.to_ne_bytes());
    pod_align(buf);
}

fn push_int_pod(buf: &mut Vec<u8>, value: i32) {
    push_pod_header(buf, 4, SPA_TYPE_INT);
    buf.extend_from_slice(&value.to_ne_bytes());
    pod_align(buf);
}

#[cfg(test)]
fn push_rectangle_pod(buf: &mut Vec<u8>, width: u32, height: u32) {
    push_pod_header(buf, 8, SPA_TYPE_RECTANGLE);
    buf.extend_from_slice(&width.to_ne_bytes());
    buf.extend_from_slice(&height.to_ne_bytes());
}

/// A choice pod wrapping `values` (each already the raw body bytes of
/// the child type: 4 bytes for Id/Int, 8 for Rectangle/Fraction).
fn push_choice_pod(buf: &mut Vec<u8>, choice: u32, child_type: u32, values: &[&[u8]]) {
    let child_size = values.first().map(|v| v.len()).unwrap_or(0) as u32;
    // body: choice type + flags + child pod header + values
    let body_size = 8 + 8 + child_size * values.len() as u32;
    push_pod_header(buf, body_size, SPA_TYPE_CHOICE);
    buf.extend_from_slice(&choice.to_ne_bytes());
    buf.extend_from_slice(&0u32.to_ne_bytes()); // flags
    push_pod_header(buf, child_size, child_type);
    for value in values {
        buf.extend_from_slice(value);
    }
    pod_align(buf);
}

fn push_prop(buf: &mut Vec<u8>, key: u32, value: impl FnOnce(&mut Vec<u8>)) {
    buf.extend_from_slice(&key.to_ne_bytes());
    buf.extend_from_slice(&0u32.to_ne_bytes()); // flags
    value(buf);
}

/// Wrap already-built props in an object pod.
fn object_pod(object_type: u32, object_id: u32, props: Vec<u8>) -> Vec<u8> {
    let mut buf = Vec::with_capacity(16 + props.len());
    push_pod_header(&mut buf, 8 + props.len() as u32, SPA_TYPE_OBJECT);
    buf.extend_from_slice(&object_type.to_ne_bytes());
    buf.extend_from_slice(&object_id.to_ne_bytes());
    buf.extend_from_slice(&props);
    buf
}

/// The EnumFormat param offered at stream connect: raw video, the
/// convertible formats, any size up to 16384² (the granted monitor
/// decides; `preferred` is its logical size when known), framerate
/// up to 60 (damage-driven sources send far less; the cap only
/// bounds a pathological producer).
fn enum_format_pod(preferred: Option<(u32, u32)>) -> Vec<u8> {
    let mut props = Vec::new();
    push_prop(&mut props, SPA_FORMAT_MEDIA_TYPE, |b| {
        push_id_pod(b, SPA_MEDIA_TYPE_VIDEO)
    });
    push_prop(&mut props, SPA_FORMAT_MEDIA_SUBTYPE, |b| {
        push_id_pod(b, SPA_MEDIA_SUBTYPE_RAW)
    });
    let format_ids: Vec<[u8; 4]> = OFFERED_FORMATS
        .iter()
        .map(|f| f.id().to_ne_bytes())
        .collect();
    let format_refs: Vec<&[u8]> = format_ids.iter().map(|v| &v[..]).collect();
    push_prop(&mut props, SPA_FORMAT_VIDEO_FORMAT, |b| {
        push_choice_pod(b, SPA_CHOICE_ENUM, SPA_TYPE_ID, &format_refs)
    });
    let (pw, ph) = preferred.unwrap_or((1920, 1080));
    let sizes: Vec<[u8; 8]> = [(pw, ph), (1, 1), (16384, 16384)]
        .iter()
        .map(|(w, h)| {
            let mut v = [0u8; 8];
            v[..4].copy_from_slice(&w.to_ne_bytes());
            v[4..].copy_from_slice(&h.to_ne_bytes());
            v
        })
        .collect();
    let size_refs: Vec<&[u8]> = sizes.iter().map(|v| &v[..]).collect();
    push_prop(&mut props, SPA_FORMAT_VIDEO_SIZE, |b| {
        push_choice_pod(b, SPA_CHOICE_RANGE, SPA_TYPE_RECTANGLE, &size_refs)
    });
    let rates: Vec<[u8; 8]> = [(0u32, 1u32), (0, 1), (60, 1)]
        .iter()
        .map(|(n, d)| {
            let mut v = [0u8; 8];
            v[..4].copy_from_slice(&n.to_ne_bytes());
            v[4..].copy_from_slice(&d.to_ne_bytes());
            v
        })
        .collect();
    let rate_refs: Vec<&[u8]> = rates.iter().map(|v| &v[..]).collect();
    push_prop(&mut props, SPA_FORMAT_VIDEO_FRAMERATE, |b| {
        push_choice_pod(b, SPA_CHOICE_RANGE, SPA_TYPE_FRACTION, &rate_refs)
    });
    object_pod(SPA_TYPE_OBJECT_FORMAT, SPA_PARAM_ENUM_FORMAT, props)
}

/// The Buffers param answering a negotiated format: 2–8 buffers,
/// one block, MemPtr|MemFd only (see module docs on DmaBuf).
fn buffers_pod(width: u32, height: u32, format: VideoFormat) -> Vec<u8> {
    let stride = width as i32 * format.bytes_per_pixel() as i32;
    let size = stride * height as i32;
    let mut props = Vec::new();
    let counts: Vec<[u8; 4]> = [4i32, 2, 8].iter().map(|v| v.to_ne_bytes()).collect();
    let count_refs: Vec<&[u8]> = counts.iter().map(|v| &v[..]).collect();
    push_prop(&mut props, SPA_PARAM_BUFFERS_BUFFERS, |b| {
        push_choice_pod(b, SPA_CHOICE_RANGE, SPA_TYPE_INT, &count_refs)
    });
    push_prop(&mut props, SPA_PARAM_BUFFERS_BLOCKS, |b| push_int_pod(b, 1));
    push_prop(&mut props, SPA_PARAM_BUFFERS_SIZE, |b| {
        push_int_pod(b, size)
    });
    push_prop(&mut props, SPA_PARAM_BUFFERS_STRIDE, |b| {
        push_int_pod(b, stride)
    });
    push_prop(&mut props, SPA_PARAM_BUFFERS_ALIGN, |b| push_int_pod(b, 16));
    // dataType is a mask of spa_data_type: MemPtr=1, MemFd=2.
    let mask = ((1i32 << 1) | (1i32 << 2)).to_ne_bytes();
    push_prop(&mut props, SPA_PARAM_BUFFERS_DATA_TYPE, |b| {
        push_choice_pod(b, SPA_CHOICE_FLAGS, SPA_TYPE_INT, &[&mask[..]])
    });
    object_pod(SPA_TYPE_OBJECT_PARAM_BUFFERS, SPA_PARAM_BUFFERS, props)
}

// ---- SPA pod parsing (negotiated Format param) ----

fn read_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    bytes
        .get(offset..offset + 4)
        .map(|v| u32::from_ne_bytes(v.try_into().unwrap()))
}

/// Parse a Format object pod into (format, width, height). Values
/// may be plain pods or choice pods (first value = current). Any
/// structural surprise yields `None` — portal/compositor data must
/// never panic the capture thread.
fn parse_format_pod(bytes: &[u8]) -> Option<(VideoFormat, u32, u32)> {
    // object header: pod(size,type) + body(type,id), then props
    if read_u32(bytes, 4)? != SPA_TYPE_OBJECT {
        return None;
    }
    let body_size = read_u32(bytes, 0)? as usize;
    let end = (8 + body_size).min(bytes.len());
    let mut offset = 16;
    let mut format = None;
    let mut size = None;
    while offset + 16 <= end {
        let key = read_u32(bytes, offset)?;
        let value_offset = offset + 8;
        let value_size = read_u32(bytes, value_offset)? as usize;
        let value_type = read_u32(bytes, value_offset + 4)?;
        let value_body = value_offset + 8;
        // Unwrap a choice pod to its first value.
        let (inner_type, inner_body) = if value_type == SPA_TYPE_CHOICE {
            // choice body: type, flags, child pod header, values
            (read_u32(bytes, value_body + 12)?, value_body + 16)
        } else {
            (value_type, value_body)
        };
        match (key, inner_type) {
            (SPA_FORMAT_VIDEO_FORMAT, SPA_TYPE_ID) => {
                format = VideoFormat::from_id(read_u32(bytes, inner_body)?);
            }
            (SPA_FORMAT_VIDEO_SIZE, SPA_TYPE_RECTANGLE) => {
                size = Some((
                    read_u32(bytes, inner_body)?,
                    read_u32(bytes, inner_body + 4)?,
                ));
            }
            _ => {}
        }
        let advance = 8 + 8 + value_size;
        offset += advance.div_ceil(8) * 8;
    }
    let (width, height) = size?;
    if width == 0 || height == 0 || width > 16384 || height > 16384 {
        return None;
    }
    Some((format?, width, height))
}

// ---- frame conversion + crop (pure) ----

/// One converted frame: packed RGB24, stream-pixel dimensions.
#[derive(Debug)]
struct Frame {
    width: u32,
    height: u32,
    rgb24: Vec<u8>,
}

/// Convert one raw buffer (rows of `stride` bytes, possibly padded
/// or negative-stride bottom-up is not a PipeWire thing — stride is
/// taken as given and must cover a row) to packed RGB24.
fn convert_frame(
    data: &[u8],
    format: VideoFormat,
    width: u32,
    height: u32,
    stride: i32,
) -> Option<Frame> {
    let bpp = format.bytes_per_pixel();
    let row_bytes = width as usize * bpp;
    let stride = usize::try_from(stride).ok()?;
    if stride < row_bytes {
        return None;
    }
    let needed = stride
        .checked_mul(height.saturating_sub(1) as usize)?
        .checked_add(row_bytes)?;
    if data.len() < needed {
        return None;
    }
    let (ro, go, bo) = format.rgb_offsets();
    let mut rgb24 = Vec::with_capacity(width as usize * height as usize * 3);
    for row in 0..height as usize {
        let src = &data[row * stride..row * stride + row_bytes];
        for px in src.chunks_exact(bpp) {
            rgb24.push(px[ro]);
            rgb24.push(px[go]);
            rgb24.push(px[bo]);
        }
    }
    Some(Frame {
        width,
        height,
        rgb24,
    })
}

/// Crop `rect` (global logical coords) from `frame`, where the
/// stream occupies `stream`'s logical rect (or, without geometry,
/// the frame itself at the origin). The intersection is clamped
/// like the X11 root clamp and reported as the origin; when the
/// frame's pixel size differs from the logical size (scaled
/// monitor), the crop is nearest-neighbour resampled so the output
/// is exactly the clamped logical rect, matching X11 semantics.
fn crop_frame(frame: &Frame, stream: &PortalStream, rect: Rect) -> Option<ScreenCapture> {
    // Geometric check: wrapping `width()` is positive for an
    // overflow-inverted region (`left + width` past i32::MAX).
    if rect.right <= rect.left || rect.bottom <= rect.top {
        return None;
    }
    let (origin_x, origin_y, logical_w, logical_h) = if stream.has_geometry {
        (stream.x, stream.y, stream.width, stream.height)
    } else {
        (0, 0, frame.width as i32, frame.height as i32)
    };
    if logical_w <= 0 || logical_h <= 0 {
        return None;
    }
    let left = rect.left.max(origin_x);
    let top = rect.top.max(origin_y);
    let right = rect.right.min(origin_x + logical_w);
    let bottom = rect.bottom.min(origin_y + logical_h);
    if right <= left || bottom <= top {
        return None;
    }
    let (out_w, out_h) = (right - left, bottom - top);
    if !super::screen_iface::capture_rect_within_limits(Rect::new(left, top, right, bottom)) {
        return None;
    }
    let scale_x = f64::from(frame.width) / f64::from(logical_w);
    let scale_y = f64::from(frame.height) / f64::from(logical_h);
    let mut rgb24 = Vec::with_capacity(out_w as usize * out_h as usize * 3);
    for oy in 0..out_h {
        // Centre-sample each output pixel in frame space.
        let fy = (((f64::from(top - origin_y + oy) + 0.5) * scale_y) as i64)
            .clamp(0, i64::from(frame.height) - 1) as usize;
        for ox in 0..out_w {
            let fx = (((f64::from(left - origin_x + ox) + 0.5) * scale_x) as i64)
                .clamp(0, i64::from(frame.width) - 1) as usize;
            let at = (fy * frame.width as usize + fx) * 3;
            rgb24.extend_from_slice(&frame.rgb24[at..at + 3]);
        }
    }
    Some(ScreenCapture {
        origin_x: left,
        origin_y: top,
        image: ScreenCaptureRgb24 {
            width: out_w,
            height: out_h,
            rgb24,
        },
    })
}

// ---- libpipewire via dlopen (no hard link; see module docs) ----

type PwMainLoopNew = unsafe extern "C" fn(*const c_void) -> *mut c_void;
type PwMainLoopGetLoop = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
type PwMainLoopRun = unsafe extern "C" fn(*mut c_void) -> c_int;
type PwMainLoopQuit = unsafe extern "C" fn(*mut c_void) -> c_int;
type PwMainLoopDestroy = unsafe extern "C" fn(*mut c_void);
type PwContextNew = unsafe extern "C" fn(*mut c_void, *mut c_void, usize) -> *mut c_void;
type PwContextDestroy = unsafe extern "C" fn(*mut c_void);
type PwContextConnectFd =
    unsafe extern "C" fn(*mut c_void, c_int, *mut c_void, usize) -> *mut c_void;
type PwCoreDisconnect = unsafe extern "C" fn(*mut c_void) -> c_int;
type PwPropertiesNew = unsafe extern "C" fn(*const c_char, ...) -> *mut c_void;
type PwPropertiesSet = unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> c_int;
type PwStreamNew = unsafe extern "C" fn(*mut c_void, *const c_char, *mut c_void) -> *mut c_void;
type PwStreamAddListener =
    unsafe extern "C" fn(*mut c_void, *mut c_void, *const PwStreamEvents, *mut c_void);
type PwStreamConnect =
    unsafe extern "C" fn(*mut c_void, c_int, u32, u32, *mut *const u8, u32) -> c_int;
type PwStreamDisconnect = unsafe extern "C" fn(*mut c_void) -> c_int;
type PwStreamDestroy = unsafe extern "C" fn(*mut c_void);
type PwStreamDequeueBuffer = unsafe extern "C" fn(*mut c_void) -> *mut PwBuffer;
type PwStreamQueueBuffer = unsafe extern "C" fn(*mut c_void, *mut PwBuffer) -> c_int;
type PwStreamUpdateParams = unsafe extern "C" fn(*mut c_void, *mut *const u8, u32) -> c_int;

struct PwApi {
    main_loop_new: PwMainLoopNew,
    main_loop_get_loop: PwMainLoopGetLoop,
    main_loop_run: PwMainLoopRun,
    main_loop_quit: PwMainLoopQuit,
    main_loop_destroy: PwMainLoopDestroy,
    context_new: PwContextNew,
    context_destroy: PwContextDestroy,
    context_connect_fd: PwContextConnectFd,
    core_disconnect: PwCoreDisconnect,
    properties_new: PwPropertiesNew,
    properties_set: PwPropertiesSet,
    stream_new: PwStreamNew,
    stream_add_listener: PwStreamAddListener,
    stream_connect: PwStreamConnect,
    stream_disconnect: PwStreamDisconnect,
    stream_destroy: PwStreamDestroy,
    stream_dequeue_buffer: PwStreamDequeueBuffer,
    stream_queue_buffer: PwStreamQueueBuffer,
    stream_update_params: PwStreamUpdateParams,
}

// Function pointers into a dlopened library that is never unloaded.
unsafe impl Send for PwApi {}
unsafe impl Sync for PwApi {}

fn pw_api() -> Result<&'static PwApi, String> {
    static API: OnceLock<Result<PwApi, String>> = OnceLock::new();
    API.get_or_init(load_pw_api).as_ref().map_err(|e| e.clone())
}

fn load_pw_api() -> Result<PwApi, String> {
    // SAFETY: dlopen/dlsym with static names; the handle is leaked
    // on purpose (the library must outlive every function pointer).
    unsafe {
        let mut handle: *mut c_void = std::ptr::null_mut();
        for name in [c"libpipewire-0.3.so.0", c"libpipewire-0.3.so"] {
            handle = libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
            if !handle.is_null() {
                break;
            }
        }
        if handle.is_null() {
            return Err(
                "libpipewire-0.3 not found (install PipeWire for Wayland screen capture)"
                    .to_owned(),
            );
        }
        macro_rules! sym {
            ($name:literal, $ty:ty) => {{
                let ptr = libc::dlsym(handle, $name.as_ptr());
                if ptr.is_null() {
                    return Err(format!(
                        "libpipewire is missing {}",
                        String::from_utf8_lossy($name.to_bytes())
                    ));
                }
                std::mem::transmute::<*mut c_void, $ty>(ptr)
            }};
        }
        let pw_init: unsafe extern "C" fn(*mut c_int, *mut *mut *mut c_char) = sym!(
            c"pw_init",
            unsafe extern "C" fn(*mut c_int, *mut *mut *mut c_char)
        );
        pw_init(std::ptr::null_mut(), std::ptr::null_mut());
        Ok(PwApi {
            main_loop_new: sym!(c"pw_main_loop_new", PwMainLoopNew),
            main_loop_get_loop: sym!(c"pw_main_loop_get_loop", PwMainLoopGetLoop),
            main_loop_run: sym!(c"pw_main_loop_run", PwMainLoopRun),
            main_loop_quit: sym!(c"pw_main_loop_quit", PwMainLoopQuit),
            main_loop_destroy: sym!(c"pw_main_loop_destroy", PwMainLoopDestroy),
            context_new: sym!(c"pw_context_new", PwContextNew),
            context_destroy: sym!(c"pw_context_destroy", PwContextDestroy),
            context_connect_fd: sym!(c"pw_context_connect_fd", PwContextConnectFd),
            core_disconnect: sym!(c"pw_core_disconnect", PwCoreDisconnect),
            properties_new: sym!(c"pw_properties_new", PwPropertiesNew),
            properties_set: sym!(c"pw_properties_set", PwPropertiesSet),
            stream_new: sym!(c"pw_stream_new", PwStreamNew),
            stream_add_listener: sym!(c"pw_stream_add_listener", PwStreamAddListener),
            stream_connect: sym!(c"pw_stream_connect", PwStreamConnect),
            stream_disconnect: sym!(c"pw_stream_disconnect", PwStreamDisconnect),
            stream_destroy: sym!(c"pw_stream_destroy", PwStreamDestroy),
            stream_dequeue_buffer: sym!(c"pw_stream_dequeue_buffer", PwStreamDequeueBuffer),
            stream_queue_buffer: sym!(c"pw_stream_queue_buffer", PwStreamQueueBuffer),
            stream_update_params: sym!(c"pw_stream_update_params", PwStreamUpdateParams),
        })
    }
}

// ---- PipeWire/SPA ABI structs (pipewire/stream.h, spa/buffer) ----

#[repr(C)]
struct PwStreamEvents {
    version: u32,
    destroy: Option<unsafe extern "C" fn(*mut c_void)>,
    state_changed: Option<unsafe extern "C" fn(*mut c_void, c_int, c_int, *const c_char)>,
    control_info: Option<unsafe extern "C" fn(*mut c_void, u32, *const c_void)>,
    io_changed: Option<unsafe extern "C" fn(*mut c_void, u32, *mut c_void, u32)>,
    param_changed: Option<unsafe extern "C" fn(*mut c_void, u32, *const u8)>,
    add_buffer: Option<unsafe extern "C" fn(*mut c_void, *mut PwBuffer)>,
    remove_buffer: Option<unsafe extern "C" fn(*mut c_void, *mut PwBuffer)>,
    process: Option<unsafe extern "C" fn(*mut c_void)>,
    drained: Option<unsafe extern "C" fn(*mut c_void)>,
    command: Option<unsafe extern "C" fn(*mut c_void, *const c_void)>,
    trigger_done: Option<unsafe extern "C" fn(*mut c_void)>,
}

#[repr(C)]
struct PwBuffer {
    buffer: *mut SpaBuffer,
    user_data: *mut c_void,
    size: u64,
    requested: u64,
    time: u64,
}

#[repr(C)]
struct SpaBuffer {
    n_metas: u32,
    n_datas: u32,
    metas: *mut c_void,
    datas: *mut SpaData,
}

#[repr(C)]
struct SpaData {
    ty: u32,
    flags: u32,
    fd: i64,
    mapoffset: u32,
    maxsize: u32,
    data: *mut c_void,
    chunk: *mut SpaChunk,
}

#[repr(C)]
struct SpaChunk {
    offset: u32,
    size: u32,
    stride: i32,
    flags: u32,
}

const PW_STREAM_STATE_ERROR: c_int = -1;
const PW_STREAM_STATE_UNCONNECTED: c_int = 0;
const PW_STREAM_FLAG_AUTOCONNECT: u32 = 1 << 0;
const PW_STREAM_FLAG_MAP_BUFFERS: u32 = 1 << 2;
const SPA_DIRECTION_INPUT: c_int = 0;
const PW_ID_ANY: u32 = u32::MAX;
const SPA_DATA_MEM_PTR: u32 = 1;
const SPA_DATA_MEM_FD: u32 = 2;
const SPA_CHUNK_FLAG_CORRUPTED: u32 = 1 << 0;

// ---- capture state shared with the PipeWire thread ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PortalScreenCaptureState {
    /// Stream connecting / format negotiating, no frame yet.
    Starting,
    /// Frames arriving (latest frame cached).
    Streaming,
    /// Stream errored or disconnected (portal session revoked,
    /// monitor unplugged, format refused, …). Terminal for this
    /// session: the caller must not re-pop consent to retry.
    Dead,
}

#[derive(Clone, Debug)]
pub struct PortalScreenCaptureStatus {
    pub state: PortalScreenCaptureState,
    pub last_error: Option<String>,
    pub frame_size: Option<(u32, u32)>,
}

struct Shared {
    state: Mutex<SharedState>,
    frame_ready: Condvar,
}

struct SharedState {
    frame: Option<Arc<Frame>>,
    format: Option<(VideoFormat, u32, u32)>,
    status: PortalScreenCaptureStatus,
}

impl Shared {
    fn set_error(&self, error: String) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.status.state = PortalScreenCaptureState::Dead;
        state.status.last_error = Some(error);
        self.frame_ready.notify_all();
    }
}

/// A live PipeWire capture stream on one granted monitor node.
/// Dropping it quits the PipeWire main loop and joins the thread.
pub struct PortalScreenCapture {
    shared: Arc<Shared>,
    stream: PortalStream,
    main_loop: usize, // *mut pw_main_loop, for quit from Drop
    thread: Option<std::thread::JoinHandle<()>>,
}

impl PortalScreenCapture {
    /// Connect to `stream`'s node through the portal PipeWire
    /// remote `fd` (ownership passes to PipeWire). Returns once
    /// the thread is spawned; the first frame arrives
    /// asynchronously (`capture` waits for it, bounded).
    pub fn start(fd: OwnedFd, stream: PortalStream) -> Result<Self, String> {
        let api = pw_api()?;
        let shared = Arc::new(Shared {
            state: Mutex::new(SharedState {
                frame: None,
                format: None,
                status: PortalScreenCaptureStatus {
                    state: PortalScreenCaptureState::Starting,
                    last_error: None,
                    frame_size: None,
                },
            }),
            frame_ready: Condvar::new(),
        });
        let (loop_tx, loop_rx) = std::sync::mpsc::channel::<Result<usize, String>>();
        let thread_shared = shared.clone();
        let thread = std::thread::Builder::new()
            .name("LinuxPortalCapture".into())
            .spawn(move || capture_thread(api, fd, stream, thread_shared, loop_tx))
            .map_err(|e| format!("cannot spawn PipeWire capture thread: {e}"))?;
        match loop_rx.recv_timeout(Duration::from_secs(10)) {
            Ok(Ok(main_loop)) => Ok(Self {
                shared,
                stream,
                main_loop,
                thread: Some(thread),
            }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => Err("PipeWire capture thread did not start".to_owned()),
        }
    }

    pub fn status(&self) -> PortalScreenCaptureStatus {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .status
            .clone()
    }

    /// Crop `rect` from the latest frame, waiting up to `timeout`
    /// for the first frame if none has arrived yet. `None` when the
    /// stream is dead, no frame arrived in time, or the rect misses
    /// the granted monitor entirely — never invented pixels.
    pub fn capture(&self, rect: Rect, timeout: Duration) -> Option<ScreenCapture> {
        let deadline = Instant::now() + timeout;
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            // A dead stream (revoked/unplugged) must not keep
            // serving its last frame: FIND would match a ghost.
            if state.status.state == PortalScreenCaptureState::Dead {
                return None;
            }
            if let Some(frame) = &state.frame {
                let frame = frame.clone();
                drop(state);
                return crop_frame(&frame, &self.stream, rect);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            let (next, _) = self
                .shared
                .frame_ready
                .wait_timeout(state, remaining)
                .unwrap_or_else(|e| e.into_inner());
            state = next;
        }
    }
}

impl Drop for PortalScreenCapture {
    fn drop(&mut self) {
        if let Ok(api) = pw_api() {
            // SAFETY: main_loop outlives the thread join below; quit
            // is the documented way to end pw_main_loop_run and is
            // safe to call from another thread (it wakes the loop).
            unsafe { (api.main_loop_quit)(self.main_loop as *mut c_void) };
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Everything the stream callbacks need. Lives on the capture
/// thread's stack for the whole main-loop run; callbacks receive a
/// pointer to it and only fire from that thread (no RT_PROCESS
/// flag, so `process` runs on the main loop, not a data thread).
struct CallbackCtx {
    api: &'static PwApi,
    shared: Arc<Shared>,
    stream: *mut c_void,
}

unsafe extern "C" fn on_state_changed(
    data: *mut c_void,
    _old: c_int,
    state: c_int,
    error: *const c_char,
) {
    let ctx = unsafe { &*(data as *const CallbackCtx) };
    if state == PW_STREAM_STATE_ERROR || state == PW_STREAM_STATE_UNCONNECTED {
        let detail = if error.is_null() {
            String::new()
        } else {
            format!(
                ": {}",
                unsafe { std::ffi::CStr::from_ptr(error) }.to_string_lossy()
            )
        };
        // Unconnected also fires during our own teardown; only the
        // first terminal transition matters and the status is
        // already Dead-or-dropped by then.
        let mut shared = ctx.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if shared.status.state != PortalScreenCaptureState::Dead {
            shared.status.state = PortalScreenCaptureState::Dead;
            shared.status.last_error = Some(format!(
                "PipeWire capture stream {} {detail}",
                if state == PW_STREAM_STATE_ERROR {
                    "error"
                } else {
                    "disconnected (portal session revoked or monitor gone)"
                }
            ));
        }
        drop(shared);
        ctx.shared.frame_ready.notify_all();
    }
}

unsafe extern "C" fn on_param_changed(data: *mut c_void, id: u32, param: *const u8) {
    let ctx = unsafe { &*(data as *const CallbackCtx) };
    if id != SPA_PARAM_FORMAT || param.is_null() {
        return;
    }
    // SAFETY: param is a spa_pod; its first u32 is the body size.
    let bytes = unsafe {
        let body_size = std::ptr::read_unaligned(param as *const u32) as usize;
        std::slice::from_raw_parts(param, 8 + body_size.min(1 << 20))
    };
    match parse_format_pod(bytes) {
        Some((format, width, height)) => {
            {
                let mut shared = ctx.shared.state.lock().unwrap_or_else(|e| e.into_inner());
                shared.format = Some((format, width, height));
                shared.status.frame_size = Some((width, height));
            }
            let pod = buffers_pod(width, height, format);
            let mut params = [pod.as_ptr()];
            // SAFETY: stream is live; pod outlives the call.
            unsafe {
                (ctx.api.stream_update_params)(ctx.stream, params.as_mut_ptr(), 1);
            }
        }
        None => ctx
            .shared
            .set_error("PipeWire offered an unconvertible video format".to_owned()),
    }
}

unsafe extern "C" fn on_process(data: *mut c_void) {
    let ctx = unsafe { &*(data as *const CallbackCtx) };
    loop {
        // SAFETY: stream is live on this thread.
        let buffer = unsafe { (ctx.api.stream_dequeue_buffer)(ctx.stream) };
        if buffer.is_null() {
            break;
        }
        if let Some(frame) = unsafe { read_buffer(ctx, buffer) } {
            let mut shared = ctx.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            shared.frame = Some(Arc::new(frame));
            if shared.status.state == PortalScreenCaptureState::Starting {
                shared.status.state = PortalScreenCaptureState::Streaming;
            }
            drop(shared);
            ctx.shared.frame_ready.notify_all();
        }
        // SAFETY: buffer came from dequeue and is returned once.
        unsafe { (ctx.api.stream_queue_buffer)(ctx.stream, buffer) };
    }
}

/// Read one dequeued buffer into a converted frame. `None` for
/// empty/corrupted chunks, non-MemPtr/MemFd data, or a format we
/// have not negotiated yet — the buffer is still queued back by
/// the caller.
unsafe fn read_buffer(ctx: &CallbackCtx, buffer: *mut PwBuffer) -> Option<Frame> {
    let (format, width, height) = {
        let shared = ctx.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        shared.format?
    };
    // SAFETY: pw_buffer/spa_buffer/spa_data layouts per headers;
    // every pointer is null-checked before dereference and lengths
    // are clamped to the chunk/maxsize the producer declared.
    unsafe {
        let spa = (*buffer).buffer;
        if spa.is_null() || (*spa).n_datas == 0 || (*spa).datas.is_null() {
            return None;
        }
        let data = &*(*spa).datas;
        if data.chunk.is_null() {
            return None;
        }
        let chunk = &*data.chunk;
        if chunk.flags & SPA_CHUNK_FLAG_CORRUPTED != 0 || chunk.size == 0 {
            return None;
        }
        let stride = chunk.stride;
        let offset = (chunk.offset % data.maxsize.max(1)) as usize;
        let size = (chunk.size as usize).min(data.maxsize as usize);
        let bytes: Vec<u8> = match data.ty {
            SPA_DATA_MEM_PTR => {
                if data.data.is_null() {
                    return None;
                }
                let base = (data.data as *const u8).add(offset);
                std::slice::from_raw_parts(base, size).to_vec()
            }
            SPA_DATA_MEM_FD => {
                if !data.data.is_null() {
                    // MAP_BUFFERS already mmapped it for us.
                    let base = (data.data as *const u8).add(offset);
                    std::slice::from_raw_parts(base, size).to_vec()
                } else if data.fd >= 0 {
                    let map_len = data.maxsize as usize + data.mapoffset as usize;
                    let mapped = libc::mmap(
                        std::ptr::null_mut(),
                        map_len,
                        libc::PROT_READ,
                        libc::MAP_SHARED,
                        data.fd as c_int,
                        0,
                    );
                    if mapped == libc::MAP_FAILED {
                        return None;
                    }
                    let base = (mapped as *const u8)
                        .add(data.mapoffset as usize)
                        .add(offset);
                    let copied = std::slice::from_raw_parts(base, size).to_vec();
                    libc::munmap(mapped, map_len);
                    copied
                } else {
                    return None;
                }
            }
            _ => return None,
        };
        convert_frame(&bytes, format, width, height, stride)
    }
}

fn capture_thread(
    api: &'static PwApi,
    fd: OwnedFd,
    stream: PortalStream,
    shared: Arc<Shared>,
    loop_tx: std::sync::mpsc::Sender<Result<usize, String>>,
) {
    // SAFETY: every call below follows the documented PipeWire
    // client lifecycle; objects are destroyed in reverse order on
    // this thread after the main loop quits, and the listener hook
    // storage outlives the stream.
    unsafe {
        let main_loop = (api.main_loop_new)(std::ptr::null());
        if main_loop.is_null() {
            let _ = loop_tx.send(Err("pw_main_loop_new failed".to_owned()));
            return;
        }
        let context =
            (api.context_new)((api.main_loop_get_loop)(main_loop), std::ptr::null_mut(), 0);
        if context.is_null() {
            let _ = loop_tx.send(Err("pw_context_new failed".to_owned()));
            (api.main_loop_destroy)(main_loop);
            return;
        }
        // PipeWire takes ownership of the fd (closes it on
        // disconnect/error).
        let core = (api.context_connect_fd)(context, fd.as_raw_fd(), std::ptr::null_mut(), 0);
        std::mem::forget(fd);
        if core.is_null() {
            let _ = loop_tx.send(Err(format!(
                "pw_context_connect_fd failed: {}",
                std::io::Error::last_os_error()
            )));
            (api.context_destroy)(context);
            (api.main_loop_destroy)(main_loop);
            return;
        }

        let props = (api.properties_new)(std::ptr::null());
        if !props.is_null() {
            for (key, value) in [
                (c"media.type", c"Video"),
                (c"media.category", c"Capture"),
                (c"media.role", c"Screen"),
            ] {
                (api.properties_set)(props, key.as_ptr(), value.as_ptr());
            }
            if let Some(serial) = stream.pipewire_serial {
                if let Ok(value) = CString::new(serial.to_string()) {
                    // PW_KEY_TARGET_OBJECT: target by never-reused
                    // object.serial (ScreenCast v6) instead of the
                    // recyclable node id.
                    (api.properties_set)(props, c"target.object".as_ptr(), value.as_ptr());
                }
            }
        }
        let pw_stream = (api.stream_new)(core, c"openrecorder-capture".as_ptr(), props);
        if pw_stream.is_null() {
            let _ = loop_tx.send(Err("pw_stream_new failed".to_owned()));
            (api.core_disconnect)(core);
            (api.context_destroy)(context);
            (api.main_loop_destroy)(main_loop);
            return;
        }

        let mut ctx = CallbackCtx {
            api,
            shared: shared.clone(),
            stream: pw_stream,
        };
        let events = PwStreamEvents {
            version: 2, // PW_VERSION_STREAM_EVENTS
            destroy: None,
            state_changed: Some(on_state_changed),
            control_info: None,
            io_changed: None,
            param_changed: Some(on_param_changed),
            add_buffer: None,
            remove_buffer: None,
            process: Some(on_process),
            drained: None,
            command: None,
            trigger_done: None,
        };
        // spa_hook is link(16) + callbacks(16) + removed(8) + priv(8).
        let mut hook = [0usize; 8];
        (api.stream_add_listener)(
            pw_stream,
            hook.as_mut_ptr() as *mut c_void,
            &events,
            &mut ctx as *mut CallbackCtx as *mut c_void,
        );

        let preferred = stream
            .has_geometry
            .then(|| (stream.width.max(1) as u32, stream.height.max(1) as u32));
        let format_pod = enum_format_pod(preferred);
        let mut params = [format_pod.as_ptr()];
        let target = if stream.pipewire_serial.is_some() {
            PW_ID_ANY
        } else {
            stream.node_id
        };
        let rc = (api.stream_connect)(
            pw_stream,
            SPA_DIRECTION_INPUT,
            target,
            PW_STREAM_FLAG_AUTOCONNECT | PW_STREAM_FLAG_MAP_BUFFERS,
            params.as_mut_ptr(),
            1,
        );
        if rc < 0 {
            let _ = loop_tx.send(Err(format!(
                "pw_stream_connect to node {} failed: {}",
                stream.node_id,
                std::io::Error::from_raw_os_error(-rc)
            )));
            (api.stream_destroy)(pw_stream);
            (api.core_disconnect)(core);
            (api.context_destroy)(context);
            (api.main_loop_destroy)(main_loop);
            return;
        }

        let _ = loop_tx.send(Ok(main_loop as usize));
        (api.main_loop_run)(main_loop);

        (api.stream_disconnect)(pw_stream);
        (api.stream_destroy)(pw_stream);
        (api.core_disconnect)(core);
        (api.context_destroy)(context);
        (api.main_loop_destroy)(main_loop);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_stream() -> PortalStream {
        PortalStream {
            node_id: 42,
            pipewire_serial: None,
            x: 1920,
            y: 0,
            width: 4,
            height: 2,
            has_geometry: true,
        }
    }

    #[test]
    fn enum_format_pod_is_well_formed() {
        let pod = enum_format_pod(Some((1920, 1080)));
        assert_eq!(pod.len() % 8, 0);
        assert_eq!(read_u32(&pod, 4), Some(SPA_TYPE_OBJECT));
        assert_eq!(read_u32(&pod, 8), Some(SPA_TYPE_OBJECT_FORMAT));
        assert_eq!(read_u32(&pod, 12), Some(SPA_PARAM_ENUM_FORMAT));
        assert_eq!(read_u32(&pod, 0).unwrap() as usize + 8, pod.len());
    }

    #[test]
    fn format_pod_round_trips_through_parser() {
        // Build a negotiated-format pod the way a compositor would:
        // plain Id + Rectangle props.
        let mut props = Vec::new();
        push_prop(&mut props, SPA_FORMAT_MEDIA_TYPE, |b| {
            push_id_pod(b, SPA_MEDIA_TYPE_VIDEO)
        });
        push_prop(&mut props, SPA_FORMAT_VIDEO_FORMAT, |b| {
            push_id_pod(b, VideoFormat::Bgrx.id())
        });
        push_prop(&mut props, SPA_FORMAT_VIDEO_SIZE, |b| {
            push_rectangle_pod(b, 2560, 1440)
        });
        let pod = object_pod(SPA_TYPE_OBJECT_FORMAT, SPA_PARAM_FORMAT, props);
        assert_eq!(
            parse_format_pod(&pod),
            Some((VideoFormat::Bgrx, 2560, 1440))
        );
        // Garbage / truncated / unknown format: None, never panic.
        assert_eq!(parse_format_pod(&[]), None);
        assert_eq!(parse_format_pod(&pod[..20]), None);
        let mut props = Vec::new();
        push_prop(&mut props, SPA_FORMAT_VIDEO_FORMAT, |b| push_id_pod(b, 2)); // I420
        push_prop(&mut props, SPA_FORMAT_VIDEO_SIZE, |b| {
            push_rectangle_pod(b, 640, 480)
        });
        let pod = object_pod(SPA_TYPE_OBJECT_FORMAT, SPA_PARAM_FORMAT, props);
        assert_eq!(parse_format_pod(&pod), None);
    }

    #[test]
    fn buffers_pod_requests_memfd_only() {
        let pod = buffers_pod(1920, 1080, VideoFormat::Bgrx);
        assert_eq!(read_u32(&pod, 8), Some(SPA_TYPE_OBJECT_PARAM_BUFFERS));
        assert_eq!(read_u32(&pod, 12), Some(SPA_PARAM_BUFFERS));
        assert_eq!(read_u32(&pod, 0).unwrap() as usize + 8, pod.len());
    }

    #[test]
    fn convert_frame_handles_stride_and_channel_order() {
        // 2x2 BGRx with 4 bytes row padding.
        let data: Vec<u8> = vec![
            10, 20, 30, 255, 40, 50, 60, 255, 0, 0, 0, 0, // row 0 + pad
            70, 80, 90, 255, 100, 110, 120, 255, 0, 0, 0, 0, // row 1 + pad
        ];
        let frame = convert_frame(&data, VideoFormat::Bgrx, 2, 2, 12).unwrap();
        assert_eq!(
            frame.rgb24,
            vec![30, 20, 10, 60, 50, 40, 90, 80, 70, 120, 110, 100]
        );
        // Short buffer / bad stride: None.
        assert!(convert_frame(&data[..8], VideoFormat::Bgrx, 2, 2, 12).is_none());
        assert!(convert_frame(&data, VideoFormat::Bgrx, 2, 2, 4).is_none());
        // xRGB: padding byte first.
        let frame = convert_frame(&[255, 1, 2, 3], VideoFormat::Xrgb, 1, 1, 4).unwrap();
        assert_eq!(frame.rgb24, vec![1, 2, 3]);
    }

    #[test]
    fn crop_frame_clamps_to_granted_monitor() {
        // 4x2 frame, pixel value = x + y*10 in R.
        let mut rgb24 = Vec::new();
        for y in 0..2 {
            for x in 0..4 {
                rgb24.extend_from_slice(&[(x + y * 10) as u8, 0, 0]);
            }
        }
        let frame = Frame {
            width: 4,
            height: 2,
            rgb24,
        };
        let stream = test_stream(); // at (1920,0), 4x2 logical
        let cap = crop_frame(&frame, &stream, Rect::new(1921, 0, 1923, 2)).unwrap();
        assert_eq!((cap.origin_x, cap.origin_y), (1921, 0));
        assert_eq!((cap.image.width, cap.image.height), (2, 2));
        assert_eq!(cap.image.rgb24, vec![1, 0, 0, 2, 0, 0, 11, 0, 0, 12, 0, 0]);
        // Straddling the left edge clamps, origin reports truth.
        let cap = crop_frame(&frame, &stream, Rect::new(1900, 0, 1922, 1)).unwrap();
        assert_eq!((cap.origin_x, cap.image.width), (1920, 2));
        // Fully off the granted monitor / inverted: None.
        assert!(crop_frame(&frame, &stream, Rect::new(0, 0, 100, 100)).is_none());
        assert!(crop_frame(&frame, &stream, Rect::new(1923, 0, 1921, 2)).is_none());
    }

    #[test]
    fn crop_frame_resamples_scaled_monitor_to_logical() {
        // 8x4 physical frame for a 4x2 logical monitor (200% scale):
        // R = physical x. Logical pixel centres land on odd columns.
        let mut rgb24 = Vec::new();
        for _y in 0..4 {
            for x in 0..8 {
                rgb24.extend_from_slice(&[x as u8, 0, 0]);
            }
        }
        let frame = Frame {
            width: 8,
            height: 4,
            rgb24,
        };
        let cap = crop_frame(&frame, &test_stream(), Rect::new(1920, 0, 1924, 2)).unwrap();
        assert_eq!((cap.image.width, cap.image.height), (4, 2));
        let reds: Vec<u8> = cap.image.rgb24.iter().step_by(3).copied().collect();
        assert_eq!(reds, vec![1, 3, 5, 7, 1, 3, 5, 7]);
    }

    /// Real PipeWire daemon + videotestsrc node: the frame path
    /// (dlopen, format negotiation, buffer dequeue, conversion,
    /// crop) against actual libpipewire, no portal/compositor.
    /// Needs `pipewire` + `pw-cli` installed; run with
    /// `cargo test -p openrecorder-engine --lib -- --ignored pipewire_capture`.
    #[test]
    #[ignore = "needs a PipeWire daemon (pipewire + pw-cli) on the machine"]
    fn pipewire_capture_against_real_daemon() {
        use std::os::unix::net::UnixStream;
        let runtime =
            std::env::temp_dir().join(format!("openrecorder-pw-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&runtime);
        std::fs::create_dir_all(&runtime).unwrap();
        // The stock daemon config has no spa-libs mapping for
        // videotestsrc; add one in a private config copy.
        let config_dir = runtime.join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        if let Ok(stock) = std::fs::read_to_string("/usr/share/pipewire/pipewire.conf") {
            let patched = stock.replacen(
                "support.*       = support/libspa-support",
                "support.*       = support/libspa-support\n    videotestsrc    = videotestsrc/libspa-videotestsrc",
                1,
            );
            std::fs::write(config_dir.join("pipewire.conf"), patched).unwrap();
        }
        let mut daemon = std::process::Command::new("pipewire")
            .env("XDG_RUNTIME_DIR", &runtime)
            .env("PIPEWIRE_CONFIG_DIR", &config_dir)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("pipewire daemon binary");
        // Wait for the daemon socket.
        let socket = runtime.join("pipewire-0");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !socket.exists() {
            assert!(Instant::now() < deadline, "pipewire socket never appeared");
            std::thread::sleep(Duration::from_millis(50));
        }
        // A session manager assigns the driver that makes the
        // test source produce frames; without it the node stays
        // suspended. WirePlumber needs a session bus, so give it a
        // private one. Best-effort: some setups link without one.
        let mut bus = std::process::Command::new("dbus-daemon")
            .args([
                "--session",
                "--print-address=1",
                "--print-pid=1",
                "--nofork",
            ])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .ok();
        let bus_address = bus.as_mut().and_then(|b| {
            use std::io::{BufRead, BufReader};
            BufReader::new(b.stdout.take()?).lines().next()?.ok()
        });
        let mut session_manager = std::process::Command::new("wireplumber")
            .env("XDG_RUNTIME_DIR", &runtime)
            .env(
                "DBUS_SESSION_BUS_ADDRESS",
                bus_address.as_deref().unwrap_or_default(),
            )
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .ok();
        std::thread::sleep(Duration::from_secs(2));
        // A video source node to capture from.
        let out = std::process::Command::new("pw-cli")
            .env("XDG_RUNTIME_DIR", &runtime)
            .args([
                "create-node",
                "spa-node-factory",
                "{ factory.name=videotestsrc node.name=openrecorder-testsrc object.linger=true }",
            ])
            .output()
            .expect("pw-cli create-node");
        let stdout = String::from_utf8_lossy(&out.stdout);
        // pw-cli prints e.g. "created node id: 31" (version-dependent);
        // fall back to listing nodes and finding ours by name.
        let node_id: u32 = stdout
            .split(|c: char| !c.is_ascii_digit())
            .filter_map(|t| t.parse::<u32>().ok())
            .last()
            .unwrap_or_else(|| {
                let list = std::process::Command::new("pw-cli")
                    .env("XDG_RUNTIME_DIR", &runtime)
                    .args(["list-objects", "Node"])
                    .output()
                    .unwrap();
                let text = String::from_utf8_lossy(&list.stdout).into_owned();
                let mut current = None;
                for line in text.lines() {
                    if let Some(rest) = line.trim().strip_prefix("id ") {
                        current = rest
                            .split(',')
                            .next()
                            .and_then(|v| v.trim().parse::<u32>().ok());
                    }
                    if line.contains("openrecorder-testsrc") {
                        return current.expect("node id before name");
                    }
                }
                panic!("testsrc node not found in pw-cli output:\n{text}");
            });

        // The portal would hand us this fd via OpenPipeWireRemote;
        // here we connect to the daemon socket directly.
        let sock = UnixStream::connect(&socket).expect("connect pipewire socket");
        let fd = OwnedFd::from(sock);
        let stream = PortalStream {
            node_id,
            pipewire_serial: None,
            x: 0,
            y: 0,
            width: 0,
            height: 0,
            has_geometry: false,
        };
        let capture = PortalScreenCapture::start(fd, stream).expect("capture start");
        let cap = capture
            .capture(Rect::new(0, 0, 64, 64), Duration::from_secs(10))
            .unwrap_or_else(|| panic!("frame from videotestsrc; status: {:?}", capture.status()));
        assert_eq!((cap.origin_x, cap.origin_y), (0, 0));
        assert_eq!((cap.image.width, cap.image.height), (64, 64));
        assert_eq!(cap.image.rgb24.len(), 64 * 64 * 3);
        // videotestsrc is a colour pattern, not a solid frame.
        let first = &cap.image.rgb24[..3];
        assert!(
            cap.image.rgb24.chunks_exact(3).any(|px| px != first),
            "frame is solid {first:?}, expected a test pattern"
        );
        assert_eq!(capture.status().state, PortalScreenCaptureState::Streaming);
        drop(capture);
        if let Some(sm) = session_manager.as_mut() {
            let _ = sm.kill();
        }
        if let Some(b) = bus.as_mut() {
            let _ = b.kill();
        }
        let _ = daemon.kill();
        let _ = std::fs::remove_dir_all(&runtime);
    }
}
