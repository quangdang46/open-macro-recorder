//! Integration tests: `Recorder` fed a synthetic event stream (key and
//! mouse events with a controllable `tick_count`) produces the expected
//! `.mcr` command list — coordinate modes, button swap, delay insertion,
//! keyup suppression, the record->merge pipeline and trailing-delay trim.
//! Unit coverage in `recording.rs` targets `RecordingMouse`/`RecordingTrimmer`
//! pieces; these tests assert whole-stream `to_line()` output instead.

use openrecorder_engine::backends::MockHost;
use openrecorder_engine::primitives::{MouseEventCodes, Rect};
use openrecorder_engine::recording::{
    merge_recorded, InputRecorder, RecordMergeMode, Recorder, WheelScroll, WINDOWS_WHEEL_DELTA,
};
use openrecorder_engine::settings::Settings;
use openrecorder_engine::KeyboardEventType;

fn lines(rec: &Recorder) -> Vec<String> {
    rec.commands()
        .iter()
        .map(|c| c.lock().unwrap().to_line())
        .collect()
}

fn started(tick: i64) -> (Recorder, MockHost, Settings) {
    let mut host = MockHost::new();
    host.tick_ms = tick;
    let settings = Settings::default();
    let mut rec = Recorder::new();
    assert!(rec.start(&host));
    (rec, host, settings)
}

/// A realistic stream: delay-separated key presses, a mouse click pair and
/// a wheel notch — the emitted command list interleaves `DELAY : <ms>`
/// lines exactly where wall-clock gaps exceeded 1ms.
#[test]
fn event_stream_produces_delay_interleaved_commands() {
    let (mut rec, mut host, settings) = started(1000);

    host.tick_ms = 1005; // 5ms gap -> DELAY : 5
    rec.on_key_event(0x41, KeyboardEventType::KeyDown, &host, &settings);
    host.tick_ms = 1007; // 2ms gap -> DELAY : 2
    rec.on_key_event(0x41, KeyboardEventType::KeyUp, &host, &settings);
    host.tick_ms = 1010; // 3ms gap -> DELAY : 3
    rec.on_mouse_button(10, 20, MouseEventCodes::LeftButtonDown, &host, &settings);
    host.tick_ms = 1012;
    rec.on_mouse_button(10, 20, MouseEventCodes::LeftButtonUp, &host, &settings);
    host.tick_ms = 1015;
    rec.on_mouse_wheel(
        10,
        20,
        WheelScroll {
            code: MouseEventCodes::Wheel,
            raw_delta: 120,
            units_per_notch: WINDOWS_WHEEL_DELTA,
            use_current_position: false,
        },
        &host,
        &settings,
    );

    assert_eq!(
        lines(&rec),
        vec![
            "DELAY : 5".to_string(),
            "Keyboard : A : KeyDown".to_string(),
            "DELAY : 2".to_string(),
            "Keyboard : A : KeyUp".to_string(),
            "DELAY : 3".to_string(),
            "Mouse : 10 : 20 : LeftButtonDown : 0 : 0 : 0".to_string(),
            "DELAY : 2".to_string(),
            "Mouse : 10 : 20 : LeftButtonUp : 0 : 0 : 0".to_string(),
            "DELAY : 3".to_string(),
            "Mouse : 10 : 20 : Wheel : 1 : 0 : 0".to_string(),
        ]
    );
}

/// Gap <= 1ms records no DELAY; the first event after `start` measures
/// from the start tick.
#[test]
fn gaps_of_one_ms_or_less_emit_no_delay() {
    let (mut rec, mut host, settings) = started(500);
    host.tick_ms = 501; // delta 1 -> no delay
    rec.on_key_event(0x41, KeyboardEventType::KeyDown, &host, &settings);
    host.tick_ms = 502; // delta 1 -> no delay
    rec.on_key_event(0x42, KeyboardEventType::KeyDown, &host, &settings);
    assert_eq!(
        lines(&rec),
        vec![
            "Keyboard : A : KeyDown".to_string(),
            "Keyboard : B : KeyDown".to_string(),
        ]
    );
}

