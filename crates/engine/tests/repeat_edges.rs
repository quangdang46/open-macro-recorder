//! Regression tests for the wave-15 REPEAT fixes in
//! `commands_wait.rs` / `command.rs`:
//!
//! 1. `RepeatCommand.ProcessCommand` runs `RepeatersStack.Push(this)`
//!    BEFORE resolving the count, so a resolution
//!    failure leaves a phantom `RepeatState` (count still 0, the value the
//!    mode setters wrote) on the stack. Rust now mirrors that: the random-
//!    mode error path pushes the state, shows the message and continues.
//!    A phantom is observable through `IF ITERATION EQUALS` (reads
//!    `repeaters.last()`, iteration 0 -> `0 + 1 == 1`) and through which
//!    entry `ENDREPEAT`/`EXIT LOOP` pops.
//! 2. `random_repeats_upper_limit == i32::MAX` errors like C#'s unchecked
//!    `upper + 1` wrap (`i32::MIN`, not > 0 -> `Random.Next` throws),
//!    instead of the old `0..=i32::MAX` range that looped ~2.1B times.
//!
//! Harness: same clone-shared `Rig` host pattern as
//! `playback_semantics.rs` (scripted `tick_count`, clipboard, prompt_int,
//! recorded `send_key`/`show_message` calls).

use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use openrecorder_engine::commands::flow::EndRepeatCommand;
use openrecorder_engine::commands::input::KeyboardCommand;
use openrecorder_engine::host::{InputWatch, PlatformHost, PlaybackHost};
use openrecorder_engine::mcr;
use openrecorder_engine::playback::{PlaybackEngine, PlaybackEvent};
use openrecorder_engine::primitives::{HotkeyModifiers, KeyboardEventType, Rect};
use openrecorder_engine::settings::Settings;
use openrecorder_engine::RecordedCall;
use openrecorder_engine::{MacroCommand, SharedCommand};

// ---------- Rig: clone-shared recording host (playback_semantics pattern) ----------

type HotkeyHandlers = Arc<Mutex<Vec<(i32, HotkeyModifiers, Box<dyn FnMut() + Send>)>>>;
type WatchHandlers = Arc<Mutex<Vec<Box<dyn FnMut() + Send>>>>;

#[derive(Clone)]
struct Rig {
    log: Arc<Mutex<Vec<RecordedCall>>>,
    started: Arc<Instant>,
    cursor: Arc<Mutex<Option<(i32, i32)>>>,
    clipboard: Arc<Mutex<Option<String>>>,
    stopped: Arc<AtomicBool>,
    tick: Arc<AtomicI64>,
    fg_rect: Arc<Mutex<Option<Rect>>>,
    fg_special: Arc<AtomicBool>,
    window_exists_result: Arc<AtomicBool>,
    process_exists_result: Arc<AtomicBool>,
    wait_cursor: Arc<AtomicBool>,
    buttons_swapped: Arc<AtomicBool>,
    confirm: Arc<AtomicBool>,
    prompt_int: Arc<Mutex<Option<i32>>>,
    hotkeys: HotkeyHandlers,
    hotkey_epoch: Arc<AtomicI64>,
    watches: WatchHandlers,
    messages: Arc<Mutex<Vec<String>>>,
}

