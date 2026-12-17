//! Regression test for the FIND IMAGE empty/off-screen region fix:
//! `FindImageCommand.ProcessCommand` hands the UNCLAMPED region
//! rectangle to `GetScreenshotFromRect` unconditionally — the cursor-park
//! check, the possible 200 ms pause, the capture attempt AND the bitmap
//! search all run on the raw rect (the specified `CopyFromScreen`
//! operates in virtual-screen coordinates, so secondary-monitor regions
//! are searchable — w8-multimonitor F1 removed this implementation's primary-screen
//! clamp). Only a missing foreground window (`ForegroundWindowOnly` with
//! no fg window) skips the capture entirely.
//!
//! Before the fix, `image_search_region` returning `None` for an empty
//! clamped region early-returned BEFORE `capture_with_cursor_park`, so
//! FIND IMAGE skipped the park/capture side-effects that IF IMAGE (which
//! never clamps) already performed. The mock host's
//! `capture_screen_rgb24` returns `None`, so `process` still exits via
//! the `?` on the capture result — the assertions below are unchanged.

use std::collections::HashMap;
use std::sync::Mutex;

use openrecorder_engine::command::{CommandContext, CommandKind, MacroCommand};
use openrecorder_engine::commands::misc::FindImageCommand;
use openrecorder_engine::host::{PlatformHost, PlaybackHost, ScreenCaptureRgb24};
use openrecorder_engine::primitives::Rect;
use openrecorder_engine::settings::Settings;

/// Minimal host: 100x100 screen, cursor parked inside the OFF-SCREEN
/// search region, ordered event log so tests can assert the park +
/// capture-attempt side-effects still ran. `capture_screen_rgb24`
/// always returns `None` — the off-screen capture failure path.
/// `get_foreground_window_rect` defaults to `None` (no fg window).
struct CaptureLog {
    events: Mutex<Vec<&'static str>>,
    cursor: Mutex<Option<(i32, i32)>>,
}

impl CaptureLog {
    fn new(cursor: Option<(i32, i32)>) -> Self {
        Self {
            events: Mutex::new(Vec::new()),
            cursor: Mutex::new(cursor),
        }
    }
    fn count(&self, name: &'static str) -> usize {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| **e == name)
            .count()
    }
}

impl PlatformHost for CaptureLog {
    fn screen_width(&self) -> i32 {
        100
    }
    fn screen_height(&self) -> i32 {
        100
    }
    fn get_cursor_pos(&self) -> Option<(i32, i32)> {
        *self.cursor.lock().unwrap()
    }
    fn set_cursor_pos(&self, x: i32, y: i32) {
        *self.cursor.lock().unwrap() = Some((x, y));
        self.events.lock().unwrap().push("set_cursor_pos");
    }
    fn capture_screen_rgb24(&self, _rect: Rect) -> Option<ScreenCaptureRgb24> {
        self.events.lock().unwrap().push("capture_screen_rgb24");
        None
    }
}

impl PlaybackHost for CaptureLog {
    fn is_stopped(&self) -> bool {
        false
    }
    fn pause_playback(&mut self) {}
    fn resume_playback(&mut self) {}
    fn stop_playback(&mut self) {}
    fn pause_play_wait_for_user(&mut self) {}
    fn resume_play_wait_for_user(&mut self) {}
}

/// A real decodable 1x1 red BMP needle. The payload MUST decode:
/// since ENG-4 the needle decodes BEFORE the region/cursor-park/
/// capture (C# checks `ImageToFind == null` first), so an
/// undecodable payload would return before the park/capture
/// side-effects these tests pin.
fn one_px_bmp() -> Vec<u8> {
    let img = image::RgbImage::from_pixel(1, 1, image::Rgb([255u8, 0, 0]));
    let mut buf = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(img)
        .write_to(&mut buf, image::ImageFormat::Bmp)
        .unwrap();
    buf.into_inner()
}

