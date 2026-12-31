//! Glue for the batch-3 edit dialogs — FIND PIXEL, FIND IMAGE,
//! IF PIXEL COLOR EQUALS, IF PIXEL FOUND, IF IMAGE — ports of
//! the specification, the specification, the specification,
//! the specification, the specification plus the shared
//! `SelectorUtils` capture flows (`ColorPickerForm`, `ImageOverlayForm`).
//!
//! Structure mirrors `launcher_dialogs.rs`: plain-Rust draft structs that
//! map 1:1 onto the `.slint` in-out properties, `load_*`/`apply_*` against
//! the concrete engine commands, `*_from_line` loaders that read a
//! command's `to_line()` output (trait objects can't be downcast, so the
//! shell feeds `command.lock().to_line()`), and `build_*` constructors
//! returning a fresh [`SharedCommand`] for `AppState::replace_command`.
//!
//! spec-faithful quirks preserved:
//! - On-disk colour is DECIMAL `0xRRGGBB` (`to_line` writes `{}`); the
//!   dialog text/swatch are HEX `"X6"` (`tbRGBColor`, `Color.ToString`).
//! - FIND PIXEL / IF PIXEL FOUND rect file order is `T : L : B : R`
//!   (edges); coordinate fields preserve ±100000 (E2).
//! - FIND IMAGE / IF IMAGE region file order is `L;T;W;H` (x,y,w,h) and
//!   the OK path writes `Rect(left, top, left+w, top+h)` edges.
//! - `btnTest` (`BaseEditIfForm`) runs `SaveCommand()` then
//!   `EvaluateCondition()` — see [`eval_condition`] methods appended to
//!   `commands_if.rs`; `relative_coordinates` is ignored there exactly
//!   like the specified.
//! - ImageOverlayForm "cancel" (Escape) reports a 0x0 rect; that empty
//!   selection (or a failed image capture) leaves the dialog's previous
//!   image / rect fields untouched instead of wiping them — cancelling
//!   a re-capture must not destroy the capture already in the dialog.
//!
//! internal notes:
//! - `SaveCommand` colour gate: C# only checks `Trim()==""` and lets
//!   `Convert.ToUInt32` throw on garbage hex; we reject unparseable text
//!   with the same message up front.
//! - NumericUpDown fields can't hold non-numeric text in C# (it reverts
//!   on validation); free text that doesn't parse rejects on OK and
//!   keeps the dialog open, like edit1/edit2 (E2). Coordinate fields
//!   accept ±100000 instead of the designer 0..=10000 so stored
//!   multi-monitor rects (negative / >10000) survive an edit instead
//!   of being silently clamped on load/OK.
//! - The picImage preview is an RGB8 [`slint::Image`] built from the
//!   stored bytes (C# keeps a `Bitmap`); byte content is unchanged.
//! - FIND IMAGE re-encodes `_selectedBitmap` on every OK in C#; we keep
//!   the stored/captured bytes verbatim (canonical re-encode happens in
//!   `to_line` via `get_bitmap_as_base64` anyway).
//! - `EditDialogBase`'s `ok`/`cancel`/`test`/`help` callbacks are NOT
//!   re-exported by Slint `inherits`; the `edit3_*.slint` files forward
//!   them to `ok-pressed`/`cancel-pressed`/`test-pressed`/`help-pressed`
//!   and the `open_edit_*` wrappers below wire them (same pattern as
//!   `dialogs_edit1`/`dialogs_edit4`).
//! - F2 / ColorPickerForm sampling uses `get_pixel_rgb` only (the specified
//!   `WinApi.GetPixelUintColor` path — no 1x1-capture fallback that
//!   `screen_match::get_pixel_color` adds for playback); a failed read
//!   yields no pick instead of the CLR_INVALID magenta (see
//!   `sample_cursor_pixel`).
//! - The RGB swatch follows hand-typed hex live (`tbRGBColor_TextChanged`):
//!   each form forwards `changed rgb-text` as `rgb-text-changed` and the
//!   openers wire it to the `sync_*_swatch_text` helpers.
//! - ImageOverlayForm drag coords are GLOBAL-cursor polled
//!   (`Host::get_cursor_pos` + `overlay_drag_poll`) to match the specified
//!   `Cursor.Position` reads — see `overlay_cursor_logical` and
//!   docs/internal design notes BD59 for the residual off-window `up` gap.

use std::cell::{Cell, RefCell};
use std::io::Cursor;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use openrecorder_engine::command::{
    EditDialogFields, IfImageDialogFields, IfPixelColorDialogFields, IfPixelFoundDialogFields,
    MacroCommand,
};
use openrecorder_engine::commands::misc::{FindImageCommand, FindPixelCommand};
use openrecorder_engine::commands_if::{IfImageCommand, IfPixelColorCommand, IfPixelFoundCommand};
use openrecorder_engine::host::{PlatformHost, ScreenCaptureRgb24};
use openrecorder_engine::mcr;
use openrecorder_engine::primitives::Rect;
use openrecorder_engine::screen_match::{self, Rgb24Image};
use openrecorder_engine::SharedCommand;
use slint::ComponentHandle;

use crate::dialogs_edit1::impl_focus_field;
use crate::dialogs_edit1::{
    arm_prevent_form_close, notify_reject_focus, DialogOutcome, DialogReject, EditDialogHooks,
    FocusField, NotifyRequest,
};
use crate::dialogs_edit2::lock_command;
use crate::{
    ColorPickerForm, EditFindImageForm, EditFindPixelForm, EditIfImageForm, EditIfPixelForm,
    EditIfPixelFoundForm, ImageOverlayForm,
};

/// `SelectorUtils` `parent.Hide()`/`parent.Show()` — hides the calling
/// edit form while a capture picker owns the screen. `show()`/`hide()`
/// are generated per-component inherent methods, so this stays a macro.
macro_rules! dialog_hide_setter {
    ($f:expr, $session:expr) => {{
        // Generated component handles are not `Clone`; a second
        // weak upgrade is the strong handle the setter retains.
        // Unreachable-None while `$f` itself is alive.
        let session = $session.clone();
        $f.as_weak().upgrade().map(move |form| {
            retained_hide_setter(
                form,
                |f| {
                    let _ = f.hide();
                },
                move |f| {
                    // A queued OK/Cancel/X can close the dialog while
                    // the picker/overlay is up; restoring must not
                    // resurrect a dialog whose close already fired.
                    if session_finished(&session) {
                        return;
                    }
                    let _ = f.show();
                    // The main window's restore is flag+tick (50 ms
                    // shell tick), so it re-shows AFTER this dialog and
                    // stacks above it where no WM/topmost chrome keeps
                    // the modal dialog on top (bare X11). Re-applying
                    // the X11 modality retries until the owner is
                    // visible again, then re-asserts transient/modal
                    // and raises the dialog back over its owner
                    // (no-op on Windows/macOS, whose topmost dialog
                    // chrome survives hide/show).
                    crate::dialog_shell::apply_linux_x11_modality(f);
                },
            )
        })
    }};
}

/// Hide/show setter that RETAINS a strong handle to the form for its
/// whole lifetime. A shown Slint window keeps its component alive on
/// its own, but `hide()` drops that last reference when nothing else
/// holds the form — the edit openers keep only weak handles in their
/// callbacks, so a weak-only setter lost the form the moment a capture
/// picker hid it: the restore `show()` upgraded a dead weak, the edit
/// dialog never came back, its `on_closed` never fired, and
/// `pending_dialog` wedged every later menu action (Help > About/
/// Register dead until restart). The setter lives in the picker's
/// callbacks, so the form survives exactly the hidden interval and is
/// released once the picker closes and the form is shown again.
fn retained_hide_setter<T: 'static>(
    form: T,
    hide: impl Fn(&T) + 'static,
    show: impl Fn(&T) + 'static,
) -> Rc<dyn Fn(bool)> {
    Rc::new(move |hidden: bool| {
        if hidden {
            hide(&form);
        } else {
            show(&form);
        }
    })
}

// ---------------------------------------------------------------------------
// Shared constants (verbatim C# MessageBox texts)
// ---------------------------------------------------------------------------

/// `MessageBox.Show("Enter valid color please", "Error", ...)`.
pub const INVALID_COLOR_MESSAGE: &str = "Enter valid color please";
/// `MessageBox.Show("No image specified", "Error", ...)`.
pub const NO_IMAGE_MESSAGE: &str = "No image specified";
/// Enabled search rectangle whose Right/Bottom are before Left/Top:
/// playback scans Right/Bottom as the last pixel (inclusive), so only
/// inverted edges scan nothing while looking armed.
pub const INVALID_RECT_MESSAGE: &str =
    "Enter a valid rectangle please — Right must not be less than Left and Bottom must not be less than Top, otherwise nothing can be found in it.";
/// Specific-region width/height of zero (the image-region twin of
/// [`INVALID_RECT_MESSAGE`]; wording matches the move-window size
/// gate).
pub const INVALID_REGION_SIZE_MESSAGE: &str = "Enter a valid width/height please";
/// `lblHelp_Click` MessageBox text (`BaseEditIfForm`), verbatim.
pub const IF_HELP_MESSAGE: &str = "The IF statement controls the execution of a block of commands (or a single command) depending on whether the condition is TRUE.\n\nIf the condition is TRUE, Macro Player executes the subsequent commands that follow the IF statement.\nIf the condition is FALSE, flow control skips to the corresponding 'ENDIF' statement.\nAn optional ELSE statement executes subsequent commands if the condition is FALSE.\n\nHere's how it works: 'IF [condition] [do-this] ELSE [do-that] END IF'\n\nMacro Recorder offers various IF statements:\n-'IF Message' which displays a message with YES and NO buttons (evaluates to TRUE if user presses YES)\n-\"IF File Exists\" which searches for a file (evaluates to TRUE if a file exists)\n-\"IF Clipboard Text Equals\" checks if the text in the clipboard is equal to the given text\netc.\n\nThe IF-statements can also be used to \"wait for\" something, see the manual for more info.\n\nNOTE: always remeber to insert ENDIF statements!!! Otherwise your logic may be corrupted.";
/// `btnTest_Click` catch-arm MessageBox text.
pub const IF_TEST_ERROR_MESSAGE: &str = "Error. Could not test the IF command.";
/// `btnTest_Click` result MessageBox title.
pub const IF_TEST_TITLE: &str = "Testing the IF-command";

/// `bool.ToString()` for the Test result box.
pub fn if_test_result_text(ok: bool) -> &'static str {
    if ok {
        "True"
    } else {
        "False"
    }
}

// ---------------------------------------------------------------------------
// Colour helpers (tbRGBColor / picColor)
// ---------------------------------------------------------------------------

/// `Convert.ToUInt32(text, 16)`: trims surrounding whitespace, accepts
/// mixed-case hex AND an optional `0x`/`0X` prefix, rejects empty and
/// signs. Values above `0xFFFFFF` also reject: a colour is `0xRRGGBB`,
/// so e.g. `FFFFFFFF` could never equal a screen pixel while the
/// swatch masked it to white — accepting it stored a never-matching
/// colour behind a valid-looking preview.
pub fn parse_color_hex(text: &str) -> Option<u32> {
    parse_color_hex_raw(text).filter(|&v| v <= 0xFF_FFFF)
}

/// [`parse_color_hex`] without the `0xRRGGBB` bound — only for
/// recognising an equivalent spelling (case, padding, `0x` prefix,
/// leading zeros) of a stored out-of-range colour.
fn parse_color_hex_raw(text: &str) -> Option<u32> {
    let t = text.trim();
    let digits = t
        .strip_prefix("0x")
        .or_else(|| t.strip_prefix("0X"))
        .unwrap_or(t);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u32::from_str_radix(digits, 16).ok()
}

/// `color.ToString("X6")` — the dialog's hex text format.
pub fn format_color_hex(color: u32) -> String {
    format!("{color:06X}")
}

/// `Color.FromArgb(color + -16777216)` — opaque RGB swatch colour.
pub fn swatch_color(color: u32) -> slint::Color {
    slint::Color::from_rgb_u8(
        ((color >> 16) & 0xFF) as u8,
        ((color >> 8) & 0xFF) as u8,
        (color & 0xFF) as u8,
    )
}

/// `tbRGBColor_TextChanged`: the swatch only updates when the text is
/// exactly 6 chars AND parses as hex; failures keep the old colour.
/// Returns `None` when the specified handler would leave the swatch untouched.
pub fn rgb_swatch(text: &str) -> Option<slint::Color> {
    if text.len() != 6 {
        return None;
    }
    parse_color_hex(text).map(swatch_color)
}

// ---------------------------------------------------------------------------
// NumericUpDown read-back
// ---------------------------------------------------------------------------

/// NumericUpDown.Value read-back for an ENABLED field: free text parses
/// like `decimal.Parse` (fraction truncates, `,` group separators),
/// clamps to `[min, max]`, and unparseable input rejects (E2) — the
/// previous silent fallback to 0 destroyed the stored value on OK.
fn updown_value(text: &str, min: i32, max: i32, field: &'static str) -> Result<i32, DialogReject> {
    crate::dialogs_edit1::parse_clamped(text, min as i64, max as i64, field).map(|v| v as i32)
}

/// Lenient read-back for a DISABLED field group (rect fields while
/// `cbRectangle` is off): OK must not wedge on text the user can't
/// edit (E4 principle), so unparseable text falls back to the stored
/// component (`fallback`) — the same keep-previous rule the Mouse /
/// MoveWnd dialogs apply to their disabled fields. Falling back to 0
/// silently zeroed a stored rect edge the user could no longer edit
/// (type garbage, uncheck `cbRectangle`, OK). Parseable values
/// round-trip through the widened coordinate range.
fn updown_value_lenient(text: &str, min: i32, max: i32, fallback: i32) -> i32 {
    match openrecorder_engine::parse_updown_decimal(text) {
        Some(v) => v.trunc().clamp(min as f64, max as f64) as i32,
        None => fallback,
    }
}

/// The integer a NumericUpDown field's text denotes under the
/// updown grammar (fraction truncates), or `None` when it does not
/// parse or falls outside `i32`. Used to recognise an equivalent
/// spelling of a stored value — padding, a leading `+`/zeros, a
/// group separator — which is the same value, not an edit.
fn updown_text_value(text: &str) -> Option<i32> {
    let v = openrecorder_engine::parse_updown_decimal(text)?.trunc();
    if (i32::MIN as f64..=i32::MAX as f64).contains(&v) {
        Some(v as i32)
    } else {
        None
    }
}

/// Read-back that keeps a stored value outside the field range while
/// the field still holds that value — the untouched verbatim text
/// load put there, or an equivalent spelling of it. The loader and
/// playback carry such values as stored (a similarity past 100
/// loosens the match tolerance, a coordinate past the bound still
/// names its point), so clamping on a no-op OK — or an OK that only
/// toggles another field — silently rewrote the command to a
/// different condition. Edited text keeps the parse-and-clamp
/// behaviour, like the mouse dialog's coordinate preservation.
fn preserved_updown(
    text: &str,
    min: i32,
    max: i32,
    field: &'static str,
    stored: Option<i32>,
) -> Result<i32, DialogReject> {
    if let Some(stored) = stored {
        if !(min..=max).contains(&stored) && updown_text_value(text) == Some(stored) {
            return Ok(stored);
        }
    }
    updown_value(text, min, max, field)
}

/// [`preserved_updown`] for a field whose minimum is 0 and
/// where 0 is a deliberate value (the image similarity's
/// near-exact tolerance): edited negative or sub-1-fraction
/// text rejects instead of clamping/truncating into that 0,
/// while an untouched out-of-range stored value still
/// survives and over-max still clamps.
fn preserved_updown_zero_is_value(
    text: &str,
    max: i32,
    field: &'static str,
    stored: Option<i32>,
) -> Result<i32, DialogReject> {
    if let Some(stored) = stored {
        if !(0..=max).contains(&stored) && updown_text_value(text) == Some(stored) {
            return Ok(stored);
        }
    }
    crate::dialogs_edit1::parse_clamped_zero_is_value(text, max as i64, field).map(|v| v as i32)
}

/// Colour twin of [`preserved_updown`]: a stored colour above
/// `0xFFFFFF` loads as its verbatim hex text, which the typed-input
/// gate rejects — so an untouched OK (or one editing only X/Y, the
/// rect, or a flag) could not save at all without replacing a colour
/// playback compares exactly. Keep it while the text still denotes
/// that colour (any case/padding/`0x` spelling); other typed text
/// still goes through [`parse_color_hex`].
fn preserved_color(text: &str, stored: Option<u32>) -> Result<u32, DialogReject> {
    if let Some(stored) = stored {
        if stored > 0xFF_FFFF && parse_color_hex_raw(text) == Some(stored) {
            return Ok(stored);
        }
    }
    parse_color_hex(text).ok_or(DialogReject::MessageFocused {
        text: INVALID_COLOR_MESSAGE,
        focus: "rgb",
    })
}

/// Coordinate range for rect/region edges. The designer range is
/// 0..=10000 (C# throws loading stored values outside it); widened so
/// multi-monitor rects with negative or >10000 edges are preserved
/// instead of silently clamped (E2).
const COORD_MAX: i32 = 100_000;
/// `numSimilarity` default NumericUpDown range 0..=100.
const SIMILARITY_MAX: i32 = 100;
/// `tbX`/`tbY` on EditIfPixelForm: designer `Minimum = -10000`,
/// `Maximum = 10000` (the designer decimal `{10000, 0, 0, int.MinValue}`
/// is -10000, not `int.MinValue` — the sign flag applies to the whole
/// 96-bit value). Widened to ±100000 like the rect edges (E2).
const PIXEL_XY_MAX: i32 = 100_000;

// ---------------------------------------------------------------------------
// Cursor pixel sampling (F2 pick + ColorPickerForm)
// ---------------------------------------------------------------------------

/// One cursor-pixel sample: absolute screen position + `0xRRGGBB` colour —
/// the `ColorPickerForm.X/Y/RgbColor` triple (and the F2 KeyUp payload).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorPixel {
    pub x: i32,
    pub y: i32,
    /// `0xRRGGBB` — already BGR->RGB swapped like `Ext.SwitchColorFormatBGRRGB`.
    pub color: u32,
}

/// `WinApi.GetCursorPos` + `WinApi.GetPixelUintColor` +
/// `Ext.SwitchColorFormatBGRRGB`: `Host.GetPixelRgb` returns `0xRRGGBB`
/// and the double swap is the identity, so the raw `get_pixel_rgb` value
/// is used verbatim. Returns `None` when the cursor position is
/// unavailable OR the pixel itself cannot be read (capture denied /
/// failed, off-screen): the specified Windows `GetPixel` never fails for an
/// on-screen cursor, but on the capture-based backends a failed read
/// used to surface as the `0xFF00FF` CLR_INVALID magenta, so F2 / the
/// colour picker silently wrote a fake magenta into the macro as if
/// the user had picked it. No pick is better than a wrong pick — the
/// callers already treat `None` as "leave the fields alone".
pub fn sample_cursor_pixel(host: &dyn PlatformHost) -> Option<CursorPixel> {
    let (x, y) = host.get_cursor_pos()?;
    Some(CursorPixel {
        x,
        y,
        color: host.get_pixel_rgb(x, y)?,
    })
}

/// `ColorPickerForm.timer1_Tick`: push the live cursor readout into the
/// form's `cursor-x`/`cursor-y`/`sampled-color` properties.
pub fn color_picker_poll(form: &ColorPickerForm, host: &dyn PlatformHost) {
    if let Some(p) = sample_cursor_pixel(host) {
        form.set_cursor_x(p.x.to_string().into());
        form.set_cursor_y(p.y.to_string().into());
        form.set_sampled_color(swatch_color(p.color));
        form.set_sampled_rgb(format_color_hex(p.color).into());
    }
}

/// `ColorPickerForm_KeyUp` (VK113 = F2): re-sample, refresh the labels,
/// latch `X`/`Y`/`RgbColor` (`last-x`/`last-y`/`last-rgb`) and return the
/// pick. The shell closes the picker window on `Some`, like `Close()`.
pub fn color_picker_confirm(
    form: &ColorPickerForm,
    host: &dyn PlatformHost,
) -> Option<CursorPixel> {
    let p = sample_cursor_pixel(host)?;
    form.set_cursor_x(p.x.to_string().into());
    form.set_cursor_y(p.y.to_string().into());
    form.set_sampled_color(swatch_color(p.color));
    form.set_sampled_rgb(format_color_hex(p.color).into());
    form.set_last_x(p.x);
    form.set_last_y(p.y);
    form.set_last_rgb(p.color as i32);
    Some(p)
}

// ---------------------------------------------------------------------------
// ImageOverlayForm region select + SelectorUtils captures
// ---------------------------------------------------------------------------

/// Size the overlay window to the host screen — the specified form is
/// `WindowState=Maximized` on the primary display.
pub fn overlay_set_screen(form: &ImageOverlayForm, host: &dyn PlatformHost) {
    // C# maximizes on the PRIMARY display (`Screen.PrimaryScreen`),
    // not the all-monitor union.
    let sf = form.window().scale_factor();
    let physical = host.screen_coords_physical();
    form.set_screen_width(overlay_screen_logical(
        host.primary_screen_width(),
        sf,
        physical,
    ));
    form.set_screen_height(overlay_screen_logical(
        host.primary_screen_height(),
        sf,
        physical,
    ));
}

/// Host screen px -> Slint logical units for window sizing. When
/// engine coordinates are PHYSICAL px (Windows per-monitor-aware,
/// Linux X11 root geometry) while Slint lengths are logical, divide
/// by the window scale factor or the overlay renders `scale`x
/// oversized at >100% DPI. Logical-coordinate hosts (macOS points,
/// Wayland portal) pass through. Keyed off the host, not `cfg!`:
/// Linux is physical under X11 and logical under the portal.
fn overlay_screen_logical(px: i32, scale_factor: f32, physical: bool) -> f32 {
    if physical {
        px as f32 / scale_factor.max(f32::EPSILON)
    } else {
        px as f32
    }
}

/// Slint logical drag coords -> engine screen px. Physical-px
/// hosts (Windows, Linux X11) scale logical units back up;
/// logical hosts (macOS points, Wayland portal) already share the
/// engine's coordinate space. Cursor positions are INTEGER screen
/// px, so each endpoint rounds to the nearest whole px — `as i32`
/// truncation drops a px at fractional DPI (125/150/175%).
fn overlay_logical_to_engine(v: f32, scale_factor: f32, physical: bool) -> i32 {
    if physical {
        (v * scale_factor).round() as i32
    } else {
        v.round() as i32
    }
}

/// `region-selected(x, y, w, h)` floats (window-relative logical
/// units) -> engine `Rect` edges. The .slint already normalizes
/// drag direction with min/abs like the specified MouseMove logic.
/// `scale_factor` is the overlay window's DPI scale (see
/// [`overlay_screen_logical`]).
pub fn overlay_rect(x: f32, y: f32, w: f32, h: f32, scale_factor: f32, physical: bool) -> Rect {
    overlay_rect_at(x, y, w, h, scale_factor, physical, (0, 0))
}

/// [`overlay_rect`] with the overlay window's top-left in engine
/// coords added back. Drag coords are window-relative (the global
/// cursor sample has the window position subtracted in
/// `overlay_cursor_logical`, and the Slint fallback is
/// window-relative by construction), so a window that is NOT at
/// the engine origin — primary display offset right of / below a
/// secondary on Linux X11, or a failed origin pin — must shift
/// the rect by its own position or the capture lands one monitor
/// off.
pub fn overlay_rect_at(
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    scale_factor: f32,
    physical: bool,
    origin: (i32, i32),
) -> Rect {
    Rect::new(
        overlay_logical_to_engine(x, scale_factor, physical).saturating_add(origin.0),
        overlay_logical_to_engine(y, scale_factor, physical).saturating_add(origin.1),
        overlay_logical_to_engine(x + w, scale_factor, physical).saturating_add(origin.0),
        overlay_logical_to_engine(y + h, scale_factor, physical).saturating_add(origin.1),
    )
}

/// Overlay window top-left (`Window::position`, physical px) in
/// engine coords — the `origin` for [`overlay_rect_at`].
/// Physical-px hosts share the unit; logical hosts (macOS points,
/// Wayland portal) convert back by the scale factor.
fn overlay_window_origin_engine(
    pos: slint::PhysicalPosition,
    scale_factor: f32,
    physical: bool,
) -> (i32, i32) {
    if physical {
        (pos.x, pos.y)
    } else {
        let sf = scale_factor.max(f32::EPSILON);
        (
            (pos.x as f32 / sf).round() as i32,
            (pos.y as f32 / sf).round() as i32,
        )
    }
}

/// `SelectorUtils.CaptureImage`: overlay rect -> cursor-parked capture ->
/// BMP bytes for `ImageBytes`. `None` mirrors the specified null bitmap — empty
/// selection (width/height <= 0) or a failed capture.
pub fn capture_image_bytes(host: &dyn PlatformHost, region: Rect) -> Option<Vec<u8>> {
    if region.width() <= 0 || region.height() <= 0 {
        return None;
    }
    let cap = screen_match::capture_with_cursor_park(region, host)?;
    capture_to_bmp_bytes(&cap)
}