/// A gap past one DELAY field (`i32::MAX` ms) is split across
/// consecutive DELAY lines summing to the full gap, not clamped.
#[test]
fn huge_delay_splits_at_i32_max() {
    let (mut rec, mut host, settings) = started(0);
    host.tick_ms = 5_000_000_000; // ~5e9 ms > i32::MAX
    rec.on_key_event(0x41, KeyboardEventType::KeyDown, &host, &settings);
    assert_eq!(
        lines(&rec),
        vec![
            "DELAY : 2147483647".to_string(),
            "DELAY : 2147483647".to_string(),
            "DELAY : 705032706".to_string(),
            "Keyboard : A : KeyDown".to_string(),
        ]
    );
}

/// First KeyUp after start is swallowed (the recording hotkey itself);
/// a KeyUp once the list is non-empty records normally.
#[test]
fn first_keyup_after_start_is_suppressed() {
    let (mut rec, mut host, settings) = started(0);
    host.tick_ms = 10;
    rec.on_key_event(0x51, KeyboardEventType::KeyUp, &host, &settings); // swallowed
    assert_eq!(rec.command_count(), 0);
    host.tick_ms = 20;
    rec.on_key_event(0x41, KeyboardEventType::KeyDown, &host, &settings);
    host.tick_ms = 22;
    rec.on_key_event(0x41, KeyboardEventType::KeyUp, &host, &settings); // recorded
                                                                        // The suppressed keyup never advanced the delay clock, so the
                                                                        // keydown's delay is measured from start (0), not from tick 10.
    assert_eq!(
        lines(&rec),
        vec![
            "DELAY : 20".to_string(),
            "Keyboard : A : KeyDown".to_string(),
            "DELAY : 2".to_string(),
            "Keyboard : A : KeyUp".to_string(),
        ]
    );
}

/// `record_relative_mouse_coords`: inside the foreground rect the command
/// gets `R`-prefixed relative coords; outside it falls back to absolute.
/// A drag keeps the frame chosen at its press, so releasing outside the
/// rect stays relative (the drop lands relative to the window at
/// playback, like the grab); the next press outside is absolute again.
#[test]
fn relative_coords_inside_and_outside_foreground_rect() {
    let (mut rec, mut host, mut settings) = started(0);
    settings.record_mouse_moves = false; // isolate button events
    settings.record_relative_mouse_coords = true;
    host.foreground_rect = Some(Rect::new(100, 100, 300, 300));

    host.tick_ms = 10;
    rec.on_mouse_button(150, 160, MouseEventCodes::Move, &host, &settings);
    host.tick_ms = 20;
    rec.on_mouse_button(150, 160, MouseEventCodes::LeftButtonDown, &host, &settings);
    host.tick_ms = 30;
    // Outside the fg rect, but the drag's frame was pinned
    // relative at the press -> still relative coords.
    rec.on_mouse_button(500, 600, MouseEventCodes::LeftButtonUp, &host, &settings);
    host.tick_ms = 40;
    // A fresh press outside the fg rect -> absolute coords.
    rec.on_mouse_button(500, 600, MouseEventCodes::LeftButtonDown, &host, &settings);

    let ls = lines(&rec);
    assert!(
        ls.iter()
            .any(|l| l == "Mouse : R50 : R60 : LeftButtonDown : 0 : 0 : 0"),
        "{ls:?}"
    );
    assert!(
        ls.iter()
            .any(|l| l == "Mouse : R400 : R500 : LeftButtonUp : 0 : 0 : 0"),
        "{ls:?}"
    );
    assert!(
        ls.iter()
            .any(|l| l == "Mouse : 500 : 600 : LeftButtonDown : 0 : 0 : 0"),
        "{ls:?}"
    );
}

/// Special foreground windows (desktop/taskbar/self) force absolute coords
/// even when the point is inside the rect.
#[test]
fn special_foreground_forces_absolute_coords() {
    let (mut rec, mut host, mut settings) = started(0);
    settings.record_relative_mouse_coords = true;
    host.foreground_rect = Some(Rect::new(0, 0, 500, 500));
    host.foreground_special = true;

    host.tick_ms = 10;
    rec.on_mouse_button(50, 60, MouseEventCodes::LeftButtonDown, &host, &settings);
    assert_eq!(
        lines(&rec),
        vec![
            "DELAY : 10".to_string(),
            "Mouse : 50 : 60 : LeftButtonDown : 0 : 0 : 0".to_string(),
        ]
    );
}