/// FIND IMAGE with a search region fully outside the 100x100 screen:
/// the unclamped rect still drives the cursor-park check (cursor inside
/// it -> park + 200 ms pause + restore) and the capture attempt runs —
/// the failed capture (`None`) ends `process` before the bitmap search.
#[test]
fn find_image_offscreen_region_still_parks_and_captures() {
    let host = CaptureLog::new(Some((550, 550))); // inside raw (500,500)-(600,600)
    let mut playback = CaptureLog::new(None);
    let settings = Settings::default();
    let label_commands = HashMap::new();
    let mut repeaters = Vec::new();
    let commands: &[openrecorder_engine::command::SharedCommand] = &[];

    let mut cmd = FindImageCommand {
        image_bytes: Some(one_px_bmp()),
        search_region: Some(Rect::new(500, 500, 600, 600)),
        ..FindImageCommand::default()
    };
    let mut ctx = CommandContext {
        index: 0,
        commands,
        label_commands: &label_commands,
        repeaters: &mut repeaters,
        host: &host,
        playback: &mut playback,
        settings: &settings,
        own_kind: CommandKind::FindImage,
        own_mouse_event_code: None,
        compiled_runner: false,
        structure: None,
    };
    assert_eq!(cmd.process(&mut ctx), None);

    // Park (left-100 = 400, top = 500) + restore = two cursor moves,
    // and exactly one capture attempt on the unclamped rect.
    assert_eq!(host.count("set_cursor_pos"), 2);
    assert_eq!(host.count("capture_screen_rgb24"), 1);
    assert_eq!(*host.cursor.lock().unwrap(), Some((550, 550)));
}

/// Same off-screen region but cursor outside it: no park move, still
/// the unconditional C# cursor restore plus the capture attempt.
#[test]
fn find_image_offscreen_region_cursor_outside_still_captures() {
    let host = CaptureLog::new(Some((10, 10)));
    let mut playback = CaptureLog::new(None);
    let settings = Settings::default();
    let label_commands = HashMap::new();
    let mut repeaters = Vec::new();
    let commands: &[openrecorder_engine::command::SharedCommand] = &[];

    let mut cmd = FindImageCommand {
        image_bytes: Some(one_px_bmp()),
        search_region: Some(Rect::new(500, 500, 600, 600)),
        ..FindImageCommand::default()
    };
    let mut ctx = CommandContext {
        index: 0,
        commands,
        label_commands: &label_commands,
        repeaters: &mut repeaters,
        host: &host,
        playback: &mut playback,
        settings: &settings,
        own_kind: CommandKind::FindImage,
        own_mouse_event_code: None,
        compiled_runner: false,
        structure: None,
    };
    assert_eq!(cmd.process(&mut ctx), None);

    // Only the unconditional restore ran — no park move — but the
    // capture was still attempted exactly once.
    assert_eq!(host.count("set_cursor_pos"), 1);
    assert_eq!(host.count("capture_screen_rgb24"), 1);
}

/// `ForegroundWindowOnly` with NO foreground window remains the real C#
/// early-out: `ProcessCommand` returns before `GetScreenshotFromRect`,
/// so no park check and no capture attempt.
#[test]
fn find_image_foreground_only_without_window_skips_capture() {
    let host = CaptureLog::new(Some((10, 10))); // get_foreground_window_rect -> None
    let mut playback = CaptureLog::new(None);
    let settings = Settings::default();
    let label_commands = HashMap::new();
    let mut repeaters = Vec::new();
    let commands: &[openrecorder_engine::command::SharedCommand] = &[];

    let mut cmd = FindImageCommand {
        image_bytes: Some(one_px_bmp()),
        foreground_window_only: true,
        ..FindImageCommand::default()
    };
    let mut ctx = CommandContext {
        index: 0,
        commands,
        label_commands: &label_commands,
        repeaters: &mut repeaters,
        host: &host,
        playback: &mut playback,
        settings: &settings,
        own_kind: CommandKind::FindImage,
        own_mouse_event_code: None,
        compiled_runner: false,
        structure: None,
    };
    assert_eq!(cmd.process(&mut ctx), None);

    assert_eq!(host.count("capture_screen_rgb24"), 0);
    assert_eq!(host.count("set_cursor_pos"), 0);
}