/// RGB24 capture -> canonical BMP file bytes (the `ImageBytes` payload;
/// `to_line` re-encodes via `get_bitmap_as_base64` regardless).
pub fn capture_to_bmp_bytes(cap: &ScreenCaptureRgb24) -> Option<Vec<u8>> {
    if cap.width <= 0 || cap.height <= 0 {
        return None;
    }
    let rgb = image::RgbImage::from_raw(cap.width as u32, cap.height as u32, cap.rgb24.clone())?;
    let mut buf = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(rgb)
        .write_to(&mut buf, image::ImageFormat::Bmp)
        .ok()?;
    Some(buf.into_inner())
}

/// `SelectorUtils.BytesToBitmap` for the picImage preview: decode the
/// stored bytes to RGB24 and wrap them in a Slint RGB8 image.
pub fn preview_from_bytes(bytes: &[u8]) -> Option<slint::Image> {
    preview_from_rgb24(&screen_match::decode_to_rgb24(bytes)?)
}

/// Wrap packed RGB24 pixels in a Slint image for the `preview-image`
/// property. Returns `None` on degenerate/short buffers (the specified
/// `BytesToBitmap` catch -> null path).
pub fn preview_from_rgb24(img: &Rgb24Image) -> Option<slint::Image> {
    let (w, h) = (img.width, img.height);
    let needed = w.checked_mul(h)?.checked_mul(3)? as usize;
    if w <= 0 || h <= 0 || img.rgb24.len() < needed {
        return None;
    }
    let buf = slint::SharedPixelBuffer::<slint::Rgb8Pixel>::clone_from_slice(
        &img.rgb24[..needed],
        w as u32,
        h as u32,
    );
    Some(slint::Image::from_rgb8(buf))
}

// ---------------------------------------------------------------------------
// FIND PIXEL / IF PIXEL FOUND — identical layout, shared draft
// ---------------------------------------------------------------------------

/// The field set shared by `EditFindPixelForm` and `EditIfPixelFoundForm`
/// (same controls, only the command type differs).
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct PixelSearchDraft {
    /// `tbRGBColor.Text` — hex `"X6"`.
    pub rgb_text: String,
    /// `cbSearchIn` — search within foreground window only.
    pub search_in: bool,
    /// `cbRectangle` — search within a specified rectangle.
    pub search_rect: bool,
    /// `grpRect` NumericUpDown texts (Top/Left/Bottom/Right order).
    pub top_text: String,
    pub left_text: String,
    pub bottom_text: String,
    pub right_text: String,
    /// Rect stored on the command when the dialog loaded. Not a form
    /// field: the OK handlers inject it into the `from_form` draft
    /// (like `image_bytes` on the image drafts) so unparseable text
    /// left in the DISABLED rect group falls back to the stored edge
    /// instead of 0. `Rect::EMPTY` when unknown (fresh insert).
    pub stored_rect: Rect,
    /// Colour stored when the dialog loaded, injected like
    /// `stored_rect` so an out-of-range stored colour survives an
    /// untouched OK (see [`preserved_color`]). `None` when unknown.
    pub stored_color: Option<u32>,
}

impl PixelSearchDraft {
    fn load(color: u32, fg: bool, rect_flag: bool, rect: Rect) -> Self {
        Self {
            rgb_text: format_color_hex(color),
            search_in: fg,
            search_rect: rect_flag,
            top_text: rect.top.to_string(),
            left_text: rect.left.to_string(),
            bottom_text: rect.bottom.to_string(),
            right_text: rect.right.to_string(),
            stored_rect: rect,
            stored_color: Some(color),
        }
    }

    /// `EditFindPixelForm_Load`.
    pub fn load_find_pixel(cmd: &FindPixelCommand) -> Self {
        Self::load(
            cmd.color,
            cmd.foreground_window_only,
            cmd.search_in_rect,
            cmd.rectangle_to_search_in,
        )
    }

    /// `EditIfPixelFoundForm_Load`.
    pub fn load_if_pixel_found(cmd: &IfPixelFoundCommand) -> Self {
        Self::load(
            cmd.color,
            cmd.foreground_window_only,
            cmd.search_in_rect,
            cmd.rectangle_to_search_in,
        )
    }

    /// `SaveCommand` rect write — unconditional like the specified (the
    /// `RectangleToSearchIn` is written even when `cbRectangle` is off).
    /// File order is `T:L:B:R`; `Rect` stores edges. Invalid text
    /// rejects only while the rect fields are enabled
    /// (`search_rect`); disabled fields use the lenient read-back.
    pub fn rect(&self) -> Result<Rect, DialogReject> {
        self.rect_with_fallback(self.stored_rect)
    }

    /// [`Self::rect`] with an explicit stored-rect fallback for the
    /// disabled group — the live-command paths pass the command's
    /// current rect (the Mouse/MoveWnd keep-previous rule).
    fn rect_with_fallback(&self, fallback: Rect) -> Result<Rect, DialogReject> {
        // Preservation is per edge, like the similarity and
        // IF PIXEL COLOR X/Y fields: an untouched edge still holds
        // its stored value verbatim and keeps it exactly, even past
        // the coordinate bound — clamping it because a *sibling*
        // edge was edited silently rewrote a search area the loader
        // accepts and playback uses as stored. Edited edges go
        // through the validation below. The stored rect and the
        // live-command fallback are both consulted: a `from_form`
        // draft carries no stored rect, so the fallback is its
        // untouched source.
        let preserved = |text: &str, stored: i32, fallback: i32, field: &'static str| {
            for candidate in [stored, fallback] {
                if updown_text_value(text) == Some(candidate) {
                    return Ok(candidate);
                }
            }
            updown_value(text, -COORD_MAX, COORD_MAX, field)
        };
        if self.search_rect {
            let rect = Rect::new(
                preserved(
                    &self.left_text,
                    self.stored_rect.left,
                    fallback.left,
                    "Left",
                )?,
                preserved(&self.top_text, self.stored_rect.top, fallback.top, "Top")?,
                preserved(
                    &self.right_text,
                    self.stored_rect.right,
                    fallback.right,
                    "Right",
                )?,
                preserved(
                    &self.bottom_text,
                    self.stored_rect.bottom,
                    fallback.bottom,
                    "Bottom",
                )?,
            );
            // Playback scans Right/Bottom as the last pixel
            // (inclusive edges), so equal edges are a real single
            // column/row/pixel — only an inverted rectangle scans
            // no pixels and could never match. Reject that while
            // the group is enabled; unchecking it keeps the stored
            // edges writable through the lenient path below. A
            // stored inverted rect left exactly as loaded is exempt:
            // rejecting it trapped an OK that only toggled another
            // field, while any edge edit re-arms the gate.
            if (rect.right < rect.left || rect.bottom < rect.top)
                && rect != self.stored_rect
                && rect != fallback
            {
                return Err(DialogReject::Message(INVALID_RECT_MESSAGE));
            }
            Ok(rect)
        } else {
            let lenient = |text: &str, stored: i32, fallback: i32| {
                for candidate in [stored, fallback] {
                    if updown_text_value(text) == Some(candidate) {
                        return candidate;
                    }
                }
                updown_value_lenient(text, -COORD_MAX, COORD_MAX, fallback)
            };
            Ok(Rect::new(
                lenient(&self.left_text, self.stored_rect.left, fallback.left),
                lenient(&self.top_text, self.stored_rect.top, fallback.top),
                lenient(&self.right_text, self.stored_rect.right, fallback.right),
                lenient(&self.bottom_text, self.stored_rect.bottom, fallback.bottom),
            ))
        }
    }

    /// `btnCaptureRect_Click` — `SelectorUtils.CaptureRectangle` returns a
    /// `Rectangle` whose Bottom/Right are exclusive edges.
    pub fn apply_rect_capture(&mut self, rect: Rect) {
        // Empty selection = cancelled overlay: keep the fields the
        // user already had instead of zeroing them.
        if rect.width() <= 0 || rect.height() <= 0 {
            return;
        }
        self.top_text = rect.top.to_string();
        self.bottom_text = rect.bottom.to_string();
        self.left_text = rect.left.to_string();
        self.right_text = rect.right.to_string();
    }

    /// `SaveCommand` colour gate — empty OR unparseable hex is rejected
    /// with the verbatim MessageBox text (see module internal notes).
    pub fn color(&self) -> Result<u32, DialogReject> {
        preserved_color(&self.rgb_text, self.stored_color)
    }

    /// [`Self::color`] with the live command's colour as the stored
    /// fallback — the `btnTest`/`apply_to` paths read a `from_form`
    /// draft whose `stored_color` was never injected.
    fn color_with_fallback(&self, fallback: u32) -> Result<u32, DialogReject> {
        preserved_color(&self.rgb_text, self.stored_color.or(Some(fallback)))
    }

    /// `SaveCommand` for `FindPixelCommand`.
    pub fn apply_to_find_pixel(&self, cmd: &mut FindPixelCommand) -> Result<(), DialogReject> {
        // Parse everything before mutating — a rejected save leaves
        // the command untouched (PreventFormClose semantics).
        let color = self.color_with_fallback(cmd.color)?;
        let rect = self.rect_with_fallback(cmd.rectangle_to_search_in)?;
        cmd.color = color;
        cmd.foreground_window_only = self.search_in;
        cmd.search_in_rect = self.search_rect;
        cmd.rectangle_to_search_in = rect;
        Ok(())
    }

    /// `SaveCommand` for `IfPixelFoundCommand`.
    pub fn apply_to_if_pixel_found(
        &self,
        cmd: &mut IfPixelFoundCommand,
    ) -> Result<(), DialogReject> {
        let color = self.color_with_fallback(cmd.color)?;
        let rect = self.rect_with_fallback(cmd.rectangle_to_search_in)?;
        cmd.color = color;
        cmd.foreground_window_only = self.search_in;
        cmd.search_in_rect = self.search_rect;
        cmd.rectangle_to_search_in = rect;
        Ok(())
    }

    /// `SaveCommand` for `IfPixelFoundCommand` through the command
    /// mutex — the `btnTest` path mutates the LIVE command like the specified
    /// `BaseEditIfForm.btnTest_Click` -> `SaveCommand()` does (a
    /// rejected save leaves the stored values untouched). `WrongCommand`
    /// for anything but an IF PIXEL FOUND.
    pub fn apply_if_pixel_found(&self, cmd: &mut dyn MacroCommand) -> Result<(), DialogReject> {
        let (prev_rect, prev_color) = match cmd.edit_dialog_fields() {
            Some(EditDialogFields::IfPixelFound(f)) => (f.rectangle_to_search_in, f.color),
            _ => return Err(DialogReject::WrongCommand),
        };
        let color = self.color_with_fallback(prev_color)?;
        let rectangle_to_search_in = self.rect_with_fallback(prev_rect)?;
        cmd.apply_edit_dialog_fields(&EditDialogFields::IfPixelFound(IfPixelFoundDialogFields {
            color,
            foreground_window_only: self.search_in,
            search_in_rect: self.search_rect,
            rectangle_to_search_in,
        }));
        Ok(())
    }

    /// `btnTest_Click` for `EditIfPixelFoundForm` — `SaveCommand()`
    /// writes the draft onto the stored command, then
    /// `EvaluateCondition()` runs on the effective fields; a rejected
    /// save still evaluates the OLD stored values (the specified keeps the
    /// form open and `btnTest_Click` proceeds). `None` when the command
    /// isn't an IF PIXEL FOUND (or the mutex is poisoned). `form`
    /// receives the specified `Control.Focus()` of a rejected save. A panicking
    /// evaluation propagates to the caller's `catch_unwind`.
    pub fn test_if_pixel_found(
        &self,
        cmd: &SharedCommand,
        host: &dyn PlatformHost,
        hooks: &EditDialogHooks,
        form: &dyn FocusField,
    ) -> Option<bool> {
        let mut guard = lock_command(cmd)?;
        if let Err(reject) = self.apply_if_pixel_found(&mut *guard) {
            // `SaveCommand`'s `PreventFormClose = true` — the NEXT
            // close attempt is cancelled once (`OnClosing` quirk).
            arm_prevent_form_close(hooks);
            notify_reject_focus(form, hooks, &reject);
        }
        let EditDialogFields::IfPixelFound(f) = guard.edit_dialog_fields()? else {
            return None;
        };
        Some(
            IfPixelFoundCommand {
                color: f.color,
                foreground_window_only: f.foreground_window_only,
                search_in_rect: f.search_in_rect,
                rectangle_to_search_in: f.rectangle_to_search_in,
            }
            .eval_condition(host),
        )
    }

    /// Fresh command for `replace_command` (edit dialogs can't mutate the
    /// trait-object slot, so OK builds a replacement like the specified
    /// `edited != cmd` path).
    pub fn build_find_pixel(&self) -> Result<FindPixelCommand, DialogReject> {
        let mut cmd = FindPixelCommand {
            color: 0,
            foreground_window_only: false,
            search_in_rect: false,
            // Seed the stored rect so the disabled-group fallback in
            // `apply_to_find_pixel` keeps its edges (see `stored_rect`).
            rectangle_to_search_in: self.stored_rect,
        };
        self.apply_to_find_pixel(&mut cmd)?;
        Ok(cmd)
    }

    /// Fresh `IfPixelFoundCommand` — see [`Self::build_find_pixel`].
    pub fn build_if_pixel_found(&self) -> Result<IfPixelFoundCommand, DialogReject> {
        let mut cmd = IfPixelFoundCommand {
            color: 0,
            foreground_window_only: false,
            search_in_rect: false,
            rectangle_to_search_in: self.stored_rect,
        };
        self.apply_to_if_pixel_found(&mut cmd)?;
        Ok(cmd)
    }

    /// Wrap a built command for `AppState::replace_command`.
    pub fn build_find_pixel_shared(&self) -> Result<SharedCommand, DialogReject> {
        Ok(mcr::shared_command(self.build_find_pixel()?))
    }

    /// Wrap a built `IfPixelFoundCommand` — see
    /// [`Self::build_find_pixel_shared`].
    pub fn build_if_pixel_found_shared(&self) -> Result<SharedCommand, DialogReject> {
        Ok(mcr::shared_command(self.build_if_pixel_found()?))
    }

    // -- .slint form mapping -------------------------------------------------

    /// Read the live `EditFindPixelForm` fields.
    pub fn from_find_pixel_form(form: &EditFindPixelForm) -> Self {
        Self {
            rgb_text: form.get_rgb_text().to_string(),
            search_in: form.get_search_in(),
            search_rect: form.get_search_rect(),
            top_text: form.get_top_text().to_string(),
            left_text: form.get_left_text().to_string(),
            bottom_text: form.get_bottom_text().to_string(),
            right_text: form.get_right_text().to_string(),
            stored_rect: Rect::EMPTY, // injected by the OK handler
            stored_color: None,       // injected by the OK handler
        }
    }

    /// Push the draft into `EditFindPixelForm` (`EditFindPixelForm_Load`).
    pub fn apply_to_find_pixel_form(&self, form: &EditFindPixelForm) {
        form.set_rgb_text(self.rgb_text.as_str().into());
        form.set_search_in(self.search_in);
        form.set_search_rect(self.search_rect);
        form.set_top_text(self.top_text.as_str().into());
        form.set_left_text(self.left_text.as_str().into());
        form.set_bottom_text(self.bottom_text.as_str().into());
        form.set_right_text(self.right_text.as_str().into());
        self.sync_find_pixel_swatch(form);
    }

    /// `picColor.BackColor` — set unconditionally on load like the specified.
    pub fn sync_find_pixel_swatch(&self, form: &EditFindPixelForm) {
        if let Ok(color) = self.color() {
            form.set_swatch_color(swatch_color(color));
        }
    }

    /// Live-edit swatch sync (`tbRGBColor_TextChanged` equivalent) —
    /// wired to the form's `rgb-text-changed` callback (typed edits and
    /// programmatic `set_rgb_text` alike).
    pub fn sync_find_pixel_swatch_text(form: &EditFindPixelForm) {
        let text = form.get_rgb_text().to_string();
        if let Some(color) = rgb_swatch(&text) {
            form.set_swatch_color(color);
        }
    }

    /// Read the live `EditIfPixelFoundForm` fields.
    pub fn from_if_pixel_found_form(form: &EditIfPixelFoundForm) -> Self {
        Self {
            rgb_text: form.get_rgb_text().to_string(),
            search_in: form.get_search_in(),
            search_rect: form.get_search_rect(),
            top_text: form.get_top_text().to_string(),
            left_text: form.get_left_text().to_string(),
            bottom_text: form.get_bottom_text().to_string(),
            right_text: form.get_right_text().to_string(),
            stored_rect: Rect::EMPTY, // injected by the OK handler
            stored_color: None,       // injected by the OK handler
        }
    }

    /// Push the draft into `EditIfPixelFoundForm`
    /// (`EditIfPixelFoundForm_Load`).
    pub fn apply_to_if_pixel_found_form(&self, form: &EditIfPixelFoundForm) {
        form.set_rgb_text(self.rgb_text.as_str().into());
        form.set_search_in(self.search_in);
        form.set_search_rect(self.search_rect);
        form.set_top_text(self.top_text.as_str().into());
        form.set_left_text(self.left_text.as_str().into());
        form.set_bottom_text(self.bottom_text.as_str().into());
        form.set_right_text(self.right_text.as_str().into());
        if let Ok(color) = self.color() {
            form.set_swatch_color(swatch_color(color));
        }
    }

    /// `tbRGBColor_TextChanged` equivalent for the IF form.
    pub fn sync_if_pixel_found_swatch_text(form: &EditIfPixelFoundForm) {
        let text = form.get_rgb_text().to_string();
        if let Some(color) = rgb_swatch(&text) {
            form.set_swatch_color(color);
        }
    }

    /// `F2` KeyUp for both forms: writes ONLY the colour (unlike
    /// `EditIfPixelForm` which also writes X/Y).
    pub fn apply_f2_pick(&mut self, pick: CursorPixel) {
        self.rgb_text = format_color_hex(pick.color);
    }
}

/// Decimal colour field as the engine's unsigned parse reads it:
/// surrounding whitespace and a sign are allowed, and "-0" (any run
/// of zeros) is 0 — only a nonzero negative is out of range. The
/// plain `u32` parse rejected "-0", so a line the engine accepted
/// could not be reopened in the dialog.
fn parse_decimal_color_field(text: &str) -> Option<u32> {
    let t = text.trim();
    if let Some(rest) = t.strip_prefix('-') {
        if !rest.is_empty() && rest.bytes().all(|b| b == b'0') {
            return Some(0);
        }
        return None;
    }
    t.parse::<u32>().ok()
}

/// `FIND PIXEL : <color> : <fg> : <rect> : <T> : <L> : <B> : <R>` and
/// `IF PIXEL FOUND : ...` share the field layout — colour is DECIMAL on
/// disk (the dialog shows hex). `None` on a malformed line.
pub fn pixel_search_draft_from_line(line: &str) -> Option<PixelSearchDraft> {
    let f: Vec<&str> = line.split(" : ").collect();
    if f.len() < 4 || (f[0] != "FIND PIXEL" && f[0] != "IF PIXEL FOUND") {
        return None;
    }
    let color = parse_decimal_color_field(f[1])?;
    let rect = if f.len() > 4 {
        // File order T:L:B:R at fields 4..=7 -> Rect edges.
        Rect::new(
            f.get(5).and_then(|s| s.parse().ok()).unwrap_or(0),
            f.get(4).and_then(|s| s.parse().ok()).unwrap_or(0),
            f.get(7).and_then(|s| s.parse().ok()).unwrap_or(0),
            f.get(6).and_then(|s| s.parse().ok()).unwrap_or(0),
        )
    } else {
        Rect::EMPTY
    };
    Some(PixelSearchDraft::load(
        color,
        f.get(2) == Some(&"1"),
        f.get(3) == Some(&"1"),
        rect,
    ))
}

// ---------------------------------------------------------------------------
// IF PIXEL COLOR EQUALS
// ---------------------------------------------------------------------------

/// `EditIfPixelForm` fields.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct IfPixelColorDraft {
    /// `tbX.Text` / `tbY.Text` — may be negative for relative coords.
    pub x_text: String,
    pub y_text: String,
    /// `tbRGBColor.Text` — hex `"X6"`.
    pub rgb_text: String,
    /// `cbRelativeCoords` — serializes as `R`-prefixed coords.
    pub relative_coords: bool,
    /// `cbNOTEquals`.
    pub not_equals: bool,
    /// `(x, y, color)` stored when the dialog loaded, injected into
    /// the `from_form` draft by the OK handler so out-of-range
    /// stored values survive an untouched OK (see
    /// [`preserved_updown`] / [`preserved_color`]). `None` when
    /// unknown (fresh insert).
    pub stored: Option<(i32, i32, u32)>,
}

impl IfPixelColorDraft {
    /// `EditIfPixelForm_Load`.
    pub fn load(cmd: &IfPixelColorCommand) -> Self {
        Self {
            x_text: cmd.x.to_string(),
            y_text: cmd.y.to_string(),
            rgb_text: format_color_hex(cmd.color),
            relative_coords: cmd.relative_coordinates,
            not_equals: cmd.not_equals,
            stored: Some((cmd.x, cmd.y, cmd.color)),
        }
    }

    /// The `EditDialogFields::IfPixelColor` payload — shared by
    /// [`Self::apply_to`] (concrete OK-path build) and [`Self::apply`]
    /// (trait-object `btnTest` path). Colour gate first like the specified
    /// (`X`/`Y`/flags are only written when the colour parses).
    fn dialog_fields(
        &self,
        stored: Option<(i32, i32, u32)>,
    ) -> Result<IfPixelColorDialogFields, DialogReject> {
        // Colour gate first like the specified.
        let color = preserved_color(&self.rgb_text, stored.map(|s| s.2))?;
        Ok(IfPixelColorDialogFields {
            relative_coordinates: self.relative_coords,
            x: preserved_updown(
                &self.x_text,
                -PIXEL_XY_MAX,
                PIXEL_XY_MAX,
                "X",
                stored.map(|s| s.0),
            )?,
            y: preserved_updown(
                &self.y_text,
                -PIXEL_XY_MAX,
                PIXEL_XY_MAX,
                "Y",
                stored.map(|s| s.1),
            )?,
            color,
            not_equals: self.not_equals,
        })
    }

    /// `SaveCommand` — colour gate first like the specified (X/Y/flags are only
    /// written when the colour parses).
    pub fn apply_to(&self, cmd: &mut IfPixelColorCommand) -> Result<(), DialogReject> {
        let f = self.dialog_fields(self.stored.or(Some((cmd.x, cmd.y, cmd.color))))?;
        cmd.color = f.color;
        cmd.x = f.x;
        cmd.y = f.y;
        cmd.relative_coordinates = f.relative_coordinates;
        cmd.not_equals = f.not_equals;
        Ok(())
    }

    /// `SaveCommand` through the command mutex — the `btnTest` path
    /// mutates the LIVE command like the specified
    /// `BaseEditIfForm.btnTest_Click` -> `SaveCommand()` does (a
    /// rejected save leaves the stored values untouched).
    /// `WrongCommand` for anything but an IF PIXEL COLOR EQUALS.
    pub fn apply(&self, cmd: &mut dyn MacroCommand) -> Result<(), DialogReject> {
        let prev = match cmd.edit_dialog_fields() {
            Some(EditDialogFields::IfPixelColor(f)) => f,
            _ => return Err(DialogReject::WrongCommand),
        };
        let f = self.dialog_fields(self.stored.or(Some((prev.x, prev.y, prev.color))))?;
        cmd.apply_edit_dialog_fields(&EditDialogFields::IfPixelColor(f));
        Ok(())
    }

    /// Fresh command for `replace_command`.
    pub fn build(&self) -> Result<IfPixelColorCommand, DialogReject> {
        let mut cmd = IfPixelColorCommand {
            relative_coordinates: false,
            x: 0,
            y: 0,
            color: 0,
            not_equals: false,
        };
        self.apply_to(&mut cmd)?;
        Ok(cmd)
    }

    /// `btnTest_Click` — `SaveCommand()` writes the draft onto the
    /// stored command, then `EvaluateCondition()` runs on the effective
    /// fields; a rejected save still evaluates the OLD stored values
    /// (the specified keeps the form open and `btnTest_Click` proceeds).
    /// `None` when the command isn't an IF PIXEL COLOR EQUALS (or the
    /// mutex is poisoned). `form` receives the specified `Control.Focus()` of a
    /// rejected save. A panicking evaluation propagates to the caller's
    /// `catch_unwind`.
    pub fn test(
        &self,
        cmd: &SharedCommand,
        host: &dyn PlatformHost,
        hooks: &EditDialogHooks,
        form: &dyn FocusField,
    ) -> Option<bool> {
        let mut guard = lock_command(cmd)?;
        if let Err(reject) = self.apply(&mut *guard) {
            // `SaveCommand`'s `PreventFormClose = true` — the NEXT
            // close attempt is cancelled once (`OnClosing` quirk).
            arm_prevent_form_close(hooks);
            notify_reject_focus(form, hooks, &reject);
        }
        let EditDialogFields::IfPixelColor(f) = guard.edit_dialog_fields()? else {
            return None;
        };
        Some(
            IfPixelColorCommand {
                relative_coordinates: f.relative_coordinates,
                x: f.x,
                y: f.y,
                color: f.color,
                not_equals: f.not_equals,
            }
            .eval_condition(host),
        )
    }