/// `record_mouse_offsets` ('C' mode): after the first recorded point,
/// coordinates become deltas from the previous event.
#[test]
fn offsets_mode_records_deltas() {
    let (mut rec, mut host, mut settings) = started(0);
    settings.record_mouse_offsets = true;

    host.tick_ms = 10;
    rec.on_mouse_button(100, 100, MouseEventCodes::Move, &host, &settings);
    host.tick_ms = 20;
    rec.on_mouse_button(130, 90, MouseEventCodes::LeftButtonDown, &host, &settings);
    host.tick_ms = 30;
    rec.on_mouse_button(140, 95, MouseEventCodes::LeftButtonUp, &host, &settings);

    let ls = lines(&rec);
    // First event has no last point -> absolute; later ones are C-deltas.
    assert!(
        ls.iter()
            .any(|l| l == "Mouse : 100 : 100 : Move : 0 : 0 : 0"),
        "{ls:?}"
    );
    assert!(
        ls.iter()
            .any(|l| l == "Mouse : C30 : C-10 : LeftButtonDown : 0 : 0 : 0"),
        "{ls:?}"
    );
    assert!(
        ls.iter()
            .any(|l| l == "Mouse : C10 : C5 : LeftButtonUp : 0 : 0 : 0"),
        "{ls:?}"
    );
}

/// OS-level or settings-level button swap rewrites Left<->Right codes in
/// the recorded commands.
#[test]
fn swapped_buttons_record_opposite_codes() {
    let (mut rec, mut host, settings) = started(0);
    host.buttons_swapped = true;

    host.tick_ms = 10;
    rec.on_mouse_button(1, 2, MouseEventCodes::LeftButtonDown, &host, &settings);
    host.tick_ms = 20;
    rec.on_mouse_button(1, 2, MouseEventCodes::RightButtonUp, &host, &settings);
    host.tick_ms = 30;
    // Middle button unaffected by the swap.
    rec.on_mouse_button(1, 2, MouseEventCodes::MiddleButtonDown, &host, &settings);

    let ls = lines(&rec);
    assert!(ls.iter().any(|l| l.contains("RightButtonDown")), "{ls:?}");
    assert!(ls.iter().any(|l| l.contains("LeftButtonUp")), "{ls:?}");
    assert!(ls.iter().any(|l| l.contains("MiddleButtonDown")), "{ls:?}");
}

/// `stop()` ends recording, returns the recorded list and ignores
/// subsequent events. (Trailing-DELAY trimming needs list surgery the
/// public API doesn't expose — covered by unit tests.)
#[test]
fn stop_returns_recorded_list_and_ends_recording() {
    let (mut rec, mut host, _settings) = started(0);
    host.tick_ms = 10;
    rec.on_key_event(0x41, KeyboardEventType::KeyDown, &host, &_settings);
    let out = rec.stop();
    assert!(!rec.is_recording());
    assert_eq!(out.len(), 2); // DELAY : 10 + keydown
    assert_eq!(out[0].lock().unwrap().to_line(), "DELAY : 10");
    assert_eq!(out[1].lock().unwrap().to_line(), "Keyboard : A : KeyDown");
    // Events after stop are ignored.
    host.tick_ms = 20;
    rec.on_key_event(0x42, KeyboardEventType::KeyDown, &host, &_settings);
    assert_eq!(rec.command_count(), 2);
}

/// `trim_last_key_event` removes modifier VKs (160-165) and the FIRST
/// non-modifier key event in the tail — the pause/abort hotkey's own
/// keys never land in the recording.
#[test]
fn trim_last_key_event_removes_hotkey_keys() {
    let (mut rec, mut host, settings) = started(0);
    host.tick_ms = 10;
    rec.on_key_event(0x41, KeyboardEventType::KeyDown, &host, &settings);
    host.tick_ms = 20;
    rec.on_key_event(0xA2, KeyboardEventType::KeyDown, &host, &settings); // LCtrl
    host.tick_ms = 30;
    rec.on_key_event(0x51, KeyboardEventType::KeyDown, &host, &settings); // Q
    host.tick_ms = 40;
    rec.on_key_event(0xA2, KeyboardEventType::KeyUp, &host, &settings);

    rec.trim_last_key_event(&settings); // returns () via the trait; bool is on the free fn
    let ls = lines(&rec);
    // Ctrl down/up (modifiers) and Q (first non-modifier) are gone; the
    // earlier 'A' keydown survives.
    assert_eq!(ls.iter().filter(|l| l.starts_with("Keyboard")).count(), 1);
    assert!(ls.iter().any(|l| l == "Keyboard : A : KeyDown"), "{ls:?}");
}