impl Rig {
    fn new() -> Self {
        Self {
            log: Arc::new(Mutex::new(Vec::new())),
            started: Arc::new(Instant::now()),
            cursor: Arc::new(Mutex::new(None)),
            clipboard: Arc::new(Mutex::new(None)),
            stopped: Arc::new(AtomicBool::new(false)),
            tick: Arc::new(AtomicI64::new(0)),
            fg_rect: Arc::new(Mutex::new(None)),
            fg_special: Arc::new(AtomicBool::new(false)),
            window_exists_result: Arc::new(AtomicBool::new(false)),
            process_exists_result: Arc::new(AtomicBool::new(false)),
            wait_cursor: Arc::new(AtomicBool::new(false)),
            buttons_swapped: Arc::new(AtomicBool::new(false)),
            confirm: Arc::new(AtomicBool::new(false)),
            prompt_int: Arc::new(Mutex::new(None)),
            hotkeys: Arc::new(Mutex::new(Vec::new())),
            hotkey_epoch: Arc::new(AtomicI64::new(0)),
            watches: Arc::new(Mutex::new(Vec::new())),
            messages: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn rec(&self, name: &'static str, args: String) {
        let at_ms = self.started.elapsed().as_millis() as u64;
        self.log
            .lock()
            .unwrap()
            .push(RecordedCall { name, args, at_ms });
    }

    fn set_clipboard(&self, text: &str) {
        *self.clipboard.lock().unwrap() = Some(text.to_string());
    }

    /// `send_key` calls as `"vk=.. event=.."` args in order.
    fn send_keys(&self) -> Vec<String> {
        self.log
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.name == "send_key")
            .map(|c| c.args.clone())
            .collect()
    }

    /// Recorded `show_message` texts.
    fn messages(&self) -> Vec<String> {
        self.messages.lock().unwrap().clone()
    }
}

/// `PlaybackForm.StopPlayback` releases LCONTROL/LSHIFT/LMENU on EVERY
/// completion path (normal finish included), and the engine then
/// releases any key the macro still holds in reverse press order —
/// append both to expected `send_keys()` lists.
fn with_stop_cleanup(mut v: Vec<String>) -> Vec<String> {
    let mut held: Vec<i32> = Vec::new();
    for entry in &v {
        let Some(rest) = entry.strip_prefix("(vk=") else {
            continue;
        };
        let Some((vk, event)) = rest.split_once(", ") else {
            continue;
        };
        let Ok(vk) = vk.parse::<i32>() else { continue };
        held.retain(|h| *h != vk);
        if event.starts_with("KeyDown") {
            held.push(vk);
        }
    }
    v.extend(["(vk=162, KeyUp)", "(vk=161, KeyUp)", "(vk=164, KeyUp)"].map(str::to_string));
    v.extend(held.iter().rev().map(|vk| format!("(vk={vk}, KeyUp)")));
    v
}

impl PlatformHost for Rig {
    fn set_cursor_pos(&self, x: i32, y: i32) {
        self.rec("set_cursor_pos", format!("({x}, {y})"));
        *self.cursor.lock().unwrap() = Some((x, y));
    }
    fn get_cursor_pos(&self) -> Option<(i32, i32)> {
        self.rec("get_cursor_pos", "()".into());
        *self.cursor.lock().unwrap()
    }
    fn send_mouse_button(
        &self,
        code: openrecorder_engine::primitives::MouseEventCodes,
        delta: i32,
    ) {
        self.rec("send_mouse_button", format!("({code:?}, delta={delta})"));
    }
    fn mouse_buttons_swapped(&self) -> bool {
        self.buttons_swapped.load(Ordering::SeqCst)
    }
    fn send_key(&self, vk: i32, event: KeyboardEventType) {
        self.rec("send_key", format!("(vk={vk}, {event:?})"));
    }
    fn try_register_hotkey(
        &self,
        vk: i32,
        mods: HotkeyModifiers,
        on_press: Box<dyn FnMut() + Send>,
    ) -> bool {
        self.rec("try_register_hotkey", format!("(vk={vk}, mods={mods:?})"));
        self.hotkeys.lock().unwrap().push((vk, mods, on_press));
        true
    }
    fn unregister_hotkey(&self, vk: i32, mods: HotkeyModifiers) {
        self.hotkey_epoch.fetch_add(1, Ordering::SeqCst);
        self.rec("unregister_hotkey", format!("(vk={vk}, mods={mods:?})"));
        self.hotkeys
            .lock()
            .unwrap()
            .retain(|(k, m, _)| !(*k == vk && *m == mods));
    }
    fn unregister_hotkeys(&self) {
        self.hotkey_epoch.fetch_add(1, Ordering::SeqCst);
        self.rec("unregister_hotkeys", "()".into());
        self.hotkeys.lock().unwrap().clear();
    }
    fn watch_any_input(&self, on_input: Box<dyn FnMut() + Send>) -> Option<Box<dyn InputWatch>> {
        self.rec("watch_any_input", "<callback>".into());
        self.watches.lock().unwrap().push(on_input);
        Some(Box::new(()))
    }
    fn clipboard_get_text(&self) -> Option<String> {
        self.rec("clipboard_get_text", "()".into());
        self.clipboard.lock().unwrap().clone()
    }
    fn clipboard_set_text(&self, text: &str) {
        self.rec("clipboard_set_text", format!("({text:?})"));
        *self.clipboard.lock().unwrap() = Some(text.to_string());
    }
    fn clipboard_clear(&self) {
        self.rec("clipboard_clear", "()".into());
        *self.clipboard.lock().unwrap() = None;
    }
    fn get_foreground_window_rect(&self) -> Option<Rect> {
        self.rec("get_foreground_window_rect", "()".into());
        *self.fg_rect.lock().unwrap()
    }
    fn is_foreground_window_special(&self) -> bool {
        self.fg_special.load(Ordering::SeqCst)
    }
    fn window_exists(&self, title: &str, treat_as_regex: bool) -> bool {
        self.rec(
            "window_exists",
            format!("({title:?}, regex={treat_as_regex})"),
        );
        self.window_exists_result.load(Ordering::SeqCst)
    }
    fn process_exists(&self, name: &str, treat_as_regex: bool) -> bool {
        self.rec(
            "process_exists",
            format!("({name:?}, regex={treat_as_regex})"),
        );
        self.process_exists_result.load(Ordering::SeqCst)
    }
    fn is_wait_cursor(&self) -> bool {
        self.wait_cursor.load(Ordering::SeqCst)
    }
    fn wait_cursor_supported(&self) -> bool {
        // The rig scripts `is_wait_cursor`, so it must declare the
        // query supported — otherwise WAIT FOR CURSOR takes the
        // unsupported-host warn-and-no-op path and never polls.
        true
    }
    fn tick_count(&self) -> i64 {
        self.tick.load(Ordering::SeqCst)
    }
    fn time_begin_period(&self, ms: u32) {
        self.rec("time_begin_period", format!("({ms})"));
    }
    fn time_end_period(&self, ms: u32) {
        self.rec("time_end_period", format!("({ms})"));
    }
    fn block_input(&self, block: bool) -> bool {
        self.rec("block_input", format!("(block={block})"));
        true
    }
    fn last_injected_input_ms(&self) -> i64 {
        0
    }
    fn open_url(&self, url: &str) {
        self.rec("open_url", format!("({url:?})"));
    }
    fn open_file(&self, path: &str, arguments: &str, run_as_admin: bool) {
        self.rec(
            "open_file",
            format!("({path:?}, args={arguments:?}, admin={run_as_admin})"),
        );
    }
    fn shutdown_system(&self, code: i32) {
        self.rec("shutdown_system", format!("(code={code})"));
    }
    fn connect_vpn(&self, name: &str) {
        self.rec("connect_vpn", format!("({name:?})"));
    }
}

impl PlaybackHost for Rig {
    fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }
    fn pause_playback(&mut self) {
        self.rec("pb:pause_playback", "()".into());
    }
    fn resume_playback(&mut self) {
        self.rec("pb:resume_playback", "()".into());
    }
    fn stop_playback(&mut self) {
        self.rec("pb:stop_playback", "()".into());
        self.stopped.store(true, Ordering::SeqCst);
    }
    fn pause_play_wait_for_user(&mut self) {
        self.rec("pb:pause_play_wait_for_user", "()".into());
    }
    fn resume_play_wait_for_user(&mut self) {
        self.rec("pb:resume_play_wait_for_user", "()".into());
    }
    fn show_message(&self, text: &str) {
        self.rec("show_message", format!("({text:?})"));
        self.messages.lock().unwrap().push(text.to_string());
    }
    fn confirm_yes_no(&self, text: &str) -> bool {
        self.rec("confirm_yes_no", format!("({text:?})"));
        self.confirm.load(Ordering::SeqCst)
    }
    fn prompt_string(&self, text: &str, multiline: bool) -> String {
        self.rec(
            "prompt_string",
            format!("({text:?}, multiline={multiline})"),
        );
        String::new()
    }
    fn prompt_int(&self, text: &str, default_value: i32) -> i32 {
        self.rec("prompt_int", format!("({text:?}, default={default_value})"));
        self.prompt_int.lock().unwrap().unwrap_or(default_value)
    }
    fn run_on_ui_thread(&self, action: Box<dyn FnOnce() + Send>) {
        self.rec("run_on_ui_thread", "<callback>".into());
        action();
    }
}