    /// `btnCaptureColor_Click` for this form: the picker returns X, Y AND
    /// the colour — all three are written back.
    pub fn apply_color_pick(&mut self, pick: CursorPixel) {
        self.x_text = pick.x.to_string();
        self.y_text = pick.y.to_string();
        self.rgb_text = format_color_hex(pick.color);
    }

    // -- .slint form mapping -------------------------------------------------

    /// Read the live `EditIfPixelForm` fields.
    pub fn from_form(form: &EditIfPixelForm) -> Self {
        Self {
            x_text: form.get_x_text().to_string(),
            y_text: form.get_y_text().to_string(),
            rgb_text: form.get_rgb_text().to_string(),
            relative_coords: form.get_relative_coords(),
            not_equals: form.get_not_equals(),
            stored: None, // injected by the OK handler
        }
    }

    /// Push the draft into `EditIfPixelForm` (`EditIfPixelForm_Load`).
    pub fn apply_to_form(&self, form: &EditIfPixelForm) {
        form.set_x_text(self.x_text.as_str().into());
        form.set_y_text(self.y_text.as_str().into());
        form.set_rgb_text(self.rgb_text.as_str().into());
        form.set_relative_coords(self.relative_coords);
        form.set_not_equals(self.not_equals);
        // Load-time swatch sync is unconditional, like the FIND PIXEL /
        // IF PIXEL FOUND forms: a stored colour above 0xFFFFFF (kept
        // verbatim by `preserved_color` on OK) shows its RGB bytes
        // instead of leaving the form's white default, which read as
        // a white condition the command does not hold. The hex text
        // beside it still shows the full stored value.
        if let Ok(color) = preserved_color(&self.rgb_text, self.stored.map(|s| s.2)) {
            form.set_swatch_color(swatch_color(color));
        }
    }

    /// `tbRGBColor_TextChanged` equivalent.
    pub fn sync_swatch_text(form: &EditIfPixelForm) {
        let text = form.get_rgb_text().to_string();
        if let Some(color) = rgb_swatch(&text) {
            form.set_swatch_color(color);
        }
    }

    /// `F2` KeyUp: writes X, Y AND the colour (`EditIfPixelForm_KeyUp`).
    pub fn apply_f2_pick(&mut self, pick: CursorPixel) {
        self.apply_color_pick(pick);
    }
}

/// `IF PIXEL COLOR EQUALS : <xs> : <ys> : <color> : <notEquals>` —
/// coordinates carry an `R` prefix when relative; colour is DECIMAL.
pub fn if_pixel_color_draft_from_line(line: &str) -> Option<IfPixelColorDraft> {
    let f: Vec<&str> = line.split(" : ").collect();
    if f.len() < 4 || f[0] != "IF PIXEL COLOR EQUALS" {
        return None;
    }
    let parse_coord = |s: &str| -> Option<(i32, bool)> {
        if let Some(rest) = s.strip_prefix('R') {
            Some((rest.parse().ok()?, true))
        } else {
            Some((s.parse().ok()?, false))
        }
    };
    let (x, xr) = parse_coord(f[1])?;
    let (y, yr) = parse_coord(f[2])?;
    let color = parse_decimal_color_field(f[3])?;
    Some(IfPixelColorDraft {
        x_text: x.to_string(),
        y_text: y.to_string(),
        rgb_text: format_color_hex(color),
        // The engine stores one flag; the parser sets it when EITHER
        // coordinate had the `R` prefix.
        relative_coords: xr || yr,
        not_equals: f.get(4) == Some(&"1"),
        stored: Some((x, y, color)),
    })
}

// ---------------------------------------------------------------------------
// FIND IMAGE / IF IMAGE — shared image fields
// ---------------------------------------------------------------------------

/// The `L;T;W;H` region NumericUpDowns shared by both image forms.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct ImageRegionFields {
    pub left_text: String,
    pub top_text: String,
    pub width_text: String,
    pub height_text: String,
    /// Region stored when the dialog loaded, injected into the
    /// `from_form` draft by the OK handler so untouched fields
    /// outside the field ranges (or with a non-positive size)
    /// survive OK instead of clamping/rejecting, even when a
    /// sibling field was edited. `None` for whole-screen/fresh
    /// insert.
    pub stored_rect: Option<Rect>,
}

impl ImageRegionFields {
    /// Load from `search_region` edges (`L;T;W;H` on disk).
    pub fn load(rect: Option<Rect>) -> Self {
        let r = rect.unwrap_or(Rect::EMPTY);
        Self {
            left_text: r.left.to_string(),
            top_text: r.top.to_string(),
            width_text: r.width().to_string(),
            height_text: r.height().to_string(),
            stored_rect: rect,
        }
    }

    /// `SaveCommand`: `new Rect(left, top, left + width, top + height)`.
    /// Only called while the region fields are enabled (specific-region
    /// mode), so invalid text rejects (E2).
    pub fn rect(&self) -> Result<Rect, DialogReject> {
        // Preservation is per field, like the similarity field: an
        // untouched field still holds its stored value verbatim
        // and keeps it exactly, even past the field ranges or with
        // a non-positive size playback already treats as its search
        // area — clamping/rejecting it because a *sibling* field
        // was edited silently rewrote (or trapped) a region the
        // loader accepts. Edited fields validate below.
        let stored = self.stored_rect;
        let left = preserved_updown(
            &self.left_text,
            -COORD_MAX,
            COORD_MAX,
            "Left",
            stored.map(|r| r.left),
        )?;
        let top = preserved_updown(
            &self.top_text,
            -COORD_MAX,
            COORD_MAX,
            "Top",
            stored.map(|r| r.top),
        )?;
        let w = preserved_updown(
            &self.width_text,
            0,
            COORD_MAX,
            "Width",
            stored.map(|r| r.width()),
        )?;
        let h = preserved_updown(
            &self.height_text,
            0,
            COORD_MAX,
            "Height",
            stored.map(|r| r.height()),
        )?;
        // Zero width/height (the fresh-insert region default) is an
        // empty search area that can never contain the image; the
        // move-window dialog gates its size the same way. Only
        // reached in specific-region mode, so switching back to
        // whole-screen/foreground remains the escape hatch. A
        // stored zero size left untouched is exempt (it is already
        // the command's search area); editing that field to zero
        // still rejects.
        let untouched_w =
            stored.is_some_and(|r| updown_text_value(&self.width_text) == Some(r.width()));
        let untouched_h =
            stored.is_some_and(|r| updown_text_value(&self.height_text) == Some(r.height()));
        if (w == 0 && !untouched_w) || (h == 0 && !untouched_h) {
            return Err(DialogReject::Message(INVALID_REGION_SIZE_MESSAGE));
        }
        // `wrapping_add` matches the loader's `L;T;W;H` edge math:
        // a preserved extreme left/top plus an edited size wraps
        // instead of overflowing.
        Ok(Rect::new(
            left,
            top,
            left.wrapping_add(w),
            top.wrapping_add(h),
        ))
    }

    /// `btnCaptureRect_Click` — writes Top/Left/Width/Height.
    pub fn apply_capture(&mut self, rect: Rect) {
        // Empty selection = cancelled overlay: keep prior fields.
        if rect.width() <= 0 || rect.height() <= 0 {
            return;
        }
        self.top_text = rect.top.to_string();
        self.left_text = rect.left.to_string();
        self.width_text = rect.width().to_string();
        self.height_text = rect.height().to_string();
    }

    /// Parse a `L;T;W;H` region field (empty -> `None`).
    pub fn from_region_field(text: &str) -> Option<Rect> {
        if text.is_empty() {
            return None;
        }
        let p: Vec<&str> = text.split(';').collect();
        if p.len() != 4 {
            return None;
        }
        let (l, t, w, h): (i32, i32, i32, i32) = (
            p[0].parse().ok()?,
            p[1].parse().ok()?,
            p[2].parse().ok()?,
            p[3].parse().ok()?,
        );
        // `new Rectangle(l, t, l + w, t + h)` — unchecked int math;
        // `wrapping_add` keeps hostile `L;T;W;H` text from panicking.
        Some(Rect::new(l, t, l.wrapping_add(w), t.wrapping_add(h)))
    }

    /// `L;T;W;H` serialization for `to_line`-style fields.
    pub fn to_region_field(rect: Option<Rect>) -> String {
        rect.map(|r| format!("{};{};{};{}", r.left, r.top, r.width(), r.height()))
            .unwrap_or_default()
    }
}

/// `SelectorUtils.BytesToBitmap` gate shared by both image `SaveCommand`s:
/// the specified checks `picImage.Image == null`, which is null when `ImageBytes`
/// is missing OR undecodable.
pub fn image_bytes_usable(bytes: &Option<Vec<u8>>) -> bool {
    bytes
        .as_deref()
        .is_some_and(|b| screen_match::decode_to_rgb24(b).is_some())
}

/// `EditFindImageForm` fields. `region_index`: 0 whole screen,
/// 1 foreground window, 2 specific region.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct FindImageDraft {
    /// `_selectedBitmap` encoded as BMP bytes (`ImageBytes`).
    pub image_bytes: Option<Vec<u8>>,
    /// `numSimilarity.Text`.
    pub similarity_text: String,
    /// Similarity stored when the dialog loaded, injected like
    /// `image_bytes` so an out-of-range value survives an untouched
    /// OK (see [`preserved_updown`]). `None` when unknown.
    pub stored_similarity: Option<i32>,
    pub region_index: i32,
    pub region: ImageRegionFields,
}

impl FindImageDraft {
    /// `EditFindImageForm_Load`. Undecodable stored bytes map to
    /// `_selectedBitmap = null` like `BytesToBitmap`'s catch.
    pub fn load(cmd: &FindImageCommand) -> Self {
        let image_bytes = cmd
            .image_bytes
            .clone()
            .filter(|b| screen_match::decode_to_rgb24(b).is_some());
        let region_index = if cmd.foreground_window_only {
            1
        } else if cmd.search_region.is_some() {
            2
        } else {
            0
        };
        Self {
            image_bytes,
            similarity_text: cmd.similarity.to_string(),
            stored_similarity: Some(cmd.similarity),
            region_index,
            region: ImageRegionFields::load(cmd.search_region),
        }
    }

    /// `SaveCommand` — "No image specified" gate first like the specified.
    pub fn apply_to(&self, cmd: &mut FindImageCommand) -> Result<(), DialogReject> {
        if !image_bytes_usable(&self.image_bytes) {
            return Err(DialogReject::MessageFocused {
                text: NO_IMAGE_MESSAGE,
                focus: "capture",
            });
        }
        // Parse before mutating — rejected save leaves cmd untouched.
        let similarity = preserved_updown_zero_is_value(
            &self.similarity_text,
            SIMILARITY_MAX,
            "Similarity",
            self.stored_similarity.or(Some(cmd.similarity)),
        )?;
        // A `from_form` draft never injected carries no stored
        // region; the live command's is the untouched fallback.
        let mut region = self.region.clone();
        if region.stored_rect.is_none() {
            region.stored_rect = cmd.search_region;
        }
        let search_region = if self.region_index == 2 {
            Some(region.rect()?)
        } else if self.region_index == 1 {
            // Foreground mode wins at playback, but a stored region
            // can coexist with it in the file. The radio group cannot
            // show both, yet the region fields still carry the stored
            // values — keep a usable one instead of silently deleting
            // it on an untouched OK (reloading stays in foreground
            // mode, so this round-trips). Unusable disabled-field text
            // (fresh insert zeroes, garbage) drops to `None` rather
            // than wedging OK. Whole-screen mode cannot keep one:
            // a stored region is what selects specific-region mode
            // on reload, so keeping it would flip the mode.
            region.rect().ok()
        } else {
            None
        };
        cmd.image_bytes = self.image_bytes.clone();
        cmd.similarity = similarity;
        cmd.foreground_window_only = self.region_index == 1;
        cmd.search_region = search_region;
        Ok(())
    }

    /// Fresh command for `replace_command`.
    pub fn build(&self) -> Result<FindImageCommand, DialogReject> {
        let mut cmd = FindImageCommand::default();
        self.apply_to(&mut cmd)?;
        Ok(cmd)
    }

    /// `btnCapture_Click` / `btnCaptureRect_Click` write-back helpers.
    pub fn apply_image_capture(&mut self, bytes: Option<Vec<u8>>) {
        // `None` = cancelled overlay or failed capture: keep the
        // image already in the dialog instead of wiping it (OK then
        // rejected with "No image specified" and the needle was lost).
        if bytes.is_some() {
            self.image_bytes = bytes;
        }
    }

    // -- .slint form mapping -------------------------------------------------

    /// Read the live `EditFindImageForm` fields.
    pub fn from_form(form: &EditFindImageForm) -> Self {
        Self {
            image_bytes: None, // bytes live outside the form; see apply_to_form
            similarity_text: form.get_similarity_text().to_string(),
            stored_similarity: None, // injected by the OK handler
            region_index: form.get_region_index(),
            region: ImageRegionFields {
                left_text: form.get_left_text().to_string(),
                top_text: form.get_top_text().to_string(),
                width_text: form.get_width_text().to_string(),
                height_text: form.get_height_text().to_string(),
                stored_rect: None, // injected by the OK handler
            },
        }
    }

    /// Push the draft into `EditFindImageForm` (`EditFindImageForm_Load`)
    /// including the picImage preview.
    pub fn apply_to_form(&self, form: &EditFindImageForm) {
        form.set_similarity_text(self.similarity_text.as_str().into());
        form.set_region_index(self.region_index);
        form.set_left_text(self.region.left_text.as_str().into());
        form.set_top_text(self.region.top_text.as_str().into());
        form.set_width_text(self.region.width_text.as_str().into());
        form.set_height_text(self.region.height_text.as_str().into());
        self.sync_preview(form);
    }

    /// picImage preview — `BytesToBitmap` equivalent.
    pub fn sync_preview(&self, form: &EditFindImageForm) {
        match self.image_bytes.as_deref().and_then(preview_from_bytes) {
            Some(img) => {
                form.set_preview_image(img);
                form.set_has_preview(true);
            }
            None => form.set_has_preview(false),
        }
    }

    /// After a capture the shell updates `image_bytes` on the draft and
    /// calls this to refresh the preview (like `picImage.Image = ...`).
    pub fn apply_capture_to_form(&self, form: &EditFindImageForm, bytes: Option<Vec<u8>>) {
        // Failed/cancelled capture keeps the existing preview.
        if bytes.is_none() {
            return;
        }
        let mut draft = self.clone();
        draft.image_bytes = bytes;
        draft.sync_preview(form);
    }
}

/// `FIND IMAGE : <b64> : <fg> : <similarity> : <L;T;W;H region>`.
pub fn find_image_draft_from_line(line: &str) -> Option<FindImageDraft> {
    let f: Vec<&str> = line.split(" : ").collect();
    if f.len() < 4 || f[0] != "FIND IMAGE" {
        return None;
    }
    let cmd = FindImageCommand::from_base64(f[1]);
    let foreground = f.get(2) == Some(&"1");
    let search_region = f
        .get(4)
        .and_then(|s| ImageRegionFields::from_region_field(s));
    let region_index = if foreground {
        1
    } else if search_region.is_some() {
        2
    } else {
        0
    };
    let similarity = f.get(3).and_then(|s| s.parse::<i32>().ok()).unwrap_or(0);
    Some(FindImageDraft {
        image_bytes: cmd.image_bytes,
        similarity_text: similarity.to_string(),
        stored_similarity: Some(similarity),
        region_index,
        region: ImageRegionFields::load(search_region),
    })
}

/// `EditIfImageForm` fields. `region_index`: 0 whole screen,
/// 1 specific region (this form has NO foreground-window radio).
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct IfImageDraft {
    pub image_bytes: Option<Vec<u8>>,
    pub similarity_text: String,
    /// Similarity stored when the dialog loaded — see
    /// [`FindImageDraft::stored_similarity`].
    pub stored_similarity: Option<i32>,
    /// `cbPositionMouseOnImg`.
    pub position_mouse: bool,
    /// `cbNOTFound`.
    pub not_found: bool,
    pub region_index: i32,
    pub region: ImageRegionFields,
}

impl IfImageDraft {
    /// `EditIfImageForm_Load`.
    pub fn load(cmd: &IfImageCommand) -> Self {
        let image_bytes = cmd
            .image_bytes
            .clone()
            .filter(|b| screen_match::decode_to_rgb24(b).is_some());
        Self {
            image_bytes,
            similarity_text: cmd.similarity.to_string(),
            stored_similarity: Some(cmd.similarity),
            position_mouse: cmd.position_mouse_to_img,
            not_found: cmd.not_found,
            region_index: if cmd.search_region.is_some() { 1 } else { 0 },
            region: ImageRegionFields::load(cmd.search_region),
        }
    }

    /// The `EditDialogFields::IfImage` payload — shared by
    /// [`Self::apply_to`] (concrete OK-path build) and [`Self::apply`]
    /// (trait-object `btnTest` path). "No image specified" gate first
    /// like the specified.
    fn dialog_fields(
        &self,
        stored_similarity: Option<i32>,
    ) -> Result<IfImageDialogFields, DialogReject> {
        if !image_bytes_usable(&self.image_bytes) {
            return Err(DialogReject::MessageFocused {
                text: NO_IMAGE_MESSAGE,
                focus: "capture",
            });
        }
        Ok(IfImageDialogFields {
            image_bytes: self.image_bytes.clone(),
            position_mouse_to_img: self.position_mouse,
            similarity: preserved_updown_zero_is_value(
                &self.similarity_text,
                SIMILARITY_MAX,
                "Similarity",
                stored_similarity,
            )?,
            not_found: self.not_found,
            search_region: if self.region_index == 1 {
                Some(self.region.rect()?)
            } else {
                None
            },
        })
    }

    /// `SaveCommand` — "No image specified" gate first like the specified.
    pub fn apply_to(&self, cmd: &mut IfImageCommand) -> Result<(), DialogReject> {
        let mut draft = self.clone();
        if draft.region.stored_rect.is_none() {
            draft.region.stored_rect = cmd.search_region;
        }
        let f = draft.dialog_fields(self.stored_similarity.or(Some(cmd.similarity)))?;
        cmd.image_bytes = f.image_bytes;
        cmd.position_mouse_to_img = f.position_mouse_to_img;
        cmd.similarity = f.similarity;
        cmd.not_found = f.not_found;
        cmd.search_region = f.search_region;
        Ok(())
    }

    /// `SaveCommand` through the command mutex — the `btnTest` path
    /// mutates the LIVE command like the specified
    /// `BaseEditIfForm.btnTest_Click` -> `SaveCommand()` does (a
    /// rejected save leaves the stored values untouched).
    /// `WrongCommand` for anything but an IF IMAGE.
    pub fn apply(&self, cmd: &mut dyn MacroCommand) -> Result<(), DialogReject> {
        let prev = match cmd.edit_dialog_fields() {
            Some(EditDialogFields::IfImage(f)) => f,
            _ => return Err(DialogReject::WrongCommand),
        };
        // The live command also carries the stored region for the
        // `btnTest` path, whose `from_form` draft was never injected.
        let mut draft = self.clone();
        if draft.region.stored_rect.is_none() {
            draft.region.stored_rect = prev.search_region;
        }
        let f = draft.dialog_fields(self.stored_similarity.or(Some(prev.similarity)))?;
        cmd.apply_edit_dialog_fields(&EditDialogFields::IfImage(f));
        Ok(())
    }

    /// Fresh command for `replace_command`.
    pub fn build(&self) -> Result<IfImageCommand, DialogReject> {
        let mut cmd = IfImageCommand {
            image_bytes: None,
            position_mouse_to_img: false,
            similarity: 0,
            not_found: false,
            search_region: None,
        };
        self.apply_to(&mut cmd)?;
        Ok(cmd)
    }

    /// `btnTest_Click` — see [`IfPixelColorDraft::test`].
    pub fn test(
        &self,
        cmd: &SharedCommand,
        host: &dyn PlatformHost,
        hooks: &EditDialogHooks,
        form: &dyn FocusField,
    ) -> Option<bool> {
        let mut guard = lock_command(cmd)?;
        if let Err(reject) = self.apply(&mut *guard) {
            // `SaveCommand`'s `PreventFormClose = true` — the NEXT
            // close attempt is cancelled once (`OnClosing` quirk).
            arm_prevent_form_close(hooks);
            notify_reject_focus(form, hooks, &reject);
        }
        let EditDialogFields::IfImage(f) = guard.edit_dialog_fields()? else {
            return None;
        };
        Some(
            IfImageCommand {
                image_bytes: f.image_bytes,
                position_mouse_to_img: f.position_mouse_to_img,
                similarity: f.similarity,
                not_found: f.not_found,
                search_region: f.search_region,
            }
            .eval_condition(host),
        )
    }

    /// `btnCapture_Click` / `btnCaptureRect_Click` write-back helpers.
    pub fn apply_image_capture(&mut self, bytes: Option<Vec<u8>>) {
        // `None` = cancelled overlay or failed capture: keep the
        // image already in the dialog instead of wiping it (OK then
        // rejected with "No image specified" and the needle was lost).
        if bytes.is_some() {
            self.image_bytes = bytes;
        }
    }

    // -- .slint form mapping -------------------------------------------------

    /// Read the live `EditIfImageForm` fields.
    pub fn from_form(form: &EditIfImageForm) -> Self {
        Self {
            image_bytes: None,
            similarity_text: form.get_similarity_text().to_string(),
            stored_similarity: None, // injected by the OK handler
            position_mouse: form.get_position_mouse(),
            not_found: form.get_not_found(),
            region_index: form.get_region_index(),
            region: ImageRegionFields {
                left_text: form.get_left_text().to_string(),
                top_text: form.get_top_text().to_string(),
                width_text: form.get_width_text().to_string(),
                height_text: form.get_height_text().to_string(),
                stored_rect: None, // injected by the OK handler
            },
        }
    }

    /// Push the draft into `EditIfImageForm` (`EditIfImageForm_Load`)
    /// including the picImage preview.
    pub fn apply_to_form(&self, form: &EditIfImageForm) {
        form.set_similarity_text(self.similarity_text.as_str().into());
        form.set_position_mouse(self.position_mouse);
        form.set_not_found(self.not_found);
        form.set_region_index(self.region_index);
        form.set_left_text(self.region.left_text.as_str().into());
        form.set_top_text(self.region.top_text.as_str().into());
        form.set_width_text(self.region.width_text.as_str().into());
        form.set_height_text(self.region.height_text.as_str().into());
        self.sync_preview(form);
    }

    /// picImage preview — `BytesToBitmap` equivalent.
    pub fn sync_preview(&self, form: &EditIfImageForm) {
        match self.image_bytes.as_deref().and_then(preview_from_bytes) {
            Some(img) => {
                form.set_preview_image(img);
                form.set_has_preview(true);
            }
            None => form.set_has_preview(false),
        }
    }

    /// After a capture the shell updates `image_bytes` on the draft and
    /// calls this to refresh the preview (like `picImage.Image = ...`).
    pub fn apply_capture_to_form(&self, form: &EditIfImageForm, bytes: Option<Vec<u8>>) {
        // Failed/cancelled capture keeps the existing preview.
        if bytes.is_none() {
            return;
        }
        let mut draft = self.clone();
        draft.image_bytes = bytes;
        draft.sync_preview(form);
    }
}

/// `IF IMAGE : <b64> : <posMouse> : <similarity> : <notFound> :
/// <L;T;W;H region>`.
pub fn if_image_draft_from_line(line: &str) -> Option<IfImageDraft> {
    let f: Vec<&str> = line.split(" : ").collect();
    if f.len() < 5 || f[0] != "IF IMAGE" {
        return None;
    }
    let cmd = IfImageCommand::from_base64(f[1]);
    let search_region = f
        .get(5)
        .and_then(|s| ImageRegionFields::from_region_field(s));
    let similarity = f.get(3).and_then(|s| s.parse::<i32>().ok()).unwrap_or(0);
    Some(IfImageDraft {
        image_bytes: cmd.image_bytes,
        similarity_text: similarity.to_string(),
        stored_similarity: Some(similarity),
        position_mouse: f.get(2) == Some(&"1"),
        not_found: f.get(4) == Some(&"1"),
        region_index: if search_region.is_some() { 1 } else { 0 },
        region: ImageRegionFields::load(search_region),
    })
}

// ---------------------------------------------------------------------------
// open_edit_* — instantiate + wire + show lifecycle
// ---------------------------------------------------------------------------
//
// Each returns `Ok(())` once the window is shown; completion is reported
// through `on_closed(DialogOutcome, Option<SharedCommand>)` exactly once.
// `Confirmed` carries the freshly built command — the OK path still
// replaces the slot via `AppState::replace_command` (the specified
// `edited != cmd` path). The three IF commands DO have
// `EditDialogFields` variants, but only so `btnTest`'s `SaveCommand()`
// can mutate the live command before `EvaluateCondition()` — see the
// draft `apply`/`test` methods. A command whose `to_line()` doesn't
// parse as the expected type reports `Cancelled` without showing (same
// contract as the other `open_edit_*`).
//
// Capture flows reuse the specified `SelectorUtils` shapes: `pick-color` opens
// `ColorPickerForm` (F2 latches the pick), `capture-rect`/`capture-image`
// open `ImageOverlayForm` (Escape reports `Rect::EMPTY`, the specified
// `SelectedRectangle` staying `(0,0,0,0)`).

