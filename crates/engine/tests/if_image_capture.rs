//! Regression test for the IF IMAGE capture ordering fix: the specified
//! `IfImageCommand.EvaluateCondition` computes `DecodeToRgb24` first but
//! still calls `CaptureWithCursorPark` unconditionally — an undecodable
//! stored image still parks the cursor, waits 200 ms and captures the
//! screen before taking the `not_found` path (same ordering as
//! `FindImageCommand::ProcessCommand`, see internal notes H16).
//!
//! Before the fix, `decode_to_rgb24` ran before
//! `capture_with_cursor_park`, so an undecodable payload returned
//! `not_found` with NO capture at all.

use std::collections::HashMap;
use std::sync::Mutex;

use openrecorder_engine::command::{CommandContext, CommandKind, MacroCommand};
use openrecorder_engine::commands_if::IfImageCommand;
use openrecorder_engine::host::{PlatformHost, PlaybackHost, ScreenCaptureRgb24};
use openrecorder_engine::primitives::Rect;
use openrecorder_engine::settings::Settings;

/// Minimal host: 100x100 screen, cursor parked inside the capture region,
/// ordered event log so tests can assert the capture still happened.
struct CaptureLog {
    events: Mutex<Vec<&'static str>>,
}

impl CaptureLog {
    fn new() -> Self {
        Self {
            events: Mutex::new(Vec::new()),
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
        // Inside the full-screen region -> exercises the park + 200 ms
        // pause + restore path in `capture_with_cursor_park`.
        Some((10, 10))
    }
    fn set_cursor_pos(&self, _x: i32, _y: i32) {
        self.events.lock().unwrap().push("set_cursor_pos");
    }
    fn capture_screen_rgb24(&self, _rect: Rect) -> Option<ScreenCaptureRgb24> {
        self.events.lock().unwrap().push("capture_screen_rgb24");
        Some(ScreenCaptureRgb24 {
            width: 100,
            height: 100,
            rgb24: vec![0u8; 100 * 100 * 3],
        })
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

/// Valid base64 whose decoded bytes are NOT a decodable image —
/// `image_bytes` is `Some`, but `decode_to_rgb24` fails on it.
fn undecodable_if_image(not_found: bool) -> IfImageCommand {
    let mut cmd = IfImageCommand::from_base64("aGVsbG8gd29ybGQ="); // "hello world"
    assert!(
        cmd.image_bytes.is_some(),
        "base64 payload should decode to bytes"
    );
    cmd.not_found = not_found;
    cmd
}

#[test]
fn if_image_process_captures_screen_before_decode_failure() {
    let host = CaptureLog::new();
    let mut playback = CaptureLog::new();
    let settings = Settings::default();
    let label_commands = HashMap::new();
    let mut repeaters = Vec::new();
    let commands: &[openrecorder_engine::command::SharedCommand] = &[];

    let mut cmd = undecodable_if_image(false);
    let mut ctx = CommandContext {
        index: 0,
        commands,
        label_commands: &label_commands,
        repeaters: &mut repeaters,
        host: &host,
        playback: &mut playback,
        settings: &settings,
        own_kind: CommandKind::If,
        own_mouse_event_code: None,
        compiled_runner: false,
        structure: None,
    };

    // Condition false -> if_process jumps to the (empty) ELSE/ENDIF scan.
    let result = cmd.process(&mut ctx);
    assert_eq!(result, Some(0));

    // The screen capture (cursor park + capture) must have run even
    // though the stored image could not be decoded.
    assert_eq!(host.count("capture_screen_rgb24"), 1);
    // Cursor was parked out of the region and restored afterwards.
    assert!(host.count("set_cursor_pos") >= 2);
}

#[test]
fn if_image_eval_condition_captures_screen_before_decode_failure() {
    let host = CaptureLog::new();

    let cmd = undecodable_if_image(false);
    assert!(!cmd.eval_condition(&host));
    assert_eq!(host.count("capture_screen_rgb24"), 1);

    // `not_found` flips the result but the capture still happens first.
    let host2 = CaptureLog::new();
    let cmd_not_found = undecodable_if_image(true);
    assert!(cmd_not_found.eval_condition(&host2));
    assert_eq!(host2.count("capture_screen_rgb24"), 1);
}