// ---------- helpers ----------

fn parse(text: &str) -> Vec<SharedCommand> {
    openrecorder_engine::register_command_parsers();
    mcr::parse_commands(text).unwrap()
}

struct Fixture {
    engine: PlaybackEngine,
    rig: Rig,
    events: Arc<Mutex<Vec<PlaybackEvent>>>,
}

fn fixture(settings: Settings, mcr_text: &str) -> Fixture {
    let rig = Rig::new();
    let engine = PlaybackEngine::new(Box::new(rig.clone()), Box::new(rig.clone()), settings);
    engine.load_commands(parse(mcr_text));
    let events = Arc::new(Mutex::new(Vec::new()));
    let events2 = events.clone();
    engine.add_event_handler(move |e| events2.lock().unwrap().push(e));
    Fixture {
        engine,
        rig,
        events,
    }
}

fn wait_for(mut cond: impl FnMut() -> bool, timeout_ms: u64) -> bool {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    while Instant::now() < deadline {
        if cond() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    cond()
}

fn finished_count(events: &Arc<Mutex<Vec<PlaybackEvent>>>) -> usize {
    events
        .lock()
        .unwrap()
        .iter()
        .filter(|e| matches!(e, PlaybackEvent::Finished { .. }))
        .count()
}

fn key(vk: i32) -> SharedCommand {
    Arc::new(Mutex::new(KeyboardCommand {
        key_code: vk,
        key_event_type: KeyboardEventType::KeyDown,
    }))
}

fn sc(cmd: impl MacroCommand + 'static) -> SharedCommand {
    Arc::new(Mutex::new(cmd))
}

// VK codes: A=65 B=66 C=67.

// ---------- i32::MAX random upper limit ----------

/// `random_repeats_upper_limit == i32::MAX` must take the error path like
/// C#'s unchecked `upper + 1` wrap (`i32::MIN` -> `Random.Next(0, negative)`
/// throws -> catch-all -> ShowMessage -> continue). The 5s
/// `wait_for(finished)` is the hang guard: the pre-fix code resolved a
/// count in `0..=i32::MAX` and would still be looping ~2.1B iterations.
/// The pushed phantom (count 0) makes `IF ITERATION EQUALS : 1` true —
/// `repeaters.last().iteration + 1 == 1` — exactly like C#'s `Peek()` on
/// the just-pushed command whose `_internalLoopCounter` is 0.
#[test]
fn repeat_random_upper_i32_max_errors_and_leaves_phantom() {
    let f = fixture(
        Settings::default(),
        "\
REPEAT : 0 : 0 : 0 :  : 1 : 2147483647
IF ITERATION EQUALS : 1 : 0
Keyboard : A : KeyDown
ENDIF
Keyboard : B : KeyDown
",
    );
    f.engine.start();
    assert!(
        wait_for(|| finished_count(&f.events) == 1, 5000),
        "playback did not finish — i32::MAX upper limit looped instead of erroring"
    );
    // Phantom repeater (iteration 0) is visible to IF ITERATION -> A runs;
    // B always runs. Each body key fires exactly once.
    assert_eq!(
        f.rig.send_keys(),
        with_stop_cleanup(vec![
            "(vk=65, KeyDown)".to_string(),
            "(vk=66, KeyDown)".to_string()
        ])
    );
    let msgs = f.rig.messages();
    assert_eq!(msgs.len(), 1, "expected one error message, got {msgs:?}");
    assert!(
        msgs[0].contains("random upper limit must be greater than or equal to -1"),
        "unexpected message: {}",
        msgs[0]
    );
}

/// `upper < -1` hits the same `Next(0, upper + 1)` throw (negative
/// maxValue). `upper == -1` is the boundary: `upper + 1 == 0` is NOT < 0
/// in this implementation's guard... see below — actually the guard is
/// `upper < -1 || wrapping_add(1) < 0`, so -1 passes and resolves to
/// `rand(0..=0)` = 0 like `Next(0, 0)`-equivalent behaviour.
#[test]
fn repeat_random_upper_below_minus_one_errors() {
    let f = fixture(
        Settings::default(),
        "\
REPEAT : 0 : 0 : 0 :  : 1 : -2
Keyboard : A : KeyDown
ENDREPEAT
Keyboard : B : KeyDown
",
    );
    f.engine.start();
    assert!(wait_for(|| finished_count(&f.events) == 1, 5000));
    // Phantom count-0 repeater: ENDOREPEAT's first Iterate() already
    // exceeds `0 - 1 == -1`, so the body runs exactly once, then B runs.
    assert_eq!(
        f.rig.send_keys(),
        with_stop_cleanup(vec![
            "(vk=65, KeyDown)".to_string(),
            "(vk=66, KeyDown)".to_string()
        ])
    );
    let msgs = f.rig.messages();
    assert_eq!(msgs.len(), 1, "expected one error message, got {msgs:?}");
    assert!(
        msgs[0].contains("random upper limit must be greater than or equal to -1"),
        "unexpected message: {}",
        msgs[0]
    );
}

/// Boundary: `upper == -1` does NOT error — the guard only rejects
/// `upper < -1` and the `i32::MAX` wrap. The random draw is `0..=0`, so
/// the count is deterministically 0 and the loop body runs exactly once
/// (count-0 Iterate quirk: `1 > -1` -> done). No error message.
#[test]
fn repeat_random_upper_minus_one_resolves_to_zero() {
    let f = fixture(
        Settings::default(),
        "\
REPEAT : 0 : 0 : 0 :  : 1 : -1
Keyboard : A : KeyDown
ENDREPEAT
Keyboard : B : KeyDown
",
    );
    f.engine.start();
    assert!(wait_for(|| finished_count(&f.events) == 1, 5000));
    assert_eq!(
        f.rig.send_keys(),
        with_stop_cleanup(vec![
            "(vk=65, KeyDown)".to_string(),
            "(vk=66, KeyDown)".to_string()
        ])
    );
    assert!(f.rig.messages().is_empty());
}

// ---------- unresolvable / non-numeric counts keep the stack consistent ----------

/// Clipboard mode with non-numeric clipboard text: `IsInteger()` fails
/// so `RepeatCount` keeps the setter-written 0 — no throw, but the
/// already-pushed command stays on `RepeatersStack`. Rust mirrors this:
/// `parse_integer` fails, `repeat_count` stays 0, the state is pushed
/// with count 0. Consequences, all asserted below:
///  - the body runs exactly once (`Iterate`: counter 1 > count-1 == -1),
///  - the state IS visible to `IF ITERATION EQUALS` inside the body
///    (iteration 0 -> `0 + 1 == 1` true -> C runs),
///  - `ENDREPEAT` pops it and playback continues normally.
///
/// (Prompt mode has no unresolvable path in this harness: C#
/// `PromptInt`/`NumericUpDown` and `PlaybackHost::prompt_int` both always
/// return an int — there is no cancel that leaves the count unset.)
#[test]
fn repeat_clipboard_non_numeric_count_runs_body_once() {
    let f = fixture(
        Settings::default(),
        "\
REPEAT : 0 : 0 : 1 :  : 0 : 0
IF ITERATION EQUALS : 1 : 0
Keyboard : C : KeyDown
ENDIF
Keyboard : A : KeyDown
ENDREPEAT
Keyboard : B : KeyDown
",
    );
    f.rig.set_clipboard("not-a-number");
    f.engine.start();
    assert!(wait_for(|| finished_count(&f.events) == 1, 5000));
    assert_eq!(
        f.rig.send_keys(),
        with_stop_cleanup(vec![
            "(vk=67, KeyDown)".to_string(), // C — IF ITERATION saw the pushed state
            "(vk=65, KeyDown)".to_string(), // A — body, once
            "(vk=66, KeyDown)".to_string()  // B — after ENDOREPEAT popped the state
        ])
    );
    // No error is shown: the specified clipboard branch swallows non-integers
    // silently (unlike the random-mode throw).
    assert!(f.rig.messages().is_empty());
}

// ---------- nested push ordering ----------

/// Nested REPEATs where the INNER one fails random-count resolution:
/// C# pushes `this` before resolving, so the phantom lands ON TOP of the
/// outer repeater. Verified ordering effects:
///  - `IF ITERATION EQUALS : 1` inside the inner body sees the phantom
///    (iteration 0 -> true) on BOTH outer passes — if the phantom were
///    absent, pass 2 would peek the outer state at iteration 1
///    (`1 + 1 != 1`) and skip C;
///  - the first `ENDREPEAT` pops the phantom (count 0 -> done
///    immediately), the second iterates the outer — A fires twice,
///    proving the outer counter survived the inner failure.
#[test]
fn nested_repeat_inner_random_failure_keeps_outer_count() {
    let f = fixture(
        Settings::default(),
        "\
REPEAT : 2 : 0 : 0 :  : 0 : 0
Keyboard : A : KeyDown
REPEAT : 0 : 0 : 0 :  : 1 : 2147483647
Keyboard : B : KeyDown
IF ITERATION EQUALS : 1 : 0
Keyboard : C : KeyDown
ENDIF
ENDREPEAT
ENDREPEAT
",
    );
    f.engine.start();
    assert!(wait_for(|| finished_count(&f.events) == 1, 5000));
    assert_eq!(
        f.rig.send_keys(),
        with_stop_cleanup(vec![
            "(vk=65, KeyDown)".to_string(),
            "(vk=66, KeyDown)".to_string(),
            "(vk=67, KeyDown)".to_string(),
            "(vk=65, KeyDown)".to_string(),
            "(vk=66, KeyDown)".to_string(),
            "(vk=67, KeyDown)".to_string(),
        ])
    );
    // One error message per outer pass — the inner REPEAT re-executes
    // (and re-fails) on every iteration.
    assert_eq!(f.rig.messages().len(), 2);
}

// ---------- sanity ----------

/// Plain fixed-count REPEAT still loops the body exactly N times.
#[test]
fn repeat_fixed_count_still_loops() {
    let f = fixture(
        Settings::default(),
        "\
REPEAT : 3 : 0 : 0 :  : 0 : 0
Keyboard : A : KeyDown
ENDREPEAT
",
    );
    f.engine.start();
    assert!(wait_for(|| finished_count(&f.events) == 1, 5000));
    assert_eq!(f.rig.send_keys().len(), 7); // 3 body + 3 stop-cleanup KeyUps + held-key release
    assert!(f
        .rig
        .send_keys()
        .iter()
        .take(3)
        .all(|k| k == "(vk=65, KeyDown)"));
    assert!(f.rig.messages().is_empty());
}

/// Programmatic construction path (same objects the parser builds):
/// `set_random_number_repeats(true)` zeroes `repeat_count` like the specified
/// setter, and the engine-level loop honours a small random upper bound
/// (upper=1 -> count in {0,1} -> body runs 1x either way thanks to the
/// count-0 quirk, so the assertion is "at most once, then continues").
#[test]
fn repeat_random_small_upper_completes() {
    let mut repeat = openrecorder_engine::commands_wait::RepeatCommand::new();
    repeat.random_repeats_upper_limit = 1;
    repeat.set_random_number_repeats(true);
    let rig = Rig::new();
    let engine = PlaybackEngine::new(
        Box::new(rig.clone()),
        Box::new(rig.clone()),
        Settings::default(),
    );
    engine.load_commands(vec![sc(repeat), key(65), sc(EndRepeatCommand), key(66)]);
    engine.start();
    assert!(wait_for(
        || engine.is_stopped() && !engine.worker_alive(),
        5000
    ));
    // Count resolves to 0 or 1; both run the body exactly once (count 0
    // and count 1 both satisfy `iteration 1 > count - 1`... count=1 gives
    // threshold 0 -> 1 > 0 done; count=0 gives threshold -1 -> done).
    // So A fires once regardless of the draw; B always fires.
    assert_eq!(
        rig.send_keys(),
        with_stop_cleanup(vec![
            "(vk=65, KeyDown)".to_string(),
            "(vk=66, KeyDown)".to_string()
        ])
    );
    assert!(rig.messages().is_empty());
}