/// Stored once-per-dialog close callback — see the `on_closed` contract
/// on [`open_dialog`]-style entry points below.
type ClosedHook = Option<Box<dyn FnOnce(DialogOutcome, Option<SharedCommand>)>>;

struct DialogSession {
    finished: bool,
    on_closed: ClosedHook,
    /// `BaseEditForm.PreventFormClose` — armed by a FAILED
    /// `SaveCommand` on the `btnTest` path (through
    /// [`EditDialogHooks::prevent_form_close`]); [`finish_dialog`]
    /// consumes it once: the NEXT close of any kind is cancelled.
    prevent_form_close: Rc<Cell<bool>>,
}

/// Whether this dialog already closed (OK/Cancel/native X). Every
/// callback that mutates app state must check this first: the forms
/// are modeless, so a queued second event can arrive after the first
/// close hid the window — `finish_dialog` alone only single-shots
/// the `on_closed` bookkeeping, which runs AFTER an OK handler has
/// already marked dirty (a queued OK after Cancel would dirty the
/// document for an edit the user just cancelled), after a Test
/// handler has written its draft onto the live command, and after a
/// capture handler has hidden the main window and opened a picker
/// for a dialog that no longer exists. The picker/overlay write-back
/// closures check it too, so a close queued while they are up cannot
/// capture or write back into the closed dialog. A
/// validation-rejected OK never finishes the session, so retries
/// stay live.
fn session_finished(session: &Rc<RefCell<DialogSession>>) -> bool {
    session.borrow().finished
}

/// Hide the window and report the outcome exactly once. Local copy of
/// the `dialogs_edit1`/`dialogs_edit4` helper, private to those modules.
/// Returns `false` when the specified `PreventFormClose` latch cancelled this
/// close attempt — the window stays open and nothing is reported.
fn finish_dialog<C: ComponentHandle>(
    weak: &slint::Weak<C>,
    session: &Rc<RefCell<DialogSession>>,
    outcome: DialogOutcome,
    replacement: Option<SharedCommand>,
) -> bool {
    // `OnClosing`: `e.Cancel = PreventFormClose; PreventFormClose =
    // false` — runs for EVERY close attempt (OK, Cancel, X alike).
    if session.borrow().prevent_form_close.replace(false) {
        return false;
    }
    let cb = {
        let mut s = session.borrow_mut();
        if s.finished {
            return true;
        }
        s.finished = true;
        s.on_closed.take()
    };
    // Same ordering rule as `dialogs_edit1::finish_dialog`: the close
    // callback (hotkey resume + pending-dialog heal) runs BEFORE
    // `hide()` so a `hide` panic can't latch `hotkeys_suspended`.
    if let Some(cb) = cb {
        cb(outcome, replacement);
    }
    if let Some(f) = weak.upgrade() {
        let _ = f.hide();
    }
    true
}

fn new_session(
    on_closed: impl FnOnce(DialogOutcome, Option<SharedCommand>) + 'static,
) -> Rc<RefCell<DialogSession>> {
    Rc::new(RefCell::new(DialogSession {
        finished: false,
        on_closed: Some(Box::new(on_closed)),
        prevent_form_close: Rc::new(Cell::new(false)),
    }))
}

/// `BaseEditForm.OnClosing`'s latch consumption for paths that don't
/// reach [`finish_dialog`] (a rejected OK still ran `OnClosing` in C#
/// and reset the flag). Returns the pre-consumption state.
fn take_prevent_close(session: &Rc<RefCell<DialogSession>>) -> bool {
    session.borrow().prevent_form_close.replace(false)
}

/// Wire the session's `PreventFormClose` cell into `hooks` so the
/// `btnTest` `SaveCommand` helpers can arm it — call once per opener
/// before the hooks are cloned into the callbacks.
fn hooks_with_prevent_close(
    mut hooks: EditDialogHooks,
    session: &Rc<RefCell<DialogSession>>,
) -> EditDialogHooks {
    hooks.prevent_form_close = Some(Rc::clone(&session.borrow().prevent_form_close));
    hooks
}

// `focus-field` forwarders — the batch-3 dialogs whose C#
// `SaveCommand` calls `Control.Focus()` on the offending field.
impl_focus_field!(
    EditFindPixelForm,
    EditFindImageForm,
    EditIfPixelForm,
    EditIfPixelFoundForm,
    EditIfImageForm
);

/// `MessageBox.Show` for the `SaveCommand` rejection paths — the
/// C# keeps the dialog open, so callers only notify.
fn notify_request(hooks: &EditDialogHooks, request: NotifyRequest) {
    if let Some(notify) = &hooks.notify {
        notify(request);
    }
}

/// `btnTest_Click` result box — the specified `MessageBox.Show(ok.ToString(),
/// "Testing the IF-command")` collapsed into the single-string notify.
fn notify_test_result(hooks: &EditDialogHooks, ok: bool) {
    notify_request(
        hooks,
        NotifyRequest::titled(if_test_result_text(ok), IF_TEST_TITLE),
    );
}

/// `btnTest_Click` outcome for the `Option<bool>` draft-test shape —
/// `None` is the catch-all arm (non-IF command / poisoned mutex):
/// "Error. Could not test the IF command."
fn notify_test_option(hooks: &EditDialogHooks, result: Option<bool>) {
    match result {
        Some(ok) => notify_test_result(hooks, ok),
        None => notify_request(hooks, NotifyRequest::plain(IF_TEST_ERROR_MESSAGE)),
    }
}

/// `btnTest_Click`'s catch-all: a panicking `EvaluateCondition` (bad
/// image bytes, host failure, the `GetFiles("")` throw) must surface as
/// "Error. Could not test the IF command." — not unwind through the
/// Slint callback and kill the app.
fn notify_test_eval<T>(
    hooks: &EditDialogHooks,
    eval: impl FnOnce() -> T,
    notify_ok: impl FnOnce(&EditDialogHooks, T),
) {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(eval)) {
        Ok(v) => notify_ok(hooks, v),
        Err(_) => notify_request(hooks, NotifyRequest::plain(IF_TEST_ERROR_MESSAGE)),
    }
}

/// `command.lock().to_line()` — the batch-3 loaders read the serialized
/// line because the trait object can't be downcast (see module docs).
fn command_line(cmd: &SharedCommand) -> Option<String> {
    Some(cmd.lock().unwrap_or_else(|e| e.into_inner()).to_line())
}

/// `PixelSearchDraft` loader gated on the expected command name —
/// `pixel_search_draft_from_line` accepts both FIND PIXEL and
/// IF PIXEL FOUND lines, so the opener pins its own prefix.
fn load_pixel_search(cmd: &SharedCommand, prefix: &str) -> Option<PixelSearchDraft> {
    let line = command_line(cmd)?;
    if !line.starts_with(prefix) {
        return None;
    }
    pixel_search_draft_from_line(&line)
}

/// `SelectorUtils.PickColor` — ColorPickerForm poll/confirm loop.
/// `on_pick` fires once with the F2-confirmed cursor pixel; the window
/// is hidden afterwards (the specified `Close()` on F2).
fn open_color_picker(
    host: &Arc<dyn PlatformHost>,
    set_main_hidden: Option<Rc<dyn Fn(bool)>>,
    set_dialog_hidden: Option<Rc<dyn Fn(bool)>>,
    on_pick: impl Fn(CursorPixel) + 'static,
) -> Result<(), slint::PlatformError> {
    // `SelectorUtils.ShowColorPickerForm` — `HideMacroRecorder(owner)`
    // + `parent.Hide()` while the picker is up; both restore after
    // `ShowDialog` returns (every close path).
    if let Some(set) = &set_main_hidden {
        set(true);
    }
    if let Some(set) = &set_dialog_hidden {
        set(true);
    }
    let picker = match ColorPickerForm::new() {
        Ok(p) => p,
        Err(e) => {
            // Construction failed after the parents were hidden —
            // restore them before propagating (C# never hides first,
            // so there's no reference ordering to preserve).
            if let Some(set) = &set_main_hidden {
                set(false);
            }
            if let Some(set) = &set_dialog_hidden {
                set(false);
            }
            return Err(e);
        }
    };
    crate::bind_chrome_dark!(picker);
    // `SelectorUtils.ShowColorPickerForm` / `EditIfPixelForm.
    // btnCaptureColor_Click` return `RgbColor` (plus X/Y on the IF form)
    // UNCONDITIONALLY — the auto-properties stay 0 when F2 never
    // confirmed, so every close path writes the pick back. `on_pick`
    // therefore also fires with the all-zero default on `closed`,
    // replicating the specified cancel-clobbers-fields bug.
    let on_pick = Rc::new(on_pick);
    // First exit wins: an F2 confirm followed by a native close
    // (or the reverse) must write back exactly once — the second
    // path would clobber the pick with the all-zero default.
    let finished = Rc::new(Cell::new(false));
    {
        let weak = picker.as_weak();
        let host = host.clone();
        picker.on_poll(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if let Some(f) = weak.upgrade() {
                    // `hide()` keeps the component (and its Slint poll
                    // timer) alive — disarm the timer once the window
                    // is gone so a closed picker can't poll forever.
                    if !f.window().is_visible() {
                        f.set_poll_active(false);
                        return;
                    }
                    color_picker_poll(&f, &*host);
                }
            })
        });
    }
    {
        let weak = picker.as_weak();
        let host = host.clone();
        let set_main_hidden = set_main_hidden.clone();
        let set_dialog_hidden = set_dialog_hidden.clone();
        let on_pick = on_pick.clone();
        let finished = finished.clone();
        picker.on_confirm(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if finished.replace(true) {
                    return;
                }
                let Some(f) = weak.upgrade() else {
                    return;
                };
                // Sample + latch while the picker is still up. EVERY
                // exit restores the hidden parents BEFORE `on_pick`
                // runs the caller's write-back — a panic there must
                // not latch `dialog_main_hidden`/`transport_live`
                // (same order as `on_closed` below). The sample itself
                // is guarded too: a fault still restores + hides
                // before re-raising so `guard_dialog_action` reports.
                let pick = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    color_picker_confirm(&f, &*host)
                }));
                let pick = match pick {
                    Ok(p) => p,
                    Err(payload) => {
                        if let Some(set) = &set_main_hidden {
                            set(false);
                        }
                        if let Some(set) = &set_dialog_hidden {
                            set(false);
                        }
                        let _ = f.hide();
                        std::panic::resume_unwind(payload);
                    }
                };
                if let Some(set) = &set_main_hidden {
                    set(false);
                }
                if let Some(set) = &set_dialog_hidden {
                    set(false);
                }
                let _ = f.hide();
                if let Some(pick) = pick {
                    on_pick(pick);
                }
            })
        });
    }
    {
        // Caption X — C# FormClosing: `PickColor` returns without a pick.
        let weak = picker.as_weak();
        let set_main_hidden = set_main_hidden.clone();
        let set_dialog_hidden = set_dialog_hidden.clone();
        let on_pick = on_pick.clone();
        let finished = finished.clone();
        picker.on_closed(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if finished.replace(true) {
                    return;
                }
                if let Some(set) = &set_main_hidden {
                    set(false);
                }
                if let Some(set) = &set_dialog_hidden {
                    set(false);
                }
                if let Some(f) = weak.upgrade() {
                    let _ = f.hide();
                }
                // No F2 confirm — X/Y/RgbColor are still their 0 defaults,
                // so the caller writes "000000"/black (and "0"/"0" coords
                // on EditIfPixelForm) exactly like the specified.
                on_pick(CursorPixel {
                    x: 0,
                    y: 0,
                    color: 0,
                });
            })
        });
    }
    {
        // Native window close (traffic-light X / WM_CLOSE / Cmd+W) —
        // route through the same cancel path as the caption X.
        let weak = picker.as_weak();
        picker.window().on_close_requested(move || {
            crate::dialog_shell::guard_dialog_action_close(|| {
                if let Some(f) = weak.upgrade() {
                    f.invoke_closed();
                }
                slint::CloseRequestResponse::HideWindow
            })
        });
    }
    {
        // Custom caption min/max (FixedToolWindow keeps all three
        // buttons — Min/MaxBox default true): minimize -> winit
        // minimize; maximize toggles zoom and feeds
        // `caption-maximized` for the restore glyph.
        let weak = picker.as_weak();
        let finished = finished.clone();
        picker.on_minimize(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if finished.get() {
                    return;
                }
                if let Some(f) = weak.upgrade() {
                    f.window().set_minimized(true);
                }
            })
        });
    }
    {
        let weak = picker.as_weak();
        let finished = finished.clone();
        picker.on_maximize_toggle(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if finished.get() {
                    return;
                }
                if let Some(f) = weak.upgrade() {
                    let maximized =
                        crate::strips::toggle_window_maximize(f.window(), f.get_window_maximized());
                    f.set_window_maximized(maximized);
                }
            })
        });
    }
    // ColorPickerForm is FixedToolWindow (FormBorderStyle=5) +
    // StartPosition=CenterScreen + TopMost — fixed-size toolwindow
    // chrome with min/max/close caption buttons, centred on the
    // screen (not the parent).
    let shown = crate::dialog_shell::show_placed(
        &picker,
        true,
        crate::dialog_shell::DialogChromePick::FixedToolWindow,
    );
    if shown.is_err() {
        if let Some(set) = &set_main_hidden {
            set(false);
        }
        if let Some(set) = &set_dialog_hidden {
            set(false);
        }
    }
    shown
}

/// How long [`finish_overlay_selection`] waits after hiding the overlay
/// before running the capture — lets the window-server hide land so the
/// screenshot can't see the overlay (the specified `Application.DoEvents` pump
/// that follows `ShowDialog`'s return).
const OVERLAY_SETTLE: Duration = Duration::from_millis(100);

/// An empty overlay rect is a cancel (Escape / native close / click
/// without a drag), not a selection: the capture tail must not run,
/// or it overwrites the dialog's previous image/rect with zeros/None.
fn overlay_selection_applies(rect: Rect) -> bool {
    rect.width() > 0 && rect.height() > 0
}

/// Deferred tail of an overlay selection. `ImageOverlayForm.MouseUp`
/// calls `Close()` and `ShowDialog` only returns once the window is
/// gone; `SelectorUtils.CaptureImage`/`CaptureRectangle` then
/// screenshots with the parent still hidden and re-shows it
/// (`parent.Show()`/`ShowMacroRecorder`) only afterwards. The
/// `single_shot` gives the hide a window-server round-trip before
/// `on_region` runs the capture path.
fn finish_overlay_selection(
    rect: Rect,
    on_region: Rc<dyn Fn(Rect)>,
    set_main_hidden: Option<Rc<dyn Fn(bool)>>,
    set_dialog_hidden: Option<Rc<dyn Fn(bool)>>,
) {
    slint::Timer::single_shot(OVERLAY_SETTLE, move || {
        crate::dialog_shell::guard_dialog_action(|| {
            // `on_region` runs the capture while the parents are still
            // hidden — that IS the specified order (`ShowDialog` returns, the
            // screenshot runs, THEN `parent.Show()`), so it can't be
            // reordered. Guard it instead: a panic must still restore
            // the hidden flags or `dialog_main_hidden` latches with
            // the main window + transport stuck.
            let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if overlay_selection_applies(rect) {
                    on_region(rect);
                }
            }));
            if let Some(set) = &set_main_hidden {
                set(false);
            }
            if let Some(set) = &set_dialog_hidden {
                set(false);
            }
            if let Err(payload) = ran {
                std::panic::resume_unwind(payload);
            }
        })
    });
}

/// Pin the overlay window to the PRIMARY display's top-left — C#
/// `WindowState=Maximized` covers the whole primary display. The
/// primary origin is (0,0) on Windows/macOS but can be offset on
/// Linux X11 (root origin = monitor-union top-left; a secondary
/// left of / above the primary shifts it), where pinning (0,0)
/// covered the secondary monitor and left the primary uncovered.
/// `Window::set_position` before the winit window exists is
/// dropped (the OS centres the window instead — same constraint
/// the strip origins in `main.rs` work around), so the position
/// is re-applied on a short retry chain. Idempotent: the overlay
/// has no move affordance, so re-pinning can't fight the user.
fn overlay_pin_to_origin(overlay: &ImageOverlayForm, pos: slint::PhysicalPosition) {
    overlay.window().set_position(pos);
    overlay_pin_to_origin_retry(overlay.as_weak(), pos, 0);
}

fn overlay_pin_to_origin_retry(
    weak: slint::Weak<ImageOverlayForm>,
    pos: slint::PhysicalPosition,
    attempt: u8,
) {
    const MAX_ATTEMPTS: u8 = 20;
    const RETRY: Duration = Duration::from_millis(50);
    if attempt >= MAX_ATTEMPTS {
        return;
    }
    slint::Timer::single_shot(RETRY, move || {
        crate::dialog_shell::guard_dialog_action(|| {
            if let Some(f) = weak.upgrade() {
                // Stop once hidden: the retry chain must not keep
                // repositioning a closed overlay (or fight a later
                // show of the same component).
                if !f.window().is_visible() {
                    return;
                }
                f.window().set_position(pos);
                overlay_pin_to_origin_retry(weak, pos, attempt + 1);
            }
        })
    });
}

/// Global-cursor polling cadence for the overlay drag — approximates
/// the specified `MouseMove` event stream (which fires per cursor move, far
/// faster than this) closely enough that the rubber-band tracks the
/// pointer smoothly while it is over the overlay.
const OVERLAY_DRAG_POLL: Duration = Duration::from_millis(10);

/// Global cursor position (engine units: physical px on Windows,
/// points on macOS) -> overlay window-logical coords, or `None` when
/// the host can't report the cursor (headless/mock — the Slint
/// `mouse-x/y` values already written stay in effect). The window is
/// pinned to the primary-display origin, but `Window::position()` is
/// still subtracted so a failed pin can't skew the mapping.
fn overlay_cursor_logical(host: &dyn PlatformHost, form: &ImageOverlayForm) -> Option<(f32, f32)> {
    let (cx, cy) = host.get_cursor_pos()?;
    let pos = form.window().position();
    let sf = form.window().scale_factor().max(f32::EPSILON);
    if host.screen_coords_physical() {
        // Engine px and `PhysicalPosition` are both physical px
        // (Windows, Linux X11).
        Some((
            (cx as f32 - pos.x as f32) / sf,
            (cy as f32 - pos.y as f32) / sf,
        ))
    } else {
        // Engine coords are logical (macOS points, Wayland portal);
        // the physical window origin must be converted back to
        // logical units before subtracting.
        Some((cx as f32 - pos.x as f32 / sf, cy as f32 - pos.y as f32 / sf))
    }
}

/// `MouseDown`: `_clickPoint = Control.MousePosition` — the drag
/// anchor is the GLOBAL cursor pos, not the window-relative event
/// coords. Returns false when the cursor is unavailable (caller keeps
/// the Slint fallback).
fn overlay_apply_drag_anchor(form: &ImageOverlayForm, host: &dyn PlatformHost) -> bool {
    match overlay_cursor_logical(host, form) {
        Some((lx, ly)) => {
            form.set_drag_start_x(lx);
            form.set_drag_start_y(ly);
            form.set_drag_cur_x(lx);
            form.set_drag_cur_y(ly);
            true
        }
        None => false,
    }
}

/// Deferred drag-corner poll — the implementation of `MouseMove`'s
/// `Cursor.Position` reads. the desktop UI keeps delivering move/up to the
/// form after the press (implicit mouse capture) and `Cursor.Position`
/// is GLOBAL, so the selection can extend past the maximized primary
/// overlay onto secondary displays; Slint `TouchArea` coords are
/// window-relative and stop at the window edge. Polling the global
/// cursor while `dragging` reproduces the specified coordinates — the rubber
/// band clips at the window edge like the specified `Graphics` drawing does,
/// but `region-selected` reports the full global rect.
///
/// Lifetime: the chain re-arms ONLY while a drag is live on a visible
/// overlay (`dragging && window().is_visible()`). `hide()` keeps the
/// winit window — and empirically the component — alive, so the old
/// unconditional re-arm became a perpetual 100 Hz timer after the
/// overlay closed (the playback-hang spin). An idle overlay needs no
/// cursor polling at all; `on_drag_begin` restarts the chain on the
/// next press, and `running` keeps at most one chain alive.
fn overlay_drag_poll(
    weak: slint::Weak<ImageOverlayForm>,
    host: Arc<dyn PlatformHost>,
    last: Rc<Cell<Option<(i32, i32)>>>,
    running: Rc<Cell<bool>>,
) {
    if running.replace(true) {
        // A chain is already scheduled/running — `drag-begin` can fire
        // while a stale chain is still winding down (e.g. a release
        // delivered off-window left `dragging` set, then a second
        // press). The live chain picks the new drag up on its own.
        return;
    }
    slint::Timer::single_shot(OVERLAY_DRAG_POLL, move || {
        crate::dialog_shell::guard_dialog_action(|| {
            running.set(false);
            let Some(f) = weak.upgrade() else {
                return;
            };
            if !(f.get_dragging() && f.window().is_visible()) {
                return;
            }
            if let Some((cx, cy)) = host.get_cursor_pos() {
                if last.get() != Some((cx, cy)) {
                    last.set(Some((cx, cy)));
                    if let Some((lx, ly)) = overlay_cursor_logical(host.as_ref(), &f) {
                        f.set_drag_cur_x(lx);
                        f.set_drag_cur_y(ly);
                        // Any cursor move while the button is down
                        // is a C# MouseMove — mark the drag as moved
                        // even when it happens off-window.
                        f.set_moved(true);
                    }
                }
            }
            overlay_drag_poll(weak, host, last, running);
        })
    });
}

/// `SelectorUtils.CaptureRectangle`/`CaptureImage` — ImageOverlayForm
/// fullscreen region select. `on_region` fires once with the drag rect;
/// Escape reports `Rect::EMPTY` exactly like the specified `SelectedRectangle`
/// staying `(0,0,0,0)`.
fn open_region_overlay(
    host: &Arc<dyn PlatformHost>,
    set_main_hidden: Option<Rc<dyn Fn(bool)>>,
    set_dialog_hidden: Option<Rc<dyn Fn(bool)>>,
    on_region: impl Fn(Rect) + 'static,
) -> Result<(), slint::PlatformError> {
    // `SelectorUtils.GetSelectedRectangle` — `HideMacroRecorder(owner)`
    // + `parent.Hide()` around the overlay `ShowDialog`; `parent.Show()`
    // + `ShowMacroRecorder` run on every exit path.
    if let Some(set) = &set_main_hidden {
        set(true);
    }
    if let Some(set) = &set_dialog_hidden {
        set(true);
    }
    let overlay = match ImageOverlayForm::new() {
        Ok(o) => o,
        Err(e) => {
            if let Some(set) = &set_main_hidden {
                set(false);
            }
            if let Some(set) = &set_dialog_hidden {
                set(false);
            }
            return Err(e);
        }
    };
    // Follow the system theme like every dialog: under high
    // contrast the sheet/label/selection frame take the client
    // palette instead of pale yellow/black.
    crate::bind_chrome_dark!(overlay);
    overlay_set_screen(&overlay, &**host);
    let overlay_physical = host.screen_coords_physical();
    let on_region: Rc<dyn Fn(Rect)> = Rc::new(on_region);
    // First exit wins: Escape/native-close during a drag reports
    // EMPTY, and the mouse-up that follows (or a second Escape)
    // must not report a second rect over the cancel — the capture
    // tail and parent restore run exactly once.
    let finished = Rc::new(Cell::new(false));
    {
        let weak = overlay.as_weak();
        let on_region = on_region.clone();
        let set_main_hidden = set_main_hidden.clone();
        let set_dialog_hidden = set_dialog_hidden.clone();
        let finished = finished.clone();
        overlay.on_region_selected(move |x, y, w, h| {
            crate::dialog_shell::guard_dialog_action(|| {
                if finished.replace(true) {
                    return;
                }
                // Read scale factor + window position while the
                // window is still up — window-relative logical
                // drag coords must map back to absolute engine px
                // (the window sits at the primary origin, which is
                // not always the engine origin).
                let (sf, origin) = weak
                    .upgrade()
                    .map(|f| {
                        let sf = f.window().scale_factor();
                        (
                            sf,
                            overlay_window_origin_engine(
                                f.window().position(),
                                sf,
                                overlay_physical,
                            ),
                        )
                    })
                    .unwrap_or((1.0, (0, 0)));
                let rect = overlay_rect_at(x, y, w, h, sf, overlay_physical, origin);
                // `MouseUp` -> `Close()`: the overlay is gone BEFORE
                // `ShowDialog` returns and the capture runs — hide first so
                // the screenshot can't see it, then defer the capture tail.
                if let Some(f) = weak.upgrade() {
                    let _ = f.hide();
                }
                finish_overlay_selection(
                    rect,
                    on_region.clone(),
                    set_main_hidden.clone(),
                    set_dialog_hidden.clone(),
                );
            })
        });
    }
    // Last cursor sample (engine px) shared by `drag-begin` and the
    // drag poll — `None` means "no sample yet", so the first poll after
    // MouseDown always registers a move like the specified MouseMove stream.
    let last_cursor: Rc<Cell<Option<(i32, i32)>>> = Rc::new(Cell::new(None));
    // Single-chain guard for `overlay_drag_poll` — see its doc comment.
    let drag_poll_running: Rc<Cell<bool>> = Rc::new(Cell::new(false));
    {
        let weak = overlay.as_weak();
        let host = host.clone();
        let last = last_cursor.clone();
        let running = drag_poll_running.clone();
        let finished = finished.clone();
        overlay.on_drag_begin(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if finished.get() {
                    return;
                }
                if let Some(f) = weak.upgrade() {
                    // `MouseDown` latches the GLOBAL `MousePosition`
                    // as `_clickPoint`; seed the poll's last-sample with
                    // the same read so a stationary press stays "unmoved".
                    last.set(host.get_cursor_pos());
                    overlay_apply_drag_anchor(&f, host.as_ref());
                }
                // The poll chain only runs while a drag is live, so
                // each press (re)arms it; `running` dedups against a
                // still-winding-down chain.
                overlay_drag_poll(weak.clone(), host.clone(), last.clone(), running.clone());
            })
        });
    }
    overlay_drag_poll(
        overlay.as_weak(),
        host.clone(),
        last_cursor,
        drag_poll_running,
    );
    {
        let weak = overlay.as_weak();
        let on_region = on_region.clone();
        let set_main_hidden = set_main_hidden.clone();
        let set_dialog_hidden = set_dialog_hidden.clone();
        let finished = finished.clone();
        overlay.on_cancelled(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if finished.replace(true) {
                    return;
                }
                // Same close ordering as the selection path — C# Escape
                // runs `Close()` and `ShowDialog` returns `(0,0,0,0)`.
                if let Some(f) = weak.upgrade() {
                    let _ = f.hide();
                }
                finish_overlay_selection(
                    Rect::EMPTY,
                    on_region.clone(),
                    set_main_hidden.clone(),
                    set_dialog_hidden.clone(),
                );
            })
        });
    }
    {
        // Native window close (traffic-light X / WM_CLOSE / Cmd+W) —
        // same cancel tail as Escape so the hidden parents restore.
        let weak = overlay.as_weak();
        overlay.window().on_close_requested(move || {
            crate::dialog_shell::guard_dialog_action_close(|| {
                if let Some(f) = weak.upgrade() {
                    f.invoke_cancelled();
                }
                slint::CloseRequestResponse::HideWindow
            })
        });
    }
    if let Err(e) = overlay.show() {
        if let Some(set) = &set_main_hidden {
            set(false);
        }
        if let Some(set) = &set_dialog_hidden {
            set(false);
        }
        return Err(e);
    }
    // Re-apply the screen size now that the window is realized — the
    // pre-show `scale_factor()` can still be the 1.0 default, which
    // would mis-size the overlay at >100% DPI on Windows.
    overlay_set_screen(&overlay, &**host);
    // `WindowState=Maximized` — pin the window to the PRIMARY
    // display's top-left (engine coords -> physical px: direct on
    // physical-px hosts, scaled on logical hosts).
    let (ox, oy) = host.primary_screen_origin();
    let pin = if overlay_physical {
        slint::PhysicalPosition::new(ox, oy)
    } else {
        let sf = overlay.window().scale_factor();
        slint::PhysicalPosition::new(
            (ox as f32 * sf).round() as i32,
            (oy as f32 * sf).round() as i32,
        )
    };
    overlay_pin_to_origin(&overlay, pin);
    // `ImageOverlayForm` is `ShowDialog` — modal raise while keeping
    // its borderless fullscreen look and taskbar entry.
    crate::strips::install_raised_dialog_chrome(&overlay);
    // `Opacity = 0.3` — uniform window alpha so the desktop shows
    // through (slint paints the opaque #ffffc0 BackColor).
    crate::strips::install_window_alpha(&overlay, 0.3);
    Ok(())
}