/// `trim_last_mouse_clicks` drops up to two click down/up events anywhere
/// in the tail scan (not just trailing), matching the swapped-aware codes.
#[test]
fn trim_last_mouse_clicks_removes_trigger_click() {
    let (mut rec, mut host, settings) = started(0);
    host.tick_ms = 10;
    rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonDown, &host, &settings);
    host.tick_ms = 20;
    rec.on_mouse_button(6, 6, MouseEventCodes::Move, &host, &settings);
    host.tick_ms = 30;
    rec.on_mouse_button(5, 5, MouseEventCodes::LeftButtonUp, &host, &settings);

    rec.trim_last_mouse_clicks(&host, &settings);
    let ls = lines(&rec);
    // The tail scan removes BOTH the Up and the Down (up to 2 clicks,
    // whole-tail scan — the specified does not stop at the first non-click).
    assert!(!ls.iter().any(|l| l.contains("Button")), "{ls:?}");
    assert!(ls.iter().any(|l| l.contains("Move")), "{ls:?}");
}

/// With `invert_mouse_buttons` on (and no OS-level swap), recording stores
/// the physical primary click as Right* — the pause/stop trim must qualify
/// those stored codes, not Left*. Otherwise the strip click that triggered
/// pause/stop stays in the macro and the trim instead eats an earlier
/// genuine physical-right click (stored as Left*).
#[test]
fn trim_last_mouse_clicks_honours_invert_mouse_buttons() {
    let (mut rec, mut host, mut settings) = started(0);
    settings.invert_mouse_buttons = true;
    // Genuine physical right click -> stored as Left*.
    host.tick_ms = 10;
    rec.on_mouse_button(5, 5, MouseEventCodes::RightButtonDown, &host, &settings);
    host.tick_ms = 20;
    rec.on_mouse_button(5, 5, MouseEventCodes::RightButtonUp, &host, &settings);
    // Physical primary click on the record strip -> stored as Right*.
    host.tick_ms = 30;
    rec.on_mouse_button(6, 6, MouseEventCodes::LeftButtonDown, &host, &settings);
    host.tick_ms = 40;
    rec.on_mouse_button(6, 6, MouseEventCodes::LeftButtonUp, &host, &settings);

    rec.trim_last_mouse_clicks(&host, &settings);
    let ls = lines(&rec);
    assert!(
        !ls.iter().any(|l| l.contains("RightButton")),
        "trigger click must be trimmed: {ls:?}"
    );
    assert_eq!(
        ls.iter().filter(|l| l.contains("LeftButton")).count(),
        2,
        "genuine click must survive: {ls:?}"
    );
}

/// Pause gates events; resume re-arms the keyup suppression and resets
/// the delay clock so the pause gap isn't recorded.
#[test]
fn pause_resume_gating_and_delay_clock_reset() {
    let (mut rec, mut host, settings) = started(0);
    host.tick_ms = 10;
    rec.on_key_event(0x41, KeyboardEventType::KeyDown, &host, &settings);

    host.tick_ms = 5000;
    rec.pause();
    rec.on_key_event(0x42, KeyboardEventType::KeyDown, &host, &settings); // gated
    assert_eq!(rec.command_count(), 2); // DELAY:10 + A only

    host.tick_ms = 9000;
    rec.resume(&host); // clock resets to 9000
                       // First keyup after resume is suppressed even though the list is non-empty.
    host.tick_ms = 9010;
    rec.on_key_event(0x42, KeyboardEventType::KeyUp, &host, &settings);
    assert_eq!(rec.command_count(), 2);
    // Next keydown measures from the RESUME tick (9000): the suppressed
    // keyup never advanced the delay clock, so delta = 9015 - 9000 = 15.
    host.tick_ms = 9015;
    rec.on_key_event(0x42, KeyboardEventType::KeyDown, &host, &settings);
    let ls = lines(&rec);
    assert!(ls.iter().any(|l| l == "DELAY : 15"), "{ls:?}");
}