/// `FIND PIXEL` — `EditFindPixelForm`.
pub fn open_edit_find_pixel(
    cmd: SharedCommand,
    host: Arc<dyn PlatformHost>,
    hooks: EditDialogHooks,
    on_closed: impl FnOnce(DialogOutcome, Option<SharedCommand>) + 'static,
) -> Result<(), slint::PlatformError> {
    let draft = match load_pixel_search(&cmd, "FIND PIXEL") {
        Some(d) => d,
        None => {
            on_closed(DialogOutcome::Cancelled, None);
            return Ok(());
        }
    };
    let stored_rect = draft.stored_rect;
    let stored_color = draft.stored_color;
    let form = EditFindPixelForm::new()?;
    crate::bind_chrome_dark!(form);
    draft.apply_to_find_pixel_form(&form);
    let session = new_session(on_closed);
    {
        let weak = form.as_weak();
        let session = session.clone();
        let hooks = hooks.clone();
        form.on_ok_pressed(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if session_finished(&session) {
                    return;
                }
                let Some(f) = weak.upgrade() else {
                    return;
                };
                if let Some(md) = &hooks.mark_dirty {
                    md();
                }
                let mut d = PixelSearchDraft::from_find_pixel_form(&f);
                d.stored_rect = stored_rect;
                d.stored_color = stored_color;
                match d.build_find_pixel_shared() {
                    Ok(new_cmd) => {
                        finish_dialog(&weak, &session, DialogOutcome::Confirmed, Some(new_cmd));
                    }
                    Err(reject) => {
                        notify_reject_focus(&f, &hooks, &reject);
                    }
                }
            })
        });
    }
    {
        let weak = form.as_weak();
        let session = session.clone();
        form.on_cancel_pressed(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if weak.upgrade().is_some() {
                    finish_dialog(&weak, &session, DialogOutcome::Cancelled, None);
                }
            })
        });
    }
    {
        let weak = form.as_weak();
        let host = host.clone();
        let set_main_hidden = hooks.set_main_hidden.clone();
        let session = session.clone();
        form.on_pick_color(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if session_finished(&session) {
                    return;
                }
                let Some(f) = weak.upgrade() else {
                    return;
                };
                let weak2 = f.as_weak();
                let session2 = session.clone();
                let host2 = host.clone();
                if let Err(e) = open_color_picker(
                    &host2,
                    set_main_hidden.clone(),
                    dialog_hide_setter!(&f, &session),
                    move |pick| {
                        if session_finished(&session2) {
                            return;
                        }
                        if let Some(f) = weak2.upgrade() {
                            let mut d = PixelSearchDraft::from_find_pixel_form(&f);
                            d.apply_f2_pick(pick);
                            f.set_rgb_text(d.rgb_text.as_str().into());
                            PixelSearchDraft::sync_find_pixel_swatch_text(&f);
                        }
                    },
                ) {
                    crate::dialog_shell::report_dialog_failure("open color picker", &e);
                }
            })
        });
    }
    {
        // `tbRGBColor_TextChanged`: hand-typed hex refreshes the
        // swatch live (the len==6 gate lives in `rgb_swatch`).
        let weak = form.as_weak();
        form.on_rgb_text_changed(move || {
            if let Some(f) = weak.upgrade() {
                PixelSearchDraft::sync_find_pixel_swatch_text(&f);
            }
        });
    }
    {
        // `EditFindPixelForm_KeyUp` VK113: sample the pixel under the
        // cursor into the RGB field + swatch (colour only, no X/Y).
        let weak = form.as_weak();
        let host = host.clone();
        let session = session.clone();
        form.on_f2_pick(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if session_finished(&session) {
                    return;
                }
                let Some(f) = weak.upgrade() else {
                    return;
                };
                if let Some(pick) = sample_cursor_pixel(&*host) {
                    let mut d = PixelSearchDraft::from_find_pixel_form(&f);
                    d.apply_f2_pick(pick);
                    f.set_rgb_text(d.rgb_text.as_str().into());
                    PixelSearchDraft::sync_find_pixel_swatch_text(&f);
                }
            })
        });
    }
    {
        let weak = form.as_weak();
        let host = host.clone();
        let set_main_hidden = hooks.set_main_hidden.clone();
        let session = session.clone();
        form.on_capture_rect(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if session_finished(&session) {
                    return;
                }
                let Some(f) = weak.upgrade() else {
                    return;
                };
                let weak2 = f.as_weak();
                let session2 = session.clone();
                let host2 = host.clone();
                if let Err(e) = open_region_overlay(
                    &host2,
                    set_main_hidden.clone(),
                    dialog_hide_setter!(&f, &session),
                    move |rect| {
                        if session_finished(&session2) {
                            return;
                        }
                        if let Some(f) = weak2.upgrade() {
                            let mut d = PixelSearchDraft::default();
                            d.apply_rect_capture(rect);
                            f.set_top_text(d.top_text.as_str().into());
                            f.set_bottom_text(d.bottom_text.as_str().into());
                            f.set_left_text(d.left_text.as_str().into());
                            f.set_right_text(d.right_text.as_str().into());
                        }
                    },
                ) {
                    crate::dialog_shell::report_dialog_failure("open region capture", &e);
                }
            })
        });
    }
    {
        // Native window close (traffic-light X / WM_CLOSE) — C#'s
        // non-client close yielded DialogResult.Cancel; route it
        // through the same finish path.
        let weak = form.as_weak();
        let session = session.clone();
        form.window().on_close_requested(move || {
            crate::dialog_shell::guard_dialog_action_close(|| {
                if weak.upgrade().is_some() {
                    finish_dialog(&weak, &session, DialogOutcome::Cancelled, None);
                }
                slint::CloseRequestResponse::HideWindow
            })
        });
    }
    crate::dialog_shell::show_centered(&form)?;
    // `EditFindPixelForm_Load`: `ActiveControl = tbRGBColor`.
    form.invoke_focus_primary();
    Ok(())
}

/// `IF PIXEL FOUND` — `EditIfPixelFoundForm` (same fields as FIND PIXEL
/// plus the BaseEditIfForm test/help chrome).
pub fn open_edit_if_pixel_found(
    cmd: SharedCommand,
    host: Arc<dyn PlatformHost>,
    hooks: EditDialogHooks,
    on_closed: impl FnOnce(DialogOutcome, Option<SharedCommand>) + 'static,
) -> Result<(), slint::PlatformError> {
    let draft = match load_pixel_search(&cmd, "IF PIXEL FOUND") {
        Some(d) => d,
        None => {
            on_closed(DialogOutcome::Cancelled, None);
            return Ok(());
        }
    };
    let stored_rect = draft.stored_rect;
    let stored_color = draft.stored_color;
    let form = EditIfPixelFoundForm::new()?;
    crate::bind_chrome_dark!(form);
    draft.apply_to_if_pixel_found_form(&form);
    let session = new_session(on_closed);
    let hooks = hooks_with_prevent_close(hooks, &session);
    {
        let weak = form.as_weak();
        let session = session.clone();
        let hooks = hooks.clone();
        form.on_ok_pressed(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if session_finished(&session) {
                    return;
                }
                let Some(f) = weak.upgrade() else {
                    return;
                };
                if let Some(md) = &hooks.mark_dirty {
                    md();
                }
                let mut d = PixelSearchDraft::from_if_pixel_found_form(&f);
                d.stored_rect = stored_rect;
                d.stored_color = stored_color;
                match d.build_if_pixel_found_shared() {
                    Ok(new_cmd) => {
                        finish_dialog(&weak, &session, DialogOutcome::Confirmed, Some(new_cmd));
                    }
                    Err(reject) => {
                        let _ = take_prevent_close(&session);
                        notify_reject_focus(&f, &hooks, &reject);
                    }
                }
            })
        });
    }
    {
        let weak = form.as_weak();
        let session = session.clone();
        form.on_cancel_pressed(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if weak.upgrade().is_some() {
                    finish_dialog(&weak, &session, DialogOutcome::Cancelled, None);
                }
            })
        });
    }
    {
        let weak = form.as_weak();
        let host = host.clone();
        let hooks = hooks.clone();
        let cmd = cmd.clone();
        let session = session.clone();
        form.on_test_pressed(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if session_finished(&session) {
                    return;
                }
                let Some(f) = weak.upgrade() else {
                    return;
                };
                // `btnTest_Click`: `SaveCommand()` writes the draft onto the
                // LIVE command, then `EvaluateCondition()` runs on the
                // effective fields — a rejected save still evaluates the
                // stored (old) values, exactly like the specified.
                notify_test_eval(
                    &hooks,
                    || {
                        PixelSearchDraft::from_if_pixel_found_form(&f)
                            .test_if_pixel_found(&cmd, &*host, &hooks, &f)
                    },
                    |h, result| notify_test_option(h, result),
                );
            })
        });
    }
    {
        let weak = form.as_weak();
        let hooks = hooks.clone();
        let session = session.clone();
        form.on_help_pressed(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if session_finished(&session) {
                    return;
                }
                if weak.upgrade().is_some() {
                    notify_request(
                        &hooks,
                        NotifyRequest::titled(IF_HELP_MESSAGE, "IF statements tip"),
                    );
                }
            })
        });
    }
    {
        let weak = form.as_weak();
        let host = host.clone();
        let set_main_hidden = hooks.set_main_hidden.clone();
        let session = session.clone();
        form.on_pick_color(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if session_finished(&session) {
                    return;
                }
                let Some(f) = weak.upgrade() else {
                    return;
                };
                let weak2 = f.as_weak();
                let session2 = session.clone();
                let host2 = host.clone();
                if let Err(e) = open_color_picker(
                    &host2,
                    set_main_hidden.clone(),
                    dialog_hide_setter!(&f, &session),
                    move |pick| {
                        if session_finished(&session2) {
                            return;
                        }
                        if let Some(f) = weak2.upgrade() {
                            let mut d = PixelSearchDraft::from_if_pixel_found_form(&f);
                            d.apply_f2_pick(pick);
                            f.set_rgb_text(d.rgb_text.as_str().into());
                            PixelSearchDraft::sync_if_pixel_found_swatch_text(&f);
                        }
                    },
                ) {
                    crate::dialog_shell::report_dialog_failure("open color picker", &e);
                }
            })
        });
    }
    {
        // `tbRGBColor_TextChanged`: hand-typed hex refreshes the
        // swatch live (the len==6 gate lives in `rgb_swatch`).
        let weak = form.as_weak();
        form.on_rgb_text_changed(move || {
            if let Some(f) = weak.upgrade() {
                PixelSearchDraft::sync_if_pixel_found_swatch_text(&f);
            }
        });
    }
    {
        // `EditIfPixelFoundForm_KeyUp` VK113: colour only (no X/Y fields).
        let weak = form.as_weak();
        let host = host.clone();
        let session = session.clone();
        form.on_f2_pick(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if session_finished(&session) {
                    return;
                }
                let Some(f) = weak.upgrade() else {
                    return;
                };
                if let Some(pick) = sample_cursor_pixel(&*host) {
                    let mut d = PixelSearchDraft::from_if_pixel_found_form(&f);
                    d.apply_f2_pick(pick);
                    f.set_rgb_text(d.rgb_text.as_str().into());
                    PixelSearchDraft::sync_if_pixel_found_swatch_text(&f);
                }
            })
        });
    }
    {
        let weak = form.as_weak();
        let host = host.clone();
        let set_main_hidden = hooks.set_main_hidden.clone();
        let session = session.clone();
        form.on_capture_rect(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if session_finished(&session) {
                    return;
                }
                let Some(f) = weak.upgrade() else {
                    return;
                };
                let weak2 = f.as_weak();
                let session2 = session.clone();
                let host2 = host.clone();
                if let Err(e) = open_region_overlay(
                    &host2,
                    set_main_hidden.clone(),
                    dialog_hide_setter!(&f, &session),
                    move |rect| {
                        if session_finished(&session2) {
                            return;
                        }
                        if let Some(f) = weak2.upgrade() {
                            let mut d = PixelSearchDraft::default();
                            d.apply_rect_capture(rect);
                            f.set_top_text(d.top_text.as_str().into());
                            f.set_bottom_text(d.bottom_text.as_str().into());
                            f.set_left_text(d.left_text.as_str().into());
                            f.set_right_text(d.right_text.as_str().into());
                        }
                    },
                ) {
                    crate::dialog_shell::report_dialog_failure("open region capture", &e);
                }
            })
        });
    }
    {
        // Native window close (traffic-light X / WM_CLOSE) — C#'s
        // non-client close yielded DialogResult.Cancel; route it
        // through the same finish path.
        let weak = form.as_weak();
        let session = session.clone();
        form.window().on_close_requested(move || {
            crate::dialog_shell::guard_dialog_action_close(|| {
                if weak.upgrade().is_none() {
                    return slint::CloseRequestResponse::HideWindow;
                }
                // `OnClosing` `e.Cancel = PreventFormClose` — an armed
                // latch keeps the window up for exactly one attempt.
                if finish_dialog(&weak, &session, DialogOutcome::Cancelled, None) {
                    slint::CloseRequestResponse::HideWindow
                } else {
                    slint::CloseRequestResponse::KeepWindowShown
                }
            })
        });
    }
    crate::dialog_shell::show_centered(&form)?;
    // `EditIfPixelFoundForm_Load`: `ActiveControl = tbRGBColor`.
    form.invoke_focus_primary();
    Ok(())
}

/// `IF PIXEL COLOR EQUALS` — `EditIfPixelForm`. The pick writes X, Y AND
/// the colour (`EditIfPixelForm_KeyUp`/`btnCaptureColor_Click`).
pub fn open_edit_if_pixel(
    cmd: SharedCommand,
    host: Arc<dyn PlatformHost>,
    hooks: EditDialogHooks,
    on_closed: impl FnOnce(DialogOutcome, Option<SharedCommand>) + 'static,
) -> Result<(), slint::PlatformError> {
    let draft = match command_line(&cmd).and_then(|l| if_pixel_color_draft_from_line(&l)) {
        Some(d) => d,
        None => {
            on_closed(DialogOutcome::Cancelled, None);
            return Ok(());
        }
    };
    let stored = draft.stored;
    let form = EditIfPixelForm::new()?;
    crate::bind_chrome_dark!(form);
    draft.apply_to_form(&form);
    let session = new_session(on_closed);
    let hooks = hooks_with_prevent_close(hooks, &session);
    {
        let weak = form.as_weak();
        let session = session.clone();
        let hooks = hooks.clone();
        form.on_ok_pressed(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if session_finished(&session) {
                    return;
                }
                let Some(f) = weak.upgrade() else {
                    return;
                };
                if let Some(md) = &hooks.mark_dirty {
                    md();
                }
                let mut d = IfPixelColorDraft::from_form(&f);
                d.stored = stored;
                match d.build() {
                    Ok(cmd) => {
                        finish_dialog(
                            &weak,
                            &session,
                            DialogOutcome::Confirmed,
                            Some(mcr::shared_command(cmd)),
                        );
                    }
                    Err(reject) => {
                        let _ = take_prevent_close(&session);
                        notify_reject_focus(&f, &hooks, &reject);
                    }
                }
            })
        });
    }
    {
        let weak = form.as_weak();
        let session = session.clone();
        form.on_cancel_pressed(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if weak.upgrade().is_some() {
                    finish_dialog(&weak, &session, DialogOutcome::Cancelled, None);
                }
            })
        });
    }
    {
        let weak = form.as_weak();
        let host = host.clone();
        let hooks = hooks.clone();
        let cmd = cmd.clone();
        let session = session.clone();
        form.on_test_pressed(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if session_finished(&session) {
                    return;
                }
                let Some(f) = weak.upgrade() else {
                    return;
                };
                // `btnTest_Click`: `SaveCommand()` writes the draft onto the
                // LIVE command, then `EvaluateCondition()` runs on the
                // effective fields — a rejected save still evaluates the
                // stored (old) values, exactly like the specified.
                notify_test_eval(
                    &hooks,
                    || IfPixelColorDraft::from_form(&f).test(&cmd, &*host, &hooks, &f),
                    |h, result| notify_test_option(h, result),
                );
            })
        });
    }
    {
        let weak = form.as_weak();
        let hooks = hooks.clone();
        let session = session.clone();
        form.on_help_pressed(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if session_finished(&session) {
                    return;
                }
                if weak.upgrade().is_some() {
                    notify_request(
                        &hooks,
                        NotifyRequest::titled(IF_HELP_MESSAGE, "IF statements tip"),
                    );
                }
            })
        });
    }
    {
        let weak = form.as_weak();
        let host = host.clone();
        let set_main_hidden = hooks.set_main_hidden.clone();
        let session = session.clone();
        form.on_pick_color(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if session_finished(&session) {
                    return;
                }
                let Some(f) = weak.upgrade() else {
                    return;
                };
                let weak2 = f.as_weak();
                let session2 = session.clone();
                let host2 = host.clone();
                if let Err(e) = open_color_picker(
                    &host2,
                    set_main_hidden.clone(),
                    dialog_hide_setter!(&f, &session),
                    move |pick| {
                        if session_finished(&session2) {
                            return;
                        }
                        if let Some(f) = weak2.upgrade() {
                            let mut d = IfPixelColorDraft::from_form(&f);
                            d.apply_color_pick(pick);
                            d.apply_to_form(&f);
                        }
                    },
                ) {
                    crate::dialog_shell::report_dialog_failure("open color picker", &e);
                }
            })
        });
    }
    {
        // `tbRGBColor_TextChanged`: hand-typed hex refreshes the
        // swatch live (the len==6 gate lives in `rgb_swatch`).
        let weak = form.as_weak();
        form.on_rgb_text_changed(move || {
            if let Some(f) = weak.upgrade() {
                IfPixelColorDraft::sync_swatch_text(&f);
            }
        });
    }
    {
        // `EditIfPixelForm_KeyUp` VK113: writes X, Y AND the colour.
        let weak = form.as_weak();
        let host = host.clone();
        let session = session.clone();
        form.on_f2_pick(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if session_finished(&session) {
                    return;
                }
                let Some(f) = weak.upgrade() else {
                    return;
                };
                if let Some(pick) = sample_cursor_pixel(&*host) {
                    let mut d = IfPixelColorDraft::from_form(&f);
                    d.apply_f2_pick(pick);
                    d.apply_to_form(&f);
                }
            })
        });
    }
    {
        // Native window close (traffic-light X / WM_CLOSE) — C#'s
        // non-client close yielded DialogResult.Cancel; route it
        // through the same finish path.
        let weak = form.as_weak();
        let session = session.clone();
        form.window().on_close_requested(move || {
            crate::dialog_shell::guard_dialog_action_close(|| {
                if weak.upgrade().is_none() {
                    return slint::CloseRequestResponse::HideWindow;
                }
                // `OnClosing` `e.Cancel = PreventFormClose` — an armed
                // latch keeps the window up for exactly one attempt.
                if finish_dialog(&weak, &session, DialogOutcome::Cancelled, None) {
                    slint::CloseRequestResponse::HideWindow
                } else {
                    slint::CloseRequestResponse::KeepWindowShown
                }
            })
        });
    }
    crate::dialog_shell::show_centered(&form)?;
    // `EditIfPixelForm_Load`: `ActiveControl = tbX`.
    form.invoke_focus_primary();
    Ok(())
}

/// `FIND IMAGE` — `EditFindImageForm`. The image bytes live outside the
/// Slint properties (the preview is derived), so the loaded/captured
/// `image_bytes` ride in a shared draft the capture callbacks update.
pub fn open_edit_find_image(
    cmd: SharedCommand,
    host: Arc<dyn PlatformHost>,
    hooks: EditDialogHooks,
    on_closed: impl FnOnce(DialogOutcome, Option<SharedCommand>) + 'static,
) -> Result<(), slint::PlatformError> {
    let draft = match command_line(&cmd).and_then(|l| find_image_draft_from_line(&l)) {
        Some(d) => d,
        None => {
            on_closed(DialogOutcome::Cancelled, None);
            return Ok(());
        }
    };
    let image_bytes = Rc::new(RefCell::new(draft.image_bytes.clone()));
    let stored_similarity = draft.stored_similarity;
    let stored_region = draft.region.stored_rect;
    let form = EditFindImageForm::new()?;
    crate::bind_chrome_dark!(form);
    draft.apply_to_form(&form);
    let session = new_session(on_closed);
    {
        let weak = form.as_weak();
        let session = session.clone();
        let hooks = hooks.clone();
        let image_bytes = Rc::clone(&image_bytes);
        form.on_ok_pressed(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if session_finished(&session) {
                    return;
                }
                let Some(f) = weak.upgrade() else {
                    return;
                };
                if let Some(md) = &hooks.mark_dirty {
                    md();
                }
                let mut d = FindImageDraft::from_form(&f);
                d.image_bytes = image_bytes.borrow().clone();
                d.stored_similarity = stored_similarity;
                d.region.stored_rect = stored_region;
                match d.build() {
                    Ok(cmd) => {
                        finish_dialog(
                            &weak,
                            &session,
                            DialogOutcome::Confirmed,
                            Some(mcr::shared_command(cmd)),
                        );
                    }
                    Err(reject) => {
                        notify_reject_focus(&f, &hooks, &reject);
                    }
                }
            })
        });
    }
    {
        let weak = form.as_weak();
        let session = session.clone();
        form.on_cancel_pressed(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if weak.upgrade().is_some() {
                    finish_dialog(&weak, &session, DialogOutcome::Cancelled, None);
                }
            })
        });
    }
    {
        let weak = form.as_weak();
        let host = host.clone();
        let image_bytes = Rc::clone(&image_bytes);
        let set_main_hidden = hooks.set_main_hidden.clone();
        let session = session.clone();
        form.on_capture_image(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if session_finished(&session) {
                    return;
                }
                let Some(f) = weak.upgrade() else {
                    return;
                };
                let weak2 = f.as_weak();
                let session2 = session.clone();
                let image_bytes2 = Rc::clone(&image_bytes);
                let host2 = host.clone();
                let host3 = host.clone();
                if let Err(e) = open_region_overlay(
                    &host2,
                    set_main_hidden.clone(),
                    dialog_hide_setter!(&f, &session),
                    move |rect| {
                        if session_finished(&session2) {
                            return;
                        }
                        // Overlay rect -> capture -> BMP bytes. A failed
                        // capture (`None`) keeps the image already in
                        // the dialog instead of wiping it.
                        let bytes = capture_image_bytes(&*host3, rect);
                        if bytes.is_some() {
                            *image_bytes2.borrow_mut() = bytes.clone();
                        }
                        if let Some(f) = weak2.upgrade() {
                            FindImageDraft::from_form(&f).apply_capture_to_form(&f, bytes);
                        }
                    },
                ) {
                    crate::dialog_shell::report_dialog_failure("open region capture", &e);
                }
            })
        });
    }
    {
        let weak = form.as_weak();
        let host = host.clone();
        let set_main_hidden = hooks.set_main_hidden.clone();
        let session = session.clone();
        form.on_capture_rect(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if session_finished(&session) {
                    return;
                }
                let Some(f) = weak.upgrade() else {
                    return;
                };
                let weak2 = f.as_weak();
                let session2 = session.clone();
                let host2 = host.clone();
                if let Err(e) = open_region_overlay(
                    &host2,
                    set_main_hidden.clone(),
                    dialog_hide_setter!(&f, &session),
                    move |rect| {
                        if session_finished(&session2) {
                            return;
                        }
                        if let Some(f) = weak2.upgrade() {
                            let mut region = ImageRegionFields::default();
                            region.apply_capture(rect);
                            f.set_left_text(region.left_text.as_str().into());
                            f.set_top_text(region.top_text.as_str().into());
                            f.set_width_text(region.width_text.as_str().into());
                            f.set_height_text(region.height_text.as_str().into());
                        }
                    },
                ) {
                    crate::dialog_shell::report_dialog_failure("open region capture", &e);
                }
            })
        });
    }
    {
        // Native window close (traffic-light X / WM_CLOSE) — C#'s
        // non-client close yielded DialogResult.Cancel; route it
        // through the same finish path.
        let weak = form.as_weak();
        let session = session.clone();
        form.window().on_close_requested(move || {
            crate::dialog_shell::guard_dialog_action_close(|| {
                if weak.upgrade().is_some() {
                    finish_dialog(&weak, &session, DialogOutcome::Cancelled, None);
                }
                slint::CloseRequestResponse::HideWindow
            })
        });
    }
    crate::dialog_shell::show_centered(&form)?;
    // `EditFindImageForm_Load` sets no ActiveControl — the desktop UI focuses
    // btnOk (first tab stop / AcceptButton).
    form.invoke_focus_primary();
    Ok(())
}