/// `merge_recorded` composes with a real recording: record a stream, stop,
/// merge into an existing list per mode, and verify final order via
/// `to_lines()`.
#[test]
fn recorded_stream_merges_into_existing_list() {
    let (mut rec, mut host, settings) = started(0);
    host.tick_ms = 10;
    rec.on_key_event(0x41, KeyboardEventType::KeyDown, &host, &settings);
    let recorded = rec.stop();
    assert_eq!(recorded.len(), 2);

    let existing = parse_one("Keyboard : X : KeyDown\nKeyboard : Y : KeyDown\n");
    let out = merge_recorded(&existing, recorded, RecordMergeMode::Append, &[]);
    let ls: Vec<String> = out
        .commands
        .iter()
        .map(|c| c.lock().unwrap().to_line())
        .collect();
    assert_eq!(
        ls,
        vec![
            "Keyboard : X : KeyDown".to_string(),
            "Keyboard : Y : KeyDown".to_string(),
            "DELAY : 10".to_string(),
            "Keyboard : A : KeyDown".to_string(),
        ]
    );
    assert_eq!(out.undo_index, 2);
    let _ = settings;
}

fn parse_one(text: &str) -> Vec<openrecorder_engine::SharedCommand> {
    openrecorder_engine::register_command_parsers();
    openrecorder_engine::mcr::parse_commands(text).unwrap()
}

/// macOS-style wheel (`use_current_position`) records no coordinates and
/// keeps the `UseCurrentPositionIgnoreXY` flag in the emitted line.
#[test]
fn wheel_use_current_position_variant() {
    let (mut rec, mut host, settings) = started(0);
    host.tick_ms = 10;
    rec.on_mouse_wheel(
        999,
        999,
        WheelScroll {
            code: MouseEventCodes::HorizontalWheel,
            raw_delta: -240,
            units_per_notch: 120,
            use_current_position: true,
        },
        &host,
        &settings,
    );
    let ls = lines(&rec);
    assert_eq!(ls.len(), 2);
    assert_eq!(ls[0], "DELAY : 10");
    assert_eq!(ls[1], "Mouse : 0 : 0 : HorizontalWheel : -2 : 1 : 0");
}