/// `IF IMAGE` — `EditIfImageForm` (BaseEditIfForm chrome; same capture
/// flows as FIND IMAGE).
pub fn open_edit_if_image(
    cmd: SharedCommand,
    host: Arc<dyn PlatformHost>,
    hooks: EditDialogHooks,
    on_closed: impl FnOnce(DialogOutcome, Option<SharedCommand>) + 'static,
) -> Result<(), slint::PlatformError> {
    let draft = match command_line(&cmd).and_then(|l| if_image_draft_from_line(&l)) {
        Some(d) => d,
        None => {
            on_closed(DialogOutcome::Cancelled, None);
            return Ok(());
        }
    };
    let image_bytes = Rc::new(RefCell::new(draft.image_bytes.clone()));
    let stored_similarity = draft.stored_similarity;
    let stored_region = draft.region.stored_rect;
    let form = EditIfImageForm::new()?;
    crate::bind_chrome_dark!(form);
    draft.apply_to_form(&form);
    let session = new_session(on_closed);
    let hooks = hooks_with_prevent_close(hooks, &session);
    {
        let weak = form.as_weak();
        let session = session.clone();
        let hooks = hooks.clone();
        let image_bytes = Rc::clone(&image_bytes);
        form.on_ok_pressed(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if session_finished(&session) {
                    return;
                }
                let Some(f) = weak.upgrade() else {
                    return;
                };
                if let Some(md) = &hooks.mark_dirty {
                    md();
                }
                let mut d = IfImageDraft::from_form(&f);
                d.image_bytes = image_bytes.borrow().clone();
                d.stored_similarity = stored_similarity;
                d.region.stored_rect = stored_region;
                match d.build() {
                    Ok(cmd) => {
                        finish_dialog(
                            &weak,
                            &session,
                            DialogOutcome::Confirmed,
                            Some(mcr::shared_command(cmd)),
                        );
                    }
                    Err(reject) => {
                        let _ = take_prevent_close(&session);
                        notify_reject_focus(&f, &hooks, &reject);
                    }
                }
            })
        });
    }
    {
        let weak = form.as_weak();
        let session = session.clone();
        form.on_cancel_pressed(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if weak.upgrade().is_some() {
                    finish_dialog(&weak, &session, DialogOutcome::Cancelled, None);
                }
            })
        });
    }
    {
        let weak = form.as_weak();
        let host = host.clone();
        let hooks = hooks.clone();
        let image_bytes = Rc::clone(&image_bytes);
        let cmd = cmd.clone();
        let session = session.clone();
        form.on_test_pressed(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if session_finished(&session) {
                    return;
                }
                let Some(f) = weak.upgrade() else {
                    return;
                };
                // `btnTest_Click`: `SaveCommand()` writes the draft onto the
                // LIVE command, then `EvaluateCondition()` runs on the
                // effective fields — a rejected save still evaluates the
                // stored (old) values, exactly like the specified.
                notify_test_eval(
                    &hooks,
                    || {
                        let mut d = IfImageDraft::from_form(&f);
                        d.image_bytes = image_bytes.borrow().clone();
                        d.test(&cmd, &*host, &hooks, &f)
                    },
                    |h, result| notify_test_option(h, result),
                );
            })
        });
    }
    {
        let weak = form.as_weak();
        let hooks = hooks.clone();
        let session = session.clone();
        form.on_help_pressed(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if session_finished(&session) {
                    return;
                }
                if weak.upgrade().is_some() {
                    notify_request(
                        &hooks,
                        NotifyRequest::titled(IF_HELP_MESSAGE, "IF statements tip"),
                    );
                }
            })
        });
    }
    {
        let weak = form.as_weak();
        let host = host.clone();
        let image_bytes = Rc::clone(&image_bytes);
        let set_main_hidden = hooks.set_main_hidden.clone();
        let session = session.clone();
        form.on_capture_image(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if session_finished(&session) {
                    return;
                }
                let Some(f) = weak.upgrade() else {
                    return;
                };
                let weak2 = f.as_weak();
                let session2 = session.clone();
                let image_bytes2 = Rc::clone(&image_bytes);
                let host2 = host.clone();
                let host3 = host.clone();
                if let Err(e) = open_region_overlay(
                    &host2,
                    set_main_hidden.clone(),
                    dialog_hide_setter!(&f, &session),
                    move |rect| {
                        if session_finished(&session2) {
                            return;
                        }
                        let bytes = capture_image_bytes(&*host3, rect);
                        if bytes.is_some() {
                            *image_bytes2.borrow_mut() = bytes.clone();
                        }
                        if let Some(f) = weak2.upgrade() {
                            IfImageDraft::from_form(&f).apply_capture_to_form(&f, bytes);
                        }
                    },
                ) {
                    crate::dialog_shell::report_dialog_failure("open region capture", &e);
                }
            })
        });
    }
    {
        let weak = form.as_weak();
        let host = host.clone();
        let set_main_hidden = hooks.set_main_hidden.clone();
        let session = session.clone();
        form.on_capture_rect(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if session_finished(&session) {
                    return;
                }
                let Some(f) = weak.upgrade() else {
                    return;
                };
                let weak2 = f.as_weak();
                let session2 = session.clone();
                let host2 = host.clone();
                if let Err(e) = open_region_overlay(
                    &host2,
                    set_main_hidden.clone(),
                    dialog_hide_setter!(&f, &session),
                    move |rect| {
                        if session_finished(&session2) {
                            return;
                        }
                        if let Some(f) = weak2.upgrade() {
                            let mut region = ImageRegionFields::default();
                            region.apply_capture(rect);
                            f.set_left_text(region.left_text.as_str().into());
                            f.set_top_text(region.top_text.as_str().into());
                            f.set_width_text(region.width_text.as_str().into());
                            f.set_height_text(region.height_text.as_str().into());
                        }
                    },
                ) {
                    crate::dialog_shell::report_dialog_failure("open region capture", &e);
                }
            })
        });
    }
    {
        // Native window close (traffic-light X / WM_CLOSE) — C#'s
        // non-client close yielded DialogResult.Cancel; route it
        // through the same finish path.
        let weak = form.as_weak();
        let session = session.clone();
        form.window().on_close_requested(move || {
            crate::dialog_shell::guard_dialog_action_close(|| {
                if weak.upgrade().is_none() {
                    return slint::CloseRequestResponse::HideWindow;
                }
                // `OnClosing` `e.Cancel = PreventFormClose` — an armed
                // latch keeps the window up for exactly one attempt.
                if finish_dialog(&weak, &session, DialogOutcome::Cancelled, None) {
                    slint::CloseRequestResponse::HideWindow
                } else {
                    slint::CloseRequestResponse::KeepWindowShown
                }
            })
        });
    }
    crate::dialog_shell::show_centered(&form)?;
    // BaseEditIfForm leaves `ActiveControl` on btnOk.
    form.invoke_focus_primary();
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use openrecorder_engine::backends::MockHost;
    use openrecorder_engine::MacroCommand;

    fn bmp_bytes(rgb: &[(u8, u8, u8)], w: u32, h: u32) -> Vec<u8> {
        let raw: Vec<u8> = rgb.iter().flat_map(|&(r, g, b)| [r, g, b]).collect();
        let img = image::RgbImage::from_raw(w, h, raw).unwrap();
        let mut buf = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut buf, image::ImageFormat::Bmp)
            .unwrap();
        buf.into_inner()
    }

    // -- capture-picker parent hide/show -------------------------------------

    /// Regression: the hide setter must retain the edit form while a
    /// capture picker hides it. With a weak-only setter, `hide()`
    /// dropped the component, the restore never re-showed the dialog,
    /// and `pending_dialog` wedged the main window (Help > About dead
    /// after closing the color picker). A stand-in handle pins the
    /// retention contract headlessly.
    #[test]
    fn retained_hide_setter_keeps_form_alive_while_hidden() {
        let form = Rc::new(Cell::new(0));
        let weak = Rc::downgrade(&form);
        let setter = retained_hide_setter(
            form.clone(),
            |f: &Rc<Cell<i32>>| f.set(-1),
            |f: &Rc<Cell<i32>>| f.set(1),
        );
        // The opener's own handle goes away (only weak callback
        // handles remain in production) — the setter alone must keep
        // the form alive across the hidden interval.
        drop(form);
        setter(true);
        assert_eq!(weak.upgrade().map(|f| f.get()), Some(-1));
        setter(false);
        assert_eq!(weak.upgrade().map(|f| f.get()), Some(1));
        // Released with the setter (picker closed, form shown again).
        drop(setter);
        assert!(weak.upgrade().is_none());
    }

    // -- colour helpers ------------------------------------------------------

    #[test]
    fn color_hex_roundtrip() {
        assert_eq!(parse_color_hex("FF8000"), Some(0xFF8000));
        assert_eq!(parse_color_hex("ff8000"), Some(0xFF8000));
        assert_eq!(parse_color_hex("  FF8000 "), Some(0xFF8000));
        assert_eq!(parse_color_hex(""), None);
        assert_eq!(parse_color_hex("   "), None);
        assert_eq!(parse_color_hex("GGGGGG"), None);
        assert_eq!(parse_color_hex("0xFF8000"), Some(0xFF8000)); // Convert.ToUInt32(_,16) accepts 0x
        assert_eq!(parse_color_hex("0x"), None);
        assert_eq!(parse_color_hex("-FF8000"), None);
        assert_eq!(parse_color_hex("100000000"), None); // > u32
                                                        // Convert.ToUInt32(_,16) accepts ANY 1-8 hex digits — "FFF" is
                                                        // 0x00000FFF, not a format error (only the swatch's len==6
                                                        // TextChanged gate is stricter).
        assert_eq!(parse_color_hex("FFF"), Some(0xFFF));
        assert_eq!(parse_color_hex("1"), Some(1));
        assert_eq!(parse_color_hex("FFFFFFFF"), None); // > 0xRRGGBB, never matches
        assert_eq!(parse_color_hex("1FF800000"), None); // 9 digits > u32
        assert_eq!(format_color_hex(0xFF8000), "FF8000");
        assert_eq!(format_color_hex(0), "000000");
        assert_eq!(format_color_hex(0xABC), "000ABC");
    }

    #[test]
    fn color_hex_rejects_beyond_rrggbb() {
        // >0xFFFFFF can never equal a 0xRRGGBB pixel; the swatch masks
        // it, so accepting it silently stores a never-matching colour.
        assert_eq!(parse_color_hex("FFFFFF"), Some(0xFF_FFFF));
        assert_eq!(parse_color_hex("1FF8000"), None);
        assert_eq!(parse_color_hex("FFFFFFFF"), None);
        assert_eq!(parse_color_hex("0x1000000"), None);
    }

    #[test]
    fn swatch_textchange_quirk() {
        // len != 6 -> untouched (None); len == 6 but bad -> untouched.
        assert!(rgb_swatch("FF800").is_none());
        assert!(rgb_swatch("FF80000").is_none());
        assert!(rgb_swatch("GGGGGG").is_none());
        let c = rgb_swatch("FF8000").unwrap();
        assert_eq!(c.red(), 255);
        assert_eq!(c.green(), 128);
        assert_eq!(c.blue(), 0);
    }

    // -- PixelSearchDraft ----------------------------------------------------

    #[test]
    fn pixel_search_load_apply_roundtrip() {
        let cmd = FindPixelCommand {
            color: 0xFF8000,
            foreground_window_only: true,
            search_in_rect: true,
            rectangle_to_search_in: Rect::new(10, 20, 300, 400),
        };
        let d = PixelSearchDraft::load_find_pixel(&cmd);
        assert_eq!(d.rgb_text, "FF8000");
        assert!(d.search_in && d.search_rect);
        assert_eq!(d.top_text, "20");
        assert_eq!(d.left_text, "10");
        assert_eq!(d.bottom_text, "400");
        assert_eq!(d.right_text, "300");

        let mut out = FindPixelCommand {
            color: 0,
            foreground_window_only: false,
            search_in_rect: false,
            rectangle_to_search_in: Rect::EMPTY,
        };
        d.apply_to_find_pixel(&mut out).unwrap();
        assert_eq!(out.color, 0xFF8000);
        assert!(out.foreground_window_only && out.search_in_rect);
        assert_eq!(out.rectangle_to_search_in, Rect::new(10, 20, 300, 400));
    }

    #[test]
    fn pixel_search_apply_writes_rect_even_when_unchecked() {
        let d = PixelSearchDraft {
            rgb_text: "00FF00".into(),
            search_in: false,
            search_rect: false,
            top_text: "1".into(),
            left_text: "2".into(),
            bottom_text: "30".into(),
            right_text: "40".into(),
            ..Default::default()
        };
        let mut cmd = IfPixelFoundCommand {
            color: 0,
            foreground_window_only: false,
            search_in_rect: false,
            rectangle_to_search_in: Rect::EMPTY,
        };
        d.apply_to_if_pixel_found(&mut cmd).unwrap();
        assert!(!cmd.search_in_rect);
        assert_eq!(cmd.rectangle_to_search_in, Rect::new(2, 1, 40, 30));
        assert_eq!(cmd.color, 0x00FF00);
    }

    #[test]
    fn pixel_search_invalid_color_rejected() {
        let mut d = PixelSearchDraft {
            rgb_text: "".into(),
            ..Default::default()
        };
        let mut cmd = FindPixelCommand {
            color: 0x123,
            foreground_window_only: false,
            search_in_rect: false,
            rectangle_to_search_in: Rect::EMPTY,
        };
        let invalid_color = Err(DialogReject::MessageFocused {
            text: INVALID_COLOR_MESSAGE,
            focus: "rgb",
        });
        assert_eq!(d.apply_to_find_pixel(&mut cmd), invalid_color);
        assert_eq!(cmd.color, 0x123); // untouched like PreventFormClose
        d.rgb_text = "nothex".into();
        assert_eq!(d.apply_to_find_pixel(&mut cmd), invalid_color);
    }

    #[test]
    fn pixel_search_updown_preserves_and_rejects() {
        // E2: multi-monitor edges (negative / >10000) round-trip
        // instead of clamping to the designer 0..=10000. (Ordered
        // edges: an enabled inverted rect rejects — see
        // `pixel_search_enabled_rect_must_not_be_inverted`.)
        let mut d = PixelSearchDraft {
            rgb_text: "FFFFFF".into(),
            search_rect: true,
            top_text: "-5000".into(),
            left_text: "-1920".into(),
            bottom_text: "99999".into(),
            right_text: "42".into(),
            ..Default::default()
        };
        assert_eq!(d.rect(), Ok(Rect::new(-1920, -5000, 42, 99_999)));
        // Unparseable enabled field rejects instead of silently
        // writing 0 (the old silent-0 fallback).
        d.bottom_text = "abc".into();
        assert_eq!(d.rect(), Err(DialogReject::InvalidNumber("Bottom")));
        d.bottom_text = "".into();
        assert_eq!(d.rect(), Err(DialogReject::InvalidNumber("Bottom")));
        // Same text with the rect group disabled must not wedge OK
        // (E4 principle) — lenient fallback for the disabled group.
        d.search_rect = false;
        assert_eq!(d.rect(), Ok(Rect::new(-1920, -5000, 42, 0)));
    }

    #[test]
    fn pixel_search_enabled_rect_must_not_be_inverted() {
        // Playback treats Right/Bottom as the LAST scanned pixel
        // (inclusive edges), so equal edges scan a real single
        // column/row/pixel and must save; only inverted edges scan
        // no pixels and could never match, with no hint why.
        for (top, left, bottom, right) in [("50", "10", "10", "50"), ("10", "50", "50", "10")] {
            let d = PixelSearchDraft {
                rgb_text: "FFFFFF".into(),
                search_rect: true,
                top_text: top.into(),
                left_text: left.into(),
                bottom_text: bottom.into(),
                right_text: right.into(),
                ..Default::default()
            };
            assert_eq!(
                d.rect(),
                Err(DialogReject::Message(INVALID_RECT_MESSAGE)),
                "rect T{top} L{left} B{bottom} R{right} must reject"
            );
            // Unchecked, the same edges still write through the
            // lenient disabled-group path (stored-rect semantics).
            let mut d = d.clone();
            d.search_rect = false;
            assert!(d.rect().is_ok());
        }
        // Equal edges are a real search area under the inclusive
        // playback scan: a single pixel, a single row, a single
        // column (and the fresh-insert all-zero rect is pixel 0,0).
        for (top, left, bottom, right, rect) in [
            ("0", "0", "0", "0", Rect::new(0, 0, 0, 0)),
            ("10", "10", "10", "10", Rect::new(10, 10, 10, 10)),
            ("10", "10", "10", "50", Rect::new(10, 10, 50, 10)),
            ("10", "10", "50", "10", Rect::new(10, 10, 10, 50)),
            ("10", "10", "11", "11", Rect::new(10, 10, 11, 11)),
        ] {
            let d = PixelSearchDraft {
                rgb_text: "FFFFFF".into(),
                search_rect: true,
                top_text: top.into(),
                left_text: left.into(),
                bottom_text: bottom.into(),
                right_text: right.into(),
                ..Default::default()
            };
            assert_eq!(d.rect(), Ok(rect), "rect T{top} L{left} B{bottom} R{right}");
        }
    }

    #[test]
    fn pixel_search_disabled_rect_garbage_keeps_stored_edges() {
        // Type garbage in the rect group, uncheck `cbRectangle` (fields
        // disabled), press OK: the rect is still written unconditionally,
        // so the unparseable edges must fall back to the STORED rect —
        // not 0 (the old lenient fallback silently zeroed them, unlike
        // the Mouse/MoveWnd disabled-field keep-previous rule).
        let stored = Rect::new(60, 50, 210, 200);
        let mut d = PixelSearchDraft::load_find_pixel(&FindPixelCommand {
            color: 0xFF,
            foreground_window_only: false,
            search_in_rect: true,
            rectangle_to_search_in: stored,
        });
        d.search_rect = false;
        d.left_text = "abc".into();
        d.top_text = "".into();
        // Parseable disabled edges still write through.
        d.right_text = "300".into();
        assert_eq!(d.rect(), Ok(Rect::new(60, 50, 300, 200)));
        let built = d.build_find_pixel().unwrap();
        assert_eq!(built.rectangle_to_search_in, Rect::new(60, 50, 300, 200));
        assert!(!built.search_in_rect);

        // Live-command path (btnTest / apply_to): a from_form draft has
        // no stored_rect, so the command's current rect is the fallback.
        let mut d2 = d.clone();
        d2.stored_rect = Rect::EMPTY;
        let mut cmd = IfPixelFoundCommand {
            color: 0,
            foreground_window_only: false,
            search_in_rect: true,
            rectangle_to_search_in: stored,
        };
        d2.apply_to_if_pixel_found(&mut cmd).unwrap();
        assert_eq!(cmd.rectangle_to_search_in, Rect::new(60, 50, 300, 200));
        let mut cmd2 = IfPixelFoundCommand {
            color: 0,
            foreground_window_only: false,
            search_in_rect: true,
            rectangle_to_search_in: stored,
        };
        d2.apply_if_pixel_found(&mut cmd2).unwrap();
        assert_eq!(cmd2.rectangle_to_search_in, Rect::new(60, 50, 300, 200));

        // Enabled group still rejects garbage (no silent fallback).
        d.search_rect = true;
        assert_eq!(d.rect(), Err(DialogReject::InvalidNumber("Left")));
    }

    #[test]
    fn updown_value_numericupdown_semantics() {
        // `updown_value` = NumericUpDown.Value read-back: `decimal.Parse`
        // (`,` group separators ok, exponent/NaN rejected), `.trunc()`
        // toward zero like `(int)numX.Value`, then Minimum/Maximum
        // clamp. Unparseable text REJECTS (E2) instead of the old
        // silent fallback to 0.
        assert_eq!(updown_value("42", 0, 100, "F"), Ok(42));
        assert_eq!(updown_value("12.9", 0, 100, "F"), Ok(12));
        assert_eq!(updown_value("-12.9", -100, 100, "F"), Ok(-12));
        assert_eq!(updown_value("1,234", 0, 10_000, "F"), Ok(1234));
        assert_eq!(
            updown_value("abc", 0, 100, "F"),
            Err(DialogReject::InvalidNumber("F"))
        );
        assert_eq!(
            updown_value("", 0, 100, "F"),
            Err(DialogReject::InvalidNumber("F"))
        );
        // decimal.Parse rejects exponents.
        assert_eq!(
            updown_value("1e3", 0, 10_000, "F"),
            Err(DialogReject::InvalidNumber("F"))
        );
        assert_eq!(updown_value("999", 0, 100, "F"), Ok(100));
        assert_eq!(updown_value("-999", -100, 100, "F"), Ok(-100));
    }

    #[test]
    fn pixel_search_out_of_range_load_verbatim_ok_preserves() {
        // The specified `NumericUpDown.Value = <stored>` setter THROWS
        // on out-of-designer-range `.mcr` rect values and the dialog
        // fails to open; this implementation keeps the raw text on
        // load and (E2) preserves it on OK within ±100000 instead of
        // silently clamping to 0..=10000.
        // Rect file/edge order: Rect::new(left, top, right, bottom).
        let cmd = FindPixelCommand {
            color: 0xFF8000,
            foreground_window_only: false,
            search_in_rect: true,
            rectangle_to_search_in: Rect::new(-5, 20_000, 50, 30_000),
        };
        let d = PixelSearchDraft::load_find_pixel(&cmd);
        // Load is verbatim — no clamp until `rect()` runs on OK.
        assert_eq!(d.left_text, "-5");
        assert_eq!(d.top_text, "20000");
        assert_eq!(d.right_text, "50");
        assert_eq!(d.bottom_text, "30000");

        let mut out = FindPixelCommand {
            color: 0,
            foreground_window_only: false,
            search_in_rect: false,
            rectangle_to_search_in: Rect::EMPTY,
        };
        d.apply_to_find_pixel(&mut out).unwrap();
        // OK writes the stored rect back verbatim (E2) — no silent
        // .mcr rewrite of -5/20000/30000.
        assert_eq!(
            out.rectangle_to_search_in,
            Rect::new(-5, 20_000, 50, 30_000)
        );
    }

    #[test]
    fn pixel_search_rect_capture_writeback() {
        let mut d = PixelSearchDraft::default();
        // C# writes Top/Bottom/Left/Right — Bottom/Right are exclusive.
        d.apply_rect_capture(Rect::new(5, 6, 105, 66));
        assert_eq!(d.top_text, "6");
        assert_eq!(d.bottom_text, "66");
        assert_eq!(d.left_text, "5");
        assert_eq!(d.right_text, "105");
    }

    #[test]
    fn pixel_search_from_line_decimal_color() {
        // to_line writes DECIMAL colour + T:L:B:R order.
        let line = "FIND PIXEL : 16711680 : 1 : 1 : 100 : 200 : 300 : 400";
        let d = pixel_search_draft_from_line(line).unwrap();
        assert_eq!(d.rgb_text, "FF0000"); // 16711680 = 0xFF0000
        assert!(d.search_in && d.search_rect);
        assert_eq!(d.top_text, "100");
        assert_eq!(d.left_text, "200");
        assert_eq!(d.bottom_text, "300");
        assert_eq!(d.right_text, "400");

        let line2 = "IF PIXEL FOUND : 255 : 0 : 0 : 0 : 0 : 0 : 0";
        let d2 = pixel_search_draft_from_line(line2).unwrap();
        assert_eq!(d2.rgb_text, "0000FF");
        assert!(!d2.search_in && !d2.search_rect);
        assert!(pixel_search_draft_from_line("MOUSE : x").is_none());
        // Signed-zero colour, as the engine's unsigned parse
        // accepts it; a nonzero negative still rejects.
        let d3 = pixel_search_draft_from_line("FIND PIXEL : -0 : 0 : 0").unwrap();
        assert_eq!(d3.rgb_text, "000000");
        assert!(pixel_search_draft_from_line("FIND PIXEL : -1 : 0 : 0").is_none());
        let d4 = if_pixel_color_draft_from_line("IF PIXEL COLOR EQUALS : 1 : 2 : -00 : 0").unwrap();
        assert_eq!(d4.rgb_text, "000000");
    }

    #[test]
    fn pixel_search_to_line_roundtrip() {
        let cmd = FindPixelCommand {
            color: 0x123456,
            foreground_window_only: true,
            search_in_rect: true,
            rectangle_to_search_in: Rect::new(1, 2, 3, 4),
        };
        let d = PixelSearchDraft::load_find_pixel(&cmd);
        assert_eq!(pixel_search_draft_from_line(&cmd.to_line()).unwrap(), d);
    }

    // -- IfPixelColorDraft ---------------------------------------------------

    #[test]
    fn if_pixel_color_roundtrip_and_r_prefix() {
        let cmd = IfPixelColorCommand {
            relative_coordinates: true,
            x: -50,
            y: 700,
            color: 0xABCDEF,
            not_equals: true,
        };
        let d = IfPixelColorDraft::load(&cmd);
        assert_eq!(d.rgb_text, "ABCDEF");
        assert!(d.relative_coords && d.not_equals);
        assert_eq!(d.x_text, "-50");

        let line = cmd.to_line();
        assert!(line.contains("R-50"), "line was {line}");
        let d2 = if_pixel_color_draft_from_line(&line).unwrap();
        assert!(d2.relative_coords);
        assert_eq!(d2.x_text, "-50");
        assert_eq!(d2.y_text, "700");
        assert_eq!(d2.rgb_text, "ABCDEF");
        assert!(d2.not_equals);
    }

    #[test]
    fn if_pixel_color_apply_order() {
        let d = IfPixelColorDraft {
            x_text: "10".into(),
            y_text: "20".into(),
            rgb_text: "0000FF".into(),
            relative_coords: false,
            not_equals: false,
            ..Default::default()
        };
        let mut cmd = IfPixelColorCommand {
            relative_coordinates: true,
            x: 9,
            y: 9,
            color: 1,
            not_equals: true,
        };
        d.apply_to(&mut cmd).unwrap();
        assert_eq!(cmd.x, 10);
        assert_eq!(cmd.y, 20);
        assert_eq!(cmd.color, 0x0000FF);
        assert!(!cmd.relative_coordinates);
        assert!(!cmd.not_equals);

        // colour gate: bad colour leaves everything untouched.
        let mut bad = d.clone();
        bad.rgb_text = "".into();
        let before = (cmd.x, cmd.y, cmd.color);
        assert_eq!(
            bad.apply_to(&mut cmd),
            Err(DialogReject::MessageFocused {
                text: INVALID_COLOR_MESSAGE,
                focus: "rgb",
            })
        );
        assert_eq!((cmd.x, cmd.y, cmd.color), before);
    }

    #[test]
    fn if_pixel_color_pick_writes_xyz() {
        let mut d = IfPixelColorDraft::default();
        d.apply_color_pick(CursorPixel {
            x: 321,
            y: 123,
            color: 0x102030,
        });
        assert_eq!(d.x_text, "321");
        assert_eq!(d.y_text, "123");
        assert_eq!(d.rgb_text, "102030");
    }

    #[test]
    fn if_pixel_color_load_swatch_syncs_stored_colour_beyond_rrggbb() {
        // A stored colour above 0xFFFFFF loads as 7-8 hex digits and
        // survives an untouched OK (preserved_color), so the load-time
        // swatch must show that colour's RGB bytes like the FIND
        // PIXEL / IF PIXEL FOUND dialogs do — not the form's white
        // default, which reads as a different (white) condition.
        let cmd = IfPixelColorCommand {
            relative_coordinates: false,
            x: 1,
            y: 2,
            color: 0x1FF_8000,
            not_equals: false,
        };
        let d = IfPixelColorDraft::load(&cmd);
        assert_eq!(d.rgb_text, "1FF8000");
        // Form creation needs a display backend; headless test runs
        // skip (the assertion runs under Xvfb / a real desktop).
        let Ok(form) = EditIfPixelForm::new() else {
            return;
        };
        d.apply_to_form(&form);
        let c = form.get_swatch_color();
        assert_eq!((c.red(), c.green(), c.blue()), (255, 128, 0));
    }

    #[test]
    fn if_pixel_color_xy_preserved_on_apply() {
        // `tbX`/`tbY` designer range is -10000..=10000 and
        // `numericUpDown.Value = <stored>` throws outside it; this
        // implementation stores raw text on load and preserves it on
        // OK within ±100000 (E2, multi-monitor coords).
        let cmd = IfPixelColorCommand {
            relative_coordinates: false,
            x: 50_000,
            y: -50_000,
            color: 0,
            not_equals: false,
        };
        let d = IfPixelColorDraft::load(&cmd);
        assert_eq!(d.x_text, "50000"); // verbatim on load
        assert_eq!(d.y_text, "-50000");

        let mut out = IfPixelColorCommand {
            relative_coordinates: false,
            x: 0,
            y: 0,
            color: 0,
            not_equals: false,
        };
        d.apply_to(&mut out).unwrap();
        assert_eq!(out.x, 50_000);
        assert_eq!(out.y, -50_000);

        // Free-text edges: fraction truncates; unparseable rejects
        // and leaves the command untouched (E2 silent-0 fix).
        let mut d2 = IfPixelColorDraft {
            rgb_text: "0000FF".into(),
            ..Default::default()
        };
        d2.x_text = "20000.9".into();
        d2.y_text = "abc".into();
        let mut out2 = IfPixelColorCommand {
            relative_coordinates: false,
            x: 7,
            y: 8,
            color: 0,
            not_equals: false,
        };
        assert_eq!(
            d2.apply_to(&mut out2),
            Err(DialogReject::InvalidNumber("Y"))
        );
        assert_eq!((out2.x, out2.y), (7, 8));
    }

    #[test]
    fn if_pixel_color_draft_r_prefix_divergence_from_engine() {
        // T9 / audit w4 §4.8: `if_pixel_color_draft_from_line` accepts an
        // `R` prefix on EITHER coordinate and ORs the flags, but the
        // engine parser honours `R` on X ONLY — C#
        // the specification checks `xs.StartsWith("R")` and then
        // blindly `Substring(1)`s BOTH fields (`command_parsers.rs::
        // pixel_xy`). Divergent inputs:
        //
        //  * `10 : R20` — draft parses (y=20, relative); the ENGINE
        //    rejects the line outright (`int.Parse("R20")` throws), so
        //    such a command can never reach the dialog via `.mcr` load.
        //  * `R10 : 20` — draft shows y=20; the engine's blind
        //    `ys.Substring(1)` parses y as `"0"` -> y=0. The draft is
        //    only ever fed `to_line()` output (which writes `R` on BOTH
        //    coords when relative), so this asymmetry is unreachable in
        //    the real open path — pinned here so it can't silently
        //    worsen.
        let d = if_pixel_color_draft_from_line("IF PIXEL COLOR EQUALS : 10 : R20 : 255 : 0")
            .expect("draft accepts R on Y");
        assert_eq!(d.x_text, "10");
        assert_eq!(d.y_text, "20");
        assert!(d.relative_coords);
        // Engine side: the same line FAILS to parse as a command.
        assert!(
            mcr::parse_command_string_auto("IF PIXEL COLOR EQUALS : 10 : R20 : 255 : 0").is_err()
        );

        let d2 =
            if_pixel_color_draft_from_line("IF PIXEL COLOR EQUALS : R10 : 20 : 255 : 0").unwrap();
        assert_eq!((d2.x_text.as_str(), d2.y_text.as_str()), ("10", "20"));
        assert!(d2.relative_coords);
        // Engine side: X loses `R`, Y loses its first char blindly ->
        // y parses "0".
        let parsed = mcr::parse_command_string_auto("IF PIXEL COLOR EQUALS : R10 : 20 : 255 : 0")
            .unwrap()
            .expect("engine parses the X-prefixed line");
        let guard = parsed.lock().unwrap_or_else(|e| e.into_inner());
        let Some(EditDialogFields::IfPixelColor(f)) = guard.edit_dialog_fields() else {
            panic!("expected IF PIXEL COLOR EQUALS");
        };
        assert!(f.relative_coordinates);
        assert_eq!((f.x, f.y), (10, 0)); // NOT (10, 20) like the draft shows
        drop(guard);

        // Canonical both-prefixed form agrees on both sides.
        let d3 =
            if_pixel_color_draft_from_line("IF PIXEL COLOR EQUALS : R10 : R20 : 255 : 0").unwrap();
        assert_eq!((d3.x_text.as_str(), d3.y_text.as_str()), ("10", "20"));
        assert!(d3.relative_coords);
        let parsed3 = mcr::parse_command_string_auto("IF PIXEL COLOR EQUALS : R10 : R20 : 255 : 0")
            .unwrap()
            .unwrap();
        let guard3 = parsed3.lock().unwrap_or_else(|e| e.into_inner());
        let Some(EditDialogFields::IfPixelColor(f3)) = guard3.edit_dialog_fields() else {
            panic!("expected IF PIXEL COLOR EQUALS");
        };
        assert_eq!((f3.x, f3.y), (10, 20));
    }

    // -- image drafts ---------------------------------------------------------

    fn test_bmp() -> Vec<u8> {
        // 2x2: two red, two blue pixels.
        bmp_bytes(&[(255, 0, 0), (255, 0, 0), (0, 0, 255), (0, 0, 255)], 2, 2)
    }

    #[test]
    fn image_region_fields_rect_order() {
        let f = ImageRegionFields {
            left_text: "10".into(),
            top_text: "20".into(),
            width_text: "30".into(),
            height_text: "40".into(),
            ..Default::default()
        };
        // SaveCommand: Rect(left, top, left+w, top+h) edges.
        assert_eq!(f.rect(), Ok(Rect::new(10, 20, 40, 60)));
        assert_eq!(
            ImageRegionFields::from_region_field("10;20;30;40"),
            Some(Rect::new(10, 20, 40, 60))
        );
        assert_eq!(ImageRegionFields::from_region_field(""), None);
        assert_eq!(ImageRegionFields::from_region_field("1;2;3"), None);
        assert_eq!(
            ImageRegionFields::to_region_field(Some(Rect::new(10, 20, 40, 60))),
            "10;20;30;40"
        );
        assert_eq!(ImageRegionFields::to_region_field(None), "");
    }

    #[test]
    fn image_region_zero_size_rejected() {
        // Specific-region mode with the fresh-insert 0 width/height
        // (or a negative size clamped to 0) searched an empty area
        // and could never contain the image.
        for (w, h) in [("0", "40"), ("30", "0"), ("0", "0"), ("-5", "40")] {
            let f = ImageRegionFields {
                left_text: "10".into(),
                top_text: "20".into(),
                width_text: w.into(),
                height_text: h.into(),
                ..Default::default()
            };
            assert_eq!(
                f.rect(),
                Err(DialogReject::Message(INVALID_REGION_SIZE_MESSAGE)),
                "region {w}x{h} must reject"
            );
        }
        let f = ImageRegionFields {
            left_text: "10".into(),
            top_text: "20".into(),
            width_text: "1".into(),
            height_text: "1".into(),
            ..Default::default()
        };
        assert_eq!(f.rect(), Ok(Rect::new(10, 20, 11, 21)));
    }

    #[test]
    fn image_region_preserved_similarity_kept_on_untouched_apply() {
        // Region L/T preserve multi-monitor values within ±100000 and
        // W/H within 0..=100000 (E2). A stored similarity outside
        // the 0..=100 designer range loads verbatim and survives an
        // untouched OK — playback's match tolerance is `1 +
        // similarity`, so clamping silently changed the condition.
        // Edited text still clamps to the designer range.
        let region = ImageRegionFields {
            left_text: "-10".into(),
            top_text: "5".into(),
            width_text: "60".into(),
            height_text: "19995".into(), // > 10000 designer max — preserved
            ..Default::default()
        };
        // rect() = Rect(left, top, left+w, top+h), values preserved.
        assert_eq!(region.rect(), Ok(Rect::new(-10, 5, 50, 20_000)));

        // FIND IMAGE: stored similarity clamps; region round-trips
        // verbatim through load into the OK write-back.
        let bytes = test_bmp();
        let cmd = FindImageCommand {
            image_bytes: Some(bytes.clone()),
            foreground_window_only: false,
            similarity: 150, // > numSimilarity max 100
            search_region: Some(Rect::new(-10, 5, 50, 20_000)),
        };
        let mut d = FindImageDraft::load(&cmd);
        assert_eq!(d.region_index, 2);
        assert_eq!(d.similarity_text, "150"); // verbatim on load
        assert_eq!(d.region.left_text, "-10");
        assert_eq!(d.region.height_text, "19995"); // 20000 - 5
        let mut out = FindImageCommand::default();
        d.apply_to(&mut out).unwrap();
        assert_eq!(out.similarity, 150, "untouched stored similarity kept");
        assert_eq!(out.search_region, Some(Rect::new(-10, 5, 50, 20_000)));

        // Edited similarity text clamps to the designer range.
        d.similarity_text = "151".into();
        let mut out2 = FindImageCommand::default();
        d.apply_to(&mut out2).unwrap();
        assert_eq!(out2.similarity, 100);
        d.similarity_text = "-7".into();
        let mut out2 = FindImageCommand::default();
        assert_eq!(
            d.apply_to(&mut out2),
            Err(DialogReject::InvalidNumber("Similarity"))
        );

        // IF IMAGE shares `ImageRegionFields` + `numSimilarity`.
        let cmd = IfImageCommand {
            image_bytes: Some(bytes),
            position_mouse_to_img: false,
            similarity: -3,
            not_found: false,
            search_region: Some(Rect::new(0, 0, 99_999, 5)),
        };
        let d = IfImageDraft::load(&cmd);
        assert_eq!(d.region_index, 1);
        assert_eq!(d.similarity_text, "-3");
        assert_eq!(d.region.width_text, "99999");
        let mut out = IfImageCommand {
            image_bytes: None,
            position_mouse_to_img: false,
            similarity: 0,
            not_found: false,
            search_region: None,
        };
        d.apply_to(&mut out).unwrap();
        assert_eq!(out.similarity, -3, "untouched stored similarity kept");
        assert_eq!(out.search_region, Some(Rect::new(0, 0, 99_999, 5)));
    }

    #[test]
    fn similarity_negative_or_sub_one_fraction_rejects_instead_of_zero() {
        // Similarity 0 is the deliberate near-exact tolerance, so
        // a typed negative clamping to 0 (or a fraction in (0, 1)
        // truncating to 0) silently tightened the match instead
        // of rejecting like garbage — in both image dialogs.
        // Explicit 0 still saves, fractions at or above 1 still
        // truncate, over-max still clamps, and an untouched
        // out-of-range stored similarity still survives.
        let bytes = test_bmp();
        let cmd = FindImageCommand {
            image_bytes: Some(bytes.clone()),
            foreground_window_only: false,
            similarity: 10,
            search_region: None,
        };
        for bad in ["-7", "0.5"] {
            let mut d = FindImageDraft::load(&cmd);
            d.similarity_text = bad.into();
            let mut out = FindImageCommand {
                image_bytes: Some(bytes.clone()),
                foreground_window_only: false,
                similarity: 10,
                search_region: None,
            };
            assert_eq!(
                d.apply_to(&mut out),
                Err(DialogReject::InvalidNumber("Similarity")),
                "input {bad:?}"
            );
            assert_eq!(out.similarity, 10);
        }
        let mut d = FindImageDraft::load(&cmd);
        d.similarity_text = "0".into();
        assert_eq!(d.build().unwrap().similarity, 0);
        d.similarity_text = "12.9".into();
        assert_eq!(d.build().unwrap().similarity, 12);
        d.similarity_text = "151".into();
        assert_eq!(d.build().unwrap().similarity, 100);

        let cmd = IfImageCommand {
            image_bytes: Some(bytes),
            position_mouse_to_img: false,
            similarity: -3,
            not_found: false,
            search_region: None,
        };
        // Untouched stored -3 survives; editing it to a different
        // negative rejects instead of clamping to 0.
        let mut d = IfImageDraft::load(&cmd);
        assert_eq!(d.build().unwrap().similarity, -3);
        d.similarity_text = "-7".into();
        assert_eq!(
            d.build().map(|c| c.similarity),
            Err(DialogReject::InvalidNumber("Similarity"))
        );
        d.similarity_text = "0.5".into();
        assert_eq!(
            d.build().map(|c| c.similarity),
            Err(DialogReject::InvalidNumber("Similarity"))
        );
    }

    #[test]
    fn if_dialogs_keep_out_of_range_stored_values_on_untouched_ok() {
        // Stored values past the dialog field ranges load verbatim
        // and playback uses them as stored; an OK that touches
        // nothing (or only another field) must not clamp them,
        // reject them, or trap the user into replacing them.
        // Edited text keeps the existing validation.
        let cmd = IfPixelColorCommand {
            relative_coordinates: false,
            x: 200_000,
            y: -200_000,
            color: 0xFFFF_FFFF,
            not_equals: true,
        };
        let d = IfPixelColorDraft::load(&cmd);
        assert_eq!(d.rgb_text, "FFFFFFFF");
        let built = d.build().unwrap();
        assert_eq!(
            (built.x, built.y, built.color),
            (200_000, -200_000, 0xFFFF_FFFF)
        );
        assert!(
            built.to_line().contains("4294967295"),
            "{}",
            built.to_line()
        );
        // The line loader (the live opener path) carries them too.
        let d = if_pixel_color_draft_from_line(&cmd.to_line()).unwrap();
        assert_eq!(d.build().unwrap().color, 0xFFFF_FFFF);
        // Editing X opts that field back into parse-and-clamp; the
        // untouched Y and colour still keep their stored values.
        let mut d = IfPixelColorDraft::load(&cmd);
        d.x_text = "100001".into();
        let built = d.build().unwrap();
        assert_eq!(
            (built.x, built.y, built.color),
            (100_000, -200_000, 0xFFFF_FFFF)
        );
        // A typed out-of-range colour with no such stored value
        // still rejects.
        let mut d = IfPixelColorDraft::load(&IfPixelColorCommand {
            relative_coordinates: false,
            x: 0,
            y: 0,
            color: 0,
            not_equals: false,
        });
        d.rgb_text = "FFFFFFFF".into();
        assert!(d.build().is_err());

        // IF PIXEL FOUND: out-of-bound, inverted stored rect plus an
        // out-of-range colour survive untouched; editing an edge
        // re-arms the inverted-rect rejection.
        let cmd = IfPixelFoundCommand {
            color: 0x1FF_0000,
            foreground_window_only: false,
            search_in_rect: true,
            rectangle_to_search_in: Rect::new(200_000, 50, -200_000, 10),
        };
        let mut d = PixelSearchDraft::load_if_pixel_found(&cmd);
        let built = d.build_if_pixel_found().unwrap();
        assert_eq!(built.color, 0x1FF_0000);
        assert_eq!(
            built.rectangle_to_search_in,
            Rect::new(200_000, 50, -200_000, 10)
        );
        d.left_text = "0".into();
        assert_eq!(
            d.build_if_pixel_found().err(),
            Some(DialogReject::Message(INVALID_RECT_MESSAGE))
        );

        // IF IMAGE: a stored region with a negative width survives
        // untouched; editing the width re-arms the size gate.
        let cmd = IfImageCommand {
            image_bytes: Some(test_bmp()),
            position_mouse_to_img: false,
            similarity: 5,
            not_found: false,
            search_region: Some(Rect::new(100, 10, 50, 60)),
        };
        let mut d = IfImageDraft::load(&cmd);
        assert_eq!(d.region.width_text, "-50");
        let built = d.build().unwrap();
        assert_eq!(built.search_region, Some(Rect::new(100, 10, 50, 60)));
        d.region.width_text = "0".into();
        assert_eq!(
            d.build().err(),
            Some(DialogReject::Message(INVALID_REGION_SIZE_MESSAGE))
        );
        d.region.width_text = "20".into();
        assert_eq!(
            d.build().unwrap().search_region,
            Some(Rect::new(100, 10, 120, 60))
        );
    }

    #[test]
    fn image_and_pixel_region_fields_preserved_per_field_on_partial_edit() {
        // Region/rect preservation must be per field, like the
        // similarity and IF PIXEL COLOR X/Y fields: editing one
        // field must not clamp (or reject on) untouched stored
        // fields outside the spin ranges, which the loader accepts
        // and playback uses as stored.
        // FIND IMAGE: edit only the height; the out-of-range left
        // edge keeps its stored value instead of clamping to the
        // coordinate bound (which also shifted the right edge).
        let cmd = FindImageCommand {
            image_bytes: Some(test_bmp()),
            foreground_window_only: false,
            similarity: 5,
            search_region: Some(Rect::new(200_000, 10, 250_000, 60)),
        };
        let mut d = find_image_draft_from_line(&cmd.to_line()).unwrap();
        d.region.height_text = "60".into();
        assert_eq!(
            d.build().unwrap().search_region,
            Some(Rect::new(200_000, 10, 250_000, 70))
        );
        // Editing the left field itself opts it back into
        // parse-and-clamp; the untouched width still writes through.
        d.region.left_text = "200001".into();
        assert_eq!(
            d.build().unwrap().search_region,
            Some(Rect::new(100_000, 10, 150_000, 70))
        );

        // IF IMAGE: a stored negative or zero width the user did
        // not touch must not wedge an edit to the height on the
        // size gate (the untouched width clamps to 0 first).
        for (stored, want) in [
            (Rect::new(100, 10, 50, 60), Rect::new(100, 10, 50, 70)),
            (Rect::new(10, 20, 10, 60), Rect::new(10, 20, 10, 80)),
        ] {
            let cmd = IfImageCommand {
                image_bytes: Some(test_bmp()),
                position_mouse_to_img: false,
                similarity: 5,
                not_found: false,
                search_region: Some(stored),
            };
            let mut d = IfImageDraft::load(&cmd);
            d.region.height_text = "60".into();
            assert_eq!(d.build().unwrap().search_region, Some(want));
            // The btnTest path (`from_form` draft, stored region
            // taken from the live command) preserves the same way.
            let mut d = IfImageDraft::load(&cmd);
            d.region.height_text = "60".into();
            d.region.stored_rect = None;
            d.stored_similarity = None;
            let mut live = IfImageCommand {
                image_bytes: Some(test_bmp()),
                position_mouse_to_img: false,
                similarity: 5,
                not_found: false,
                search_region: Some(stored),
            };
            d.apply(&mut live).unwrap();
            assert_eq!(live.search_region, Some(want));
        }

        // Extreme stored left edge plus an edited width wraps like
        // the loader's `L;T;W;H` edge math instead of overflowing.
        let cmd = FindImageCommand {
            image_bytes: Some(test_bmp()),
            foreground_window_only: false,
            similarity: 0,
            search_region: Some(Rect::new(i32::MAX - 10, 0, i32::MAX, 10)),
        };
        let mut d = FindImageDraft::load(&cmd);
        d.region.width_text = "20".into();
        assert_eq!(
            d.build().unwrap().search_region,
            Some(Rect::new(
                i32::MAX - 10,
                0,
                (i32::MAX - 10).wrapping_add(20),
                10
            ))
        );

        // FIND PIXEL / IF PIXEL FOUND share the rect group: edit
        // only the top edge; untouched out-of-range left/right
        // edges keep their stored values, enabled or disabled.
        for search_rect in [true, false] {
            let cmd = FindPixelCommand {
                color: 0xFF,
                foreground_window_only: false,
                search_in_rect: search_rect,
                rectangle_to_search_in: Rect::new(200_000, 10, 300_000, 60),
            };
            let mut d = PixelSearchDraft::load_find_pixel(&cmd);
            d.top_text = "20".into();
            assert_eq!(
                d.build_find_pixel().unwrap().rectangle_to_search_in,
                Rect::new(200_000, 20, 300_000, 60),
                "search_rect={search_rect}"
            );
        }
    }

    #[test]
    fn equivalent_spelling_of_stored_value_is_not_an_edit() {
        // Preservation keyed on the exact load spelling treated an
        // equivalent spelling of the stored value as an edit: a
        // padded/leading-zero similarity clamped to the field bound,
        // a lowercase out-of-range colour rejected outright, and a
        // "00" zero width wedged on the size gate — all while the
        // numeric value was identical to the stored one playback
        // honours. A genuinely different value still clamps/rejects.
        let cmd = FindImageCommand {
            image_bytes: Some(test_bmp()),
            foreground_window_only: false,
            similarity: 150,
            search_region: None,
        };
        let mut d = FindImageDraft::load(&cmd);
        d.similarity_text = " 0150 ".into();
        assert_eq!(d.build().unwrap().similarity, 150);
        d.similarity_text = "0151".into();
        assert_eq!(d.build().unwrap().similarity, 100);

        let cmd = IfPixelColorCommand {
            relative_coordinates: false,
            x: 200_000,
            y: 0,
            color: 0xFFFF_FFFF,
            not_equals: false,
        };
        let mut d = IfPixelColorDraft::load(&cmd);
        d.x_text = "200000 ".into();
        d.rgb_text = "ffffffff".into();
        let built = d.build().unwrap();
        assert_eq!((built.x, built.color), (200_000, 0xFFFF_FFFF));

        for search_rect in [true, false] {
            let cmd = FindPixelCommand {
                color: 0xFF,
                foreground_window_only: false,
                search_in_rect: search_rect,
                rectangle_to_search_in: Rect::new(200_000, 10, 300_000, 60),
            };
            let mut d = PixelSearchDraft::load_find_pixel(&cmd);
            d.left_text = "+200000".into();
            assert_eq!(
                d.build_find_pixel().unwrap().rectangle_to_search_in,
                Rect::new(200_000, 10, 300_000, 60),
                "search_rect={search_rect}"
            );
        }

        // Stored zero width respelled "00" keeps the size-gate
        // exemption; an edited negative size still rejects.
        let cmd = IfImageCommand {
            image_bytes: Some(test_bmp()),
            position_mouse_to_img: false,
            similarity: 5,
            not_found: false,
            search_region: Some(Rect::new(10, 20, 10, 60)),
        };
        let mut d = IfImageDraft::load(&cmd);
        d.region.width_text = "00".into();
        assert_eq!(
            d.build().unwrap().search_region,
            Some(Rect::new(10, 20, 10, 60))
        );
        d.region.width_text = "-5".into();
        assert_eq!(
            d.build().err(),
            Some(DialogReject::Message(INVALID_REGION_SIZE_MESSAGE))
        );
    }

    #[test]
    fn find_image_load_apply_roundtrip() {
        let bytes = test_bmp();
        let cmd = FindImageCommand {
            image_bytes: Some(bytes.clone()),
            foreground_window_only: false,
            similarity: 55,
            search_region: Some(Rect::new(5, 6, 35, 46)), // L;T;W;H = 5;6;30;40
        };
        let d = FindImageDraft::load(&cmd);
        assert_eq!(d.image_bytes, Some(bytes));
        assert_eq!(d.similarity_text, "55");
        assert_eq!(d.region_index, 2);
        assert_eq!(d.region.left_text, "5");
        assert_eq!(d.region.top_text, "6");
        assert_eq!(d.region.width_text, "30");
        assert_eq!(d.region.height_text, "40");

        let mut out = FindImageCommand::default();
        d.apply_to(&mut out).unwrap();
        assert_eq!(out.image_bytes, cmd.image_bytes);
        assert_eq!(out.similarity, 55);
        assert!(!out.foreground_window_only);
        assert_eq!(out.search_region, Some(Rect::new(5, 6, 35, 46)));
    }

    #[test]
    fn find_image_foreground_and_allscreen() {
        let bytes = test_bmp();
        let fg = FindImageCommand {
            image_bytes: Some(bytes.clone()),
            foreground_window_only: true,
            similarity: 0,
            search_region: None,
        };
        let d = FindImageDraft::load(&fg);
        assert_eq!(d.region_index, 1);
        let mut out = FindImageCommand::default();
        d.apply_to(&mut out).unwrap();
        assert!(out.foreground_window_only);
        assert_eq!(out.search_region, None);

        let all = FindImageCommand {
            image_bytes: Some(bytes),
            foreground_window_only: false,
            similarity: 0,
            search_region: None,
        };
        let d2 = FindImageDraft::load(&all);
        assert_eq!(d2.region_index, 0);
    }

    #[test]
    fn find_image_foreground_preserves_stored_region() {
        // Playback searches the foreground window when both are set,
        // so the region is inert — but opening the dialog and
        // pressing OK untouched must not silently delete it from
        // the file. Reloading stays in foreground mode.
        let bytes = test_bmp();
        let cmd = FindImageCommand {
            image_bytes: Some(bytes.clone()),
            foreground_window_only: true,
            similarity: 5,
            search_region: Some(Rect::new(10, 20, 110, 70)),
        };
        let d = FindImageDraft::load(&cmd);
        assert_eq!(d.region_index, 1);
        let mut out = FindImageCommand::default();
        d.apply_to(&mut out).unwrap();
        assert!(out.foreground_window_only);
        assert_eq!(out.search_region, Some(Rect::new(10, 20, 110, 70)));
        assert!(out.to_line().ends_with(" : 10;20;100;50"));
        assert_eq!(FindImageDraft::load(&out).region_index, 1);

        // The line loader (the live opener path) carries it too.
        let d = find_image_draft_from_line(&cmd.to_line()).unwrap();
        assert_eq!(d.region_index, 1);
        let mut out = FindImageCommand::default();
        d.apply_to(&mut out).unwrap();
        assert_eq!(out.search_region, Some(Rect::new(10, 20, 110, 70)));

        // Fresh foreground insert (zeroed fields) and garbage left
        // in the disabled fields save as no region, never a reject.
        for region in [
            ImageRegionFields::load(None),
            ImageRegionFields {
                left_text: "abc".into(),
                ..ImageRegionFields::load(Some(Rect::new(10, 20, 110, 70)))
            },
        ] {
            let d = FindImageDraft {
                image_bytes: Some(bytes.clone()),
                similarity_text: "0".into(),
                region_index: 1,
                region,
                ..Default::default()
            };
            let mut out = FindImageCommand::default();
            d.apply_to(&mut out).unwrap();
            assert!(out.foreground_window_only);
            assert_eq!(out.search_region, None);
        }

        // Whole-screen mode still drops the fields: a stored region
        // is what selects specific-region mode on reload, so
        // keeping it would flip the mode the user just chose.
        let d = FindImageDraft {
            image_bytes: Some(bytes),
            similarity_text: "0".into(),
            region_index: 0,
            region: ImageRegionFields::load(Some(Rect::new(10, 20, 110, 70))),
            ..Default::default()
        };
        let mut out = FindImageCommand::default();
        d.apply_to(&mut out).unwrap();
        assert!(!out.foreground_window_only);
        assert_eq!(out.search_region, None);
    }

    #[test]
    fn find_image_no_image_gate() {
        let mut d = FindImageDraft::default();
        let mut cmd = FindImageCommand::default();
        let no_image = Err(DialogReject::MessageFocused {
            text: NO_IMAGE_MESSAGE,
            focus: "capture",
        });
        assert_eq!(d.apply_to(&mut cmd), no_image);
        d.image_bytes = Some(b"not an image".to_vec());
        assert_eq!(d.apply_to(&mut cmd), no_image);
        // undecodable stored bytes load as "no image" like BytesToBitmap.
        let bad = FindImageCommand {
            image_bytes: Some(b"junk".to_vec()),
            ..Default::default()
        };
        assert!(FindImageDraft::load(&bad).image_bytes.is_none());
    }

    #[test]
    fn find_image_from_line_and_back() {
        let bytes = test_bmp();
        let b64 = openrecorder_engine::screen_match::get_bitmap_as_base64(&bytes);
        let cmd = FindImageCommand {
            image_bytes: Some(bytes.clone()),
            foreground_window_only: true,
            similarity: 12,
            search_region: None,
        };
        // to_line re-encodes canonical BMP -> decode back via from_base64.
        let d = find_image_draft_from_line(&cmd.to_line()).unwrap();
        assert_eq!(d.region_index, 1);
        assert_eq!(d.similarity_text, "12");
        assert!(d.image_bytes.is_some());
        assert!(screen_match::decode_to_rgb24(d.image_bytes.as_ref().unwrap()).is_some());
        let _ = b64;
    }

    #[test]
    fn if_image_draft_roundtrip() {
        let bytes = test_bmp();
        let cmd = IfImageCommand {
            image_bytes: Some(bytes.clone()),
            position_mouse_to_img: true,
            similarity: 7,
            not_found: true,
            search_region: Some(Rect::new(1, 2, 11, 22)),
        };
        let d = IfImageDraft::load(&cmd);
        assert!(d.position_mouse && d.not_found);
        assert_eq!(d.region_index, 1);
        assert_eq!(d.region.width_text, "10");
        assert_eq!(d.region.height_text, "20");

        let mut out = IfImageCommand {
            image_bytes: None,
            position_mouse_to_img: false,
            similarity: 0,
            not_found: false,
            search_region: None,
        };
        d.apply_to(&mut out).unwrap();
        assert_eq!(out.image_bytes, cmd.image_bytes);
        assert!(out.position_mouse_to_img && out.not_found);
        assert_eq!(out.similarity, 7);
        assert_eq!(out.search_region, Some(Rect::new(1, 2, 11, 22)));

        // to_line -> draft roundtrip.
        let d2 = if_image_draft_from_line(&out.to_line()).unwrap();
        assert!(d2.position_mouse && d2.not_found);
        assert_eq!(d2.region_index, 1);
        assert!(d2.image_bytes.is_some());
    }

    // -- capture flows --------------------------------------------------------

    #[test]
    fn capture_to_bmp_produces_decodable_bmp() {
        // 2x1 capture: red, green.
        let cap = ScreenCaptureRgb24 {
            width: 2,
            height: 1,
            rgb24: vec![255, 0, 0, 0, 255, 0],
        };
        let bytes = capture_to_bmp_bytes(&cap).unwrap();
        assert!(bytes.starts_with(b"BM"));
        let img = screen_match::decode_to_rgb24(&bytes).unwrap();
        assert_eq!((img.width, img.height), (2, 1));
        assert_eq!(&img.rgb24[..3], &[255, 0, 0]);
        assert_eq!(&img.rgb24[3..6], &[0, 255, 0]);
        // And the canonical base64 path accepts it.
        assert!(!openrecorder_engine::screen_match::get_bitmap_as_base64(&bytes).is_empty());
    }

    #[test]
    fn capture_image_bytes_empty_region_is_none() {
        let host = MockHost::new();
        assert!(capture_image_bytes(&host, Rect::new(0, 0, 0, 0)).is_none());
        assert!(capture_image_bytes(&host, Rect::new(5, 5, 4, 9)).is_none());
    }

    #[test]
    fn cancelled_or_failed_capture_keeps_previous_image_and_rect() {
        // Escape on the overlay (empty rect) and a failed capture
        // (permission denied / portal refusal -> `None` bytes) must
        // not destroy what the dialog already holds: previously the
        // image was wiped (OK then rejected "No image specified")
        // and the rect fields were zeroed.
        assert!(!overlay_selection_applies(Rect::EMPTY));
        assert!(!overlay_selection_applies(Rect::new(5, 5, 5, 9)));
        assert!(overlay_selection_applies(Rect::new(5, 5, 6, 9)));

        let mut find = FindImageDraft {
            image_bytes: Some(vec![1, 2, 3]),
            ..Default::default()
        };
        find.apply_image_capture(None);
        assert_eq!(find.image_bytes, Some(vec![1, 2, 3]));
        find.apply_image_capture(Some(vec![4, 5]));
        assert_eq!(find.image_bytes, Some(vec![4, 5]));

        let mut if_img = IfImageDraft {
            image_bytes: Some(vec![1, 2, 3]),
            ..Default::default()
        };
        if_img.apply_image_capture(None);
        assert_eq!(if_img.image_bytes, Some(vec![1, 2, 3]));

        let mut pixel = PixelSearchDraft::default();
        pixel.apply_rect_capture(Rect::new(5, 6, 105, 66));
        pixel.apply_rect_capture(Rect::EMPTY);
        assert_eq!(
            (
                pixel.left_text.as_str(),
                pixel.top_text.as_str(),
                pixel.right_text.as_str(),
                pixel.bottom_text.as_str()
            ),
            ("5", "6", "105", "66")
        );

        let mut region = ImageRegionFields::load(Some(Rect::new(5, 6, 105, 66)));
        region.apply_capture(Rect::EMPTY);
        assert_eq!(
            (
                region.left_text.as_str(),
                region.top_text.as_str(),
                region.width_text.as_str(),
                region.height_text.as_str()
            ),
            ("5", "6", "100", "60")
        );
    }

    #[test]
    fn capture_image_bytes_uses_cursor_park_and_returns_bmp() {
        let mut host = MockHost::new();
        host.screen_size = (100, 100);
        host.capture = Some(ScreenCaptureRgb24 {
            width: 4,
            height: 4,
            rgb24: vec![9u8; 4 * 4 * 3],
        });
        host.set_cursor_pos(50, 50); // inside region -> parked + restored
        let bytes = capture_image_bytes(&host, Rect::new(10, 10, 14, 14)).unwrap();
        assert!(bytes.starts_with(b"BM"));
        let names = host.call_names();
        assert!(names.contains(&"capture_screen_rgb24"));
        // cursor parked then restored (set_cursor_pos called twice).
        assert_eq!(names.iter().filter(|&&n| n == "set_cursor_pos").count(), 2);
    }

    #[test]
    fn overlay_rect_normalizes_edges() {
        let r = overlay_rect(10.0, 20.0, 30.0, 40.0, 1.0, true);
        assert_eq!(r, Rect::new(10, 20, 40, 60));
        // Physical-px engine coords (Windows / Linux X11) at 200% DPI:
        // logical drag coords scale back up to engine px. (This
        // returned the unscaled rect on Linux before the host-flag
        // fix — region select captured the top-left quarter.)
        let r = overlay_rect(10.0, 20.0, 30.0, 40.0, 2.0, true);
        assert_eq!(r, Rect::new(20, 40, 80, 120));
        // Logical-coordinate hosts (macOS points, Wayland portal)
        // never scale, whatever the window scale factor.
        let r = overlay_rect(10.0, 20.0, 30.0, 40.0, 2.0, false);
        assert_eq!(r, Rect::new(10, 20, 40, 60));
        assert_eq!(overlay_screen_logical(3840, 2.0, true), 1920.0);
        assert_eq!(overlay_screen_logical(1920, 2.0, false), 1920.0);
    }

    #[test]
    fn overlay_rect_at_adds_window_origin() {
        // Primary right of a secondary on Linux X11: overlay pinned
        // at (1920, 0), drag coords window-relative — the reported
        // rect must land on the primary, not the secondary.
        let origin = overlay_window_origin_engine(slint::PhysicalPosition::new(1920, 0), 1.0, true);
        assert_eq!(origin, (1920, 0));
        let r = overlay_rect_at(10.0, 20.0, 30.0, 40.0, 1.0, true, origin);
        assert_eq!(r, Rect::new(1930, 20, 1960, 60));
        // Physical host at 150% DPI: logical drag scales up, the
        // physical window origin adds verbatim.
        let r = overlay_rect_at(10.0, 20.0, 30.0, 40.0, 1.5, true, (1920, 100));
        assert_eq!(r, Rect::new(1935, 130, 1980, 190));
        // Logical host (macOS points): physical window position
        // converts back to points before adding.
        let origin =
            overlay_window_origin_engine(slint::PhysicalPosition::new(3840, 200), 2.0, false);
        assert_eq!(origin, (1920, 100));
        let r = overlay_rect_at(10.0, 20.0, 30.0, 40.0, 2.0, false, origin);
        assert_eq!(r, Rect::new(1930, 120, 1960, 160));
        // Origin (0,0) is exactly the old overlay_rect behaviour.
        assert_eq!(
            overlay_rect_at(10.0, 20.0, 30.0, 40.0, 2.0, true, (0, 0)),
            overlay_rect(10.0, 20.0, 30.0, 40.0, 2.0, true)
        );
    }

    // -- cursor pixel / colour picker ----------------------------------------

    #[test]
    fn sample_cursor_pixel_reads_host() {
        let mut host = MockHost::new();
        host.set_cursor_pos(7, 8);
        host.pixel_rgb = Some(0x804020);
        let p = sample_cursor_pixel(&host).unwrap();
        assert_eq!((p.x, p.y, p.color), (7, 8, 0x804020));

        let empty = MockHost::new();
        assert!(sample_cursor_pixel(&empty).is_none());
    }

    #[test]
    fn sample_cursor_pixel_unreadable_pixel_is_no_pick_not_magenta() {
        // Cursor position known but the pixel read fails (capture
        // denied/failed on the capture-based backends): no pick, so
        // F2 / the colour picker leave the fields alone instead of
        // writing the CLR_INVALID magenta FF00FF into the macro.
        let mut host = MockHost::new();
        host.set_cursor_pos(7, 8);
        host.pixel_rgb = None;
        assert!(sample_cursor_pixel(&host).is_none());

        // A genuinely magenta pixel still picks as FF00FF.
        host.pixel_rgb = Some(0xFF00FF);
        let p = sample_cursor_pixel(&host).unwrap();
        assert_eq!((p.x, p.y, p.color), (7, 8, 0xFF00FF));
    }

    // -- eval_condition (btnTest) --------------------------------------------

    #[test]
    fn eval_if_pixel_color_matches_and_not_equals() {
        let mut host = MockHost::new();
        host.pixel_rgb = Some(0x102030);
        let cmd = IfPixelColorCommand {
            relative_coordinates: false,
            x: 1,
            y: 2,
            color: 0x102030,
            not_equals: false,
        };
        assert!(cmd.eval_condition(&host));
        // not-equals variant
        let cmd2 = IfPixelColorCommand {
            relative_coordinates: false,
            x: 1,
            y: 2,
            color: 0x102030,
            not_equals: true,
        };
        assert!(!cmd2.eval_condition(&host));
        // no pixel -> false
        let empty = MockHost::new();
        assert!(!IfPixelColorCommand {
            relative_coordinates: false,
            x: 0,
            y: 0,
            color: 0,
            not_equals: false,
        }
        .eval_condition(&empty));
    }

    #[test]
    fn eval_if_pixel_found_uses_find_pixel() {
        let mut host = MockHost::new();
        host.screen_size = (4, 4);
        // all pixels 0x112233 except (1,1) = 0xFF0000.
        let mut rgb = [0x11u8, 0x22, 0x33].repeat(16);
        let i = ((4 + 1) * 3) as usize;
        rgb[i] = 0xFF;
        rgb[i + 1] = 0;
        rgb[i + 2] = 0;
        host.capture = Some(ScreenCaptureRgb24 {
            width: 4,
            height: 4,
            rgb24: rgb,
        });
        let cmd = IfPixelFoundCommand {
            color: 0xFF0000,
            foreground_window_only: false,
            search_in_rect: false,
            rectangle_to_search_in: Rect::EMPTY,
        };
        assert!(cmd.eval_condition(&host));
        let miss = IfPixelFoundCommand {
            color: 0x00FF00,
            ..cmd
        };
        assert!(!miss.eval_condition(&host));
    }

    #[test]
    fn eval_if_image_found_and_not_found() {
        let mut host = MockHost::new();
        host.screen_size = (2, 2);
        // 2x2 all red — the needle is a 1x1 red bmp.
        let needle = bmp_bytes(&[(255, 0, 0)], 1, 1);
        host.capture = Some(ScreenCaptureRgb24 {
            width: 2,
            height: 2,
            rgb24: [255, 0, 0].repeat(4),
        });
        let cmd = IfImageCommand {
            image_bytes: Some(needle),
            position_mouse_to_img: false,
            similarity: 0,
            not_found: false,
            search_region: None,
        };
        assert!(cmd.eval_condition(&host));
        let nf = IfImageCommand {
            image_bytes: Some(bmp_bytes(&[(0, 255, 0)], 1, 1)),
            position_mouse_to_img: false,
            similarity: 0,
            not_found: true,
            search_region: None,
        };
        assert!(nf.eval_condition(&host));
        // no image -> `EvaluateCondition` captures first, then
        // dereferences `ImageToFind` unconditionally: NRE ->
        // `btnTest_Click` catch -> "Error. Could not test the IF
        // command." This implementation can't NRE, so `eval_condition` performs
        // the same capture side-effects and returns `not_found` like
        // the playback `evaluate` path (documented robustness
        // deviation — cross-platform design returns NOTFound before capturing).
        let none_img = IfImageCommand {
            image_bytes: None,
            position_mouse_to_img: false,
            similarity: 0,
            not_found: true,
            search_region: None,
        };
        assert!(none_img.eval_condition(&host));
    }

    /// The region overlay is a bare Window (no DialogWindow chrome),
    /// so it needs the shared chrome-* props, the bind call, and
    /// gated colours of its own — otherwise it stays pale
    /// yellow/black under a high-contrast theme.
    #[test]
    fn image_overlay_follows_high_contrast_palette() {
        let slint = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("ui/dialogs/misc_image_overlay.slint"),
        )
        .unwrap();
        for needle in [
            "chrome-high-contrast ? root.chrome-client-hc-window : #ffffc0",
            "chrome-high-contrast ? root.chrome-client-hc-window-text : #000000",
            "chrome-high-contrast ? root.chrome-client-hc-highlight : #000000",
        ] {
            assert!(slint.contains(needle), "overlay missing gate: {needle}");
        }
        assert!(
            include_str!("dialogs_edit3.rs").contains("bind_chrome_dark!(overlay)"),
            "overlay must bind the live chrome theme"
        );
    }

    #[test]
    fn finished_session_blocks_queued_callbacks_but_reject_stays_live() {
        // The guard every OK/aux callback checks first: live until
        // the first close claims the session, finished ever after —
        // so a queued OK after Cancel cannot mark dirty, a queued
        // Test cannot write its draft onto the live command, and a
        // queued capture cannot hide the main window for a dialog
        // that no longer exists. A validation reject never claims
        // the session (the OK handler only calls `finish_dialog` on
        // `Ok`), so retrying stays possible.
        let session = Rc::new(RefCell::new(DialogSession {
            finished: false,
            on_closed: Some(Box::new(|_, _| {})),
            prevent_form_close: Rc::new(Cell::new(false)),
        }));
        assert!(!session_finished(&session));
        // Simulated rejected OK: no finish, still live for retry.
        assert!(!session_finished(&session));
        session.borrow_mut().finished = true;
        assert!(session_finished(&session));
        assert!(session_finished(&session));
    }

    /// Source pin (the callbacks need a live window): all five OK
    /// handlers check the finished flag before `mark_dirty`, the
    /// Test handlers before evaluating (which writes the draft onto
    /// the live command), and every auxiliary callback with effects
    /// outside the form (help, colour pick, F2 sample, rect/image
    /// capture) checks it too, as do the picker/overlay write-back
    /// closures and the capture restore that re-shows the dialog.
    /// Cancel/native-X need no extra guard — their only effect is
    /// `finish_dialog`, which is already single-shot. The RGB
    /// text-changed sync only touches the form's own swatch.
    #[test]
    fn batch3_close_paths_are_single_shot() {
        let src = include_str!("dialogs_edit3.rs");
        // Needles are concatenated so this test does not count itself.
        let entry_guard = concat!("if session_finished(&", "session) {");
        let writeback_guard = concat!("if session_finished(&", "session2) {");
        // 5 OK + 3 test + 3 help + 3 pick + 3 F2 + 4 capture-rect
        // + 2 capture-image entry guards, plus the restore guard in
        // the hide-setter macro.
        assert_eq!(src.matches(entry_guard).count(), 24);
        // 3 colour-pick + 4 rect + 2 image write-back closures.
        assert_eq!(src.matches(writeback_guard).count(), 9);
        let hide_setter = concat!("dialog_hide_setter!(&f, &", "session)");
        assert_eq!(src.matches(hide_setter).count(), 9);
        // Picker minimize/maximize and overlay drag-begin also stop
        // once their window's first exit claimed it.
        let aux_guard = concat!("if finished.", "get() {");
        assert_eq!(src.matches(aux_guard).count(), 3);
        // Each OK guard precedes its mark_dirty call.
        for chunk in src.split("form.on_ok_pressed").skip(1).take(5) {
            let guard = chunk.find("session_finished").expect("OK guard");
            let dirty = chunk.find("mark_dirty").expect("OK mark_dirty");
            assert!(guard < dirty, "OK guard must run before mark_dirty");
        }
        // Each Test guard precedes the draft evaluation.
        for chunk in src.split("form.on_test_pressed").skip(1).take(3) {
            let guard = chunk.find("session_finished").expect("Test guard");
            let eval = chunk.find("notify_test_eval").expect("Test eval");
            assert!(guard < eval, "Test guard must run before evaluation");
        }
    }
}