/// Full round-trip: a recorded stream (modifier chord, drag with
/// moves, double-click pair, wheel + horizontal wheel, side button,
/// negative multi-monitor coords) serializes to `.mcr` text, parses
/// back to identical lines, and playback through `PlaybackEngine`
/// reproduces the same injected event sequence on the mock host.
#[test]
fn recorded_macro_round_trips_through_mcr_and_playback() {
    use openrecorder_engine::playback::PlaybackEngine;
    use std::sync::Arc;

    let (mut rec, mut host, mut settings) = started(0);
    settings.record_mouse_moves = true;
    let mut t = 0i64;
    let mut tick = |host: &mut MockHost| {
        t += 10;
        host.tick_ms = t;
    };
    // Ctrl+A chord (modifier down/up order preserved).
    tick(&mut host);
    rec.on_key_event(0xA2, KeyboardEventType::KeyDown, &host, &settings);
    tick(&mut host);
    rec.on_key_event(0x41, KeyboardEventType::KeyDown, &host, &settings);
    tick(&mut host);
    rec.on_key_event(0x41, KeyboardEventType::KeyUp, &host, &settings);
    tick(&mut host);
    rec.on_key_event(0xA2, KeyboardEventType::KeyUp, &host, &settings);
    // Drag on a monitor left of primary (negative x): down, two
    // moves, up at the final point — no endpoint loss.
    tick(&mut host);
    rec.on_mouse_button(-500, 200, MouseEventCodes::LeftButtonDown, &host, &settings);
    tick(&mut host);
    rec.on_mouse_move(-450, 220, &host, &settings);
    tick(&mut host);
    rec.on_mouse_move(-400, 240, &host, &settings);
    tick(&mut host);
    rec.on_mouse_button(-400, 240, MouseEventCodes::LeftButtonUp, &host, &settings);
    // Double-click: two down/up pairs.
    for _ in 0..2 {
        tick(&mut host);
        rec.on_mouse_button(10, 10, MouseEventCodes::LeftButtonDown, &host, &settings);
        tick(&mut host);
        rec.on_mouse_button(10, 10, MouseEventCodes::LeftButtonUp, &host, &settings);
    }
    // Wheel down one notch, horizontal right one notch, side button.
    tick(&mut host);
    rec.on_mouse_wheel(
        10,
        10,
        WheelScroll {
            code: MouseEventCodes::Wheel,
            raw_delta: -120,
            units_per_notch: WINDOWS_WHEEL_DELTA,
            use_current_position: false,
        },
        &host,
        &settings,
    );
    tick(&mut host);
    rec.on_mouse_wheel(
        10,
        10,
        WheelScroll {
            code: MouseEventCodes::HorizontalWheel,
            raw_delta: 120,
            units_per_notch: WINDOWS_WHEEL_DELTA,
            use_current_position: false,
        },
        &host,
        &settings,
    );
    tick(&mut host);
    rec.on_mouse_button(10, 10, MouseEventCodes::Other(523), &host, &settings);
    tick(&mut host);
    rec.on_mouse_button(10, 10, MouseEventCodes::Other(524), &host, &settings);

    let recorded = rec.stop();
    let text = recorded
        .iter()
        .map(|c| c.lock().unwrap().to_line())
        .collect::<Vec<_>>()
        .join("\r\n");
    // .mcr round-trip: parse back, lines identical.
    let parsed = parse_one(&text);
    let reparsed = parsed
        .iter()
        .map(|c| c.lock().unwrap().to_line())
        .collect::<Vec<_>>()
        .join("\r\n");
    // Identical, including the recorded HorizontalWheel delta.
    assert_eq!(reparsed, text);

    // Playback reproduces the injected sequence (delays collapse:
    // 10ms recorded gaps play back in real time, well under timeout).
    let play_host = Arc::new(MockHost::new());
    let engine = PlaybackEngine::new_shared(
        play_host.clone(),
        Box::new(MockHost::new()),
        Settings {
            number_of_playbacks: 1,
            ..Default::default()
        },
    );
    let collection = openrecorder_engine::collection::playback_collection(parsed);
    engine.load_collection(&collection);
    engine.start();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !(engine.is_stopped() && !engine.worker_alive()) {
        assert!(std::time::Instant::now() < deadline, "playback timed out");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let injected: Vec<String> = play_host
        .calls()
        .into_iter()
        .filter(|c| matches!(c.name, "send_key" | "send_mouse_button" | "set_cursor_pos"))
        .map(|c| format!("{} {}", c.name, c.args))
        .collect();
    assert_eq!(
        injected,
        vec![
            "send_key (vk=162, KeyDown)",
            "send_key (vk=65, KeyDown)",
            "send_key (vk=65, KeyUp)",
            "send_key (vk=162, KeyUp)",
            "set_cursor_pos (-500, 200)",
            "send_mouse_button (LeftButtonDown, delta=0)",
            "set_cursor_pos (-450, 220)",
            "set_cursor_pos (-400, 240)",
            "set_cursor_pos (-400, 240)",
            "send_mouse_button (LeftButtonUp, delta=0)",
            "set_cursor_pos (10, 10)",
            "send_mouse_button (LeftButtonDown, delta=0)",
            "set_cursor_pos (10, 10)",
            "send_mouse_button (LeftButtonUp, delta=0)",
            "set_cursor_pos (10, 10)",
            "send_mouse_button (LeftButtonDown, delta=0)",
            "set_cursor_pos (10, 10)",
            "send_mouse_button (LeftButtonUp, delta=0)",
            // Wheel moves to the recorded point, then sends -120.
            "set_cursor_pos (10, 10)",
            "send_mouse_button (Wheel, delta=-120)",
            // HorizontalWheel moves to the recorded point, then
            // sends +120 on the horizontal axis. Side buttons are
            // recorded verbatim but inert on playback (only the
            // cursor move lands).
            "set_cursor_pos (10, 10)",
            "send_mouse_button (HorizontalWheel, delta=120)",
            "set_cursor_pos (10, 10)",
            "set_cursor_pos (10, 10)",
            // Playback finish force-releases modifiers so a macro
            // ending mid-chord can't leave keys stuck.
            "send_key (vk=162, KeyUp)",
            "send_key (vk=161, KeyUp)",
            "send_key (vk=164, KeyUp)",
        ]
    );
}
