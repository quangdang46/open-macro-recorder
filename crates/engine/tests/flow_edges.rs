//! Integration tests: control-flow edge cases driven end-to-end through
//! `PlaybackEngine` on the clone-shared `Rig` host (same pattern as
//! `repeat_edges.rs` / `playback_semantics.rs`), parsing inline `.mcr`
//! text via `mcr::parse_commands`.
//!
//! Covered edges:
//! - GOTO forward/backward landing on the absolute label index (the
//!   engine applies `curr = jump` then `curr += 1`, so a returned index
//!   is the label's own index and execution resumes at label+1).
//! - GOTO with a missing label: `GotoCommand::process` returns `None`
//!   (a plain no-op — playback continues, no message).
//! - `REPEAT : 0` — the spec-faithful count-0 quirk: the body still runs
//!   EXACTLY ONCE (`RepeatState::iterate` threshold is `0 - 1 == -1`,
//!   so the first ENDOREPEAT already terminates the loop).
//! - Nested REPEAT, EXIT LOOP inside a REPEAT (incl. the
//!   `IF ITERATION EQUALS` guard), IF/ELSE/ENDIF branch selection, an
//!   IF with no matching ENDIF (the depth-counted skip lands on the LAST
//!   command index, so everything from the IF onward — including that
//!   last command — is skipped), and LABELs inside a REPEAT body.

use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use openrecorder_engine::host::{InputWatch, PlatformHost, PlaybackHost};
use openrecorder_engine::mcr;
use openrecorder_engine::playback::{PlaybackEngine, PlaybackEvent};
use openrecorder_engine::primitives::{HotkeyModifiers, KeyboardEventType, MouseEventCodes, Rect};
use openrecorder_engine::settings::Settings;
use openrecorder_engine::RecordedCall;
use openrecorder_engine::SharedCommand;

// ---------- Rig: clone-shared recording host (repeat_edges pattern) ----------

type HotkeyHandlers = Arc<Mutex<Vec<(i32, HotkeyModifiers, Box<dyn FnMut() + Send>)>>>;
type WatchHandlers = Arc<Mutex<Vec<Box<dyn FnMut() + Send>>>>;

#[derive(Clone)]
struct Rig {
    log: Arc<Mutex<Vec<RecordedCall>>>,
    started: Arc<Instant>,
    cursor: Arc<Mutex<Option<(i32, i32)>>>,
    clipboard: Arc<Mutex<Option<String>>>,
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

    fn call_count(&self, name: &str) -> usize {
        self.log
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.name == name)
            .count()
    }

    /// Some recorded call has `name` and its args contain `needle`.
    fn log_contains(&self, name: &str, needle: &str) -> bool {
        self.log
            .lock()
            .unwrap()
            .iter()
            .any(|c| c.name == name && c.args.contains(needle))
    }

    fn set_clipboard(&self, text: &str) {
        *self.clipboard.lock().unwrap() = Some(text.to_string());
    }

    /// `send_key` calls as `"(vk=.., ..)"` args in order.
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
/// releases any key the macro still holds (KeyDown without KeyUp) in
/// reverse press order — append both to expected `send_keys()` lists.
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
    fn send_mouse_button(&self, code: MouseEventCodes, delta: i32) {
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
        // No host-side stop latch: every real host delegates
        // `is_stopped()` to the engine (the UI/launcher hosts read
        // `engine.is_stopped()`; headless installs `|| false` and
        // the engine's `PlaybackProxy` ORs its own stop flag, which
        // `start()` resets per run). A latch here that only
        // `stop_playback` sets would stay set across a restart and
        // suppress the whole second run — the red breakpoint pin
        // this rig once produced.
        false
    }
    fn pause_playback(&mut self) {
        self.rec("pb:pause_playback", "()".into());
    }
    fn resume_playback(&mut self) {
        self.rec("pb:resume_playback", "()".into());
    }
    fn stop_playback(&mut self) {
        // Record only: the proxy sets the engine stop flag after
        // this callback, like the headless host's invoke-and-discard
        // `stop_playback`.
        self.rec("pb:stop_playback", "()".into());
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

fn fixture(mcr_text: &str) -> Fixture {
    let rig = Rig::new();
    let engine = PlaybackEngine::new(
        Box::new(rig.clone()),
        Box::new(rig.clone()),
        Settings::default(),
    );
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

fn start_and_wait(f: &Fixture) {
    f.engine.start();
    assert!(
        wait_for(|| finished_count(&f.events) == 1, 5000),
        "playback did not finish"
    );
}

fn key(vk: i32) -> String {
    format!("(vk={vk}, KeyDown)")
}

// VK codes used below: Z=90, A=65, B=66, C=67.

// ---------- GOTO ----------

/// Forward GOTO: `GOTO : end` returns the LABEL's absolute index; the
/// engine's `curr = jump; curr += 1` resumes at the command AFTER the
/// label, so B is skipped and A, C run.
#[test]
fn goto_forward_skips_to_command_after_label() {
    let f = fixture(
        "\
Keyboard : A : KeyDown
GOTO : end
Keyboard : B : KeyDown
LABEL : end
Keyboard : C : KeyDown
",
    );
    start_and_wait(&f);
    assert_eq!(f.rig.send_keys(), with_stop_cleanup(vec![key(65), key(67)]));
    assert!(f.rig.messages().is_empty());
}

/// Backward GOTO with a clipboard-driven exit: `INCREMENT CLIPBOARD`
/// counts 1..=3; `IF CLIPBOARD EQUALS : 3` + ELSE routes iterations 1-2
/// back through `GOTO : top` and iteration 3 forward through
/// `GOTO : done`. Proves the backward jump lands on the label's absolute
/// index (execution resumes at label+1 = INCREMENT, not on the LABEL
/// itself — a LABEL re-run would be invisible anyway — and not off by
/// one onto a skipped command) and that the +1 protocol holds in both
/// directions.
#[test]
fn goto_backward_loops_until_state_exit() {
    let f = fixture(
        "\
LABEL : top
INCREMENT CLIPBOARD : 1
IF CLIPBOARD EQUALS : 3 : 0 : 0
GOTO : done
ELSE
GOTO : top
ENDIF
LABEL : done
Keyboard : Z : KeyDown
",
    );
    f.rig.set_clipboard("0");
    start_and_wait(&f);
    // Exactly three loop-backs (clipboard "1","2","3" written back) then Z.
    assert_eq!(f.rig.call_count("clipboard_set_text"), 3);
    assert!(f.rig.log_contains("clipboard_set_text", "\"3\""));
    assert_eq!(f.rig.send_keys(), with_stop_cleanup(vec![key(90)]));
    assert!(f.rig.messages().is_empty());
}

/// `GotoCommand::process` returns `None` when the label is absent from
/// `label_commands` — a silent no-op: playback continues at the NEXT
/// command, finishes normally and shows no error.
#[test]
fn goto_missing_label_is_a_noop() {
    let f = fixture(
        "\
Keyboard : A : KeyDown
GOTO : nowhere
Keyboard : B : KeyDown
",
    );
    start_and_wait(&f);
    assert_eq!(f.rig.send_keys(), with_stop_cleanup(vec![key(65), key(66)]));
    assert!(f.rig.messages().is_empty());
}

/// GOTO inside a REPEAT to a label OUTSIDE the repeat body pops the
/// repeater (counter reset) before jumping — the loop does not resume.
/// Here the repeat would otherwise run the body twice; the GOTO exits
/// on the first pass.
#[test]
fn goto_out_of_repeat_pops_repeater() {
    let f = fixture(
        "\
REPEAT : 5 : 0 : 0 :  : 0 : 0
Keyboard : A : KeyDown
GOTO : out
ENDREPEAT
LABEL : out
Keyboard : B : KeyDown
",
    );
    start_and_wait(&f);
    // A once (not 5x — the repeater was popped), then B.
    assert_eq!(f.rig.send_keys(), with_stop_cleanup(vec![key(65), key(66)]));
    assert!(f.rig.messages().is_empty());
}

// ---------- REPEAT ----------

/// `REPEAT : 0` does NOT skip the body — verified quirk: `RepeatState`
/// is pushed with count 0 and the body's commands run once; the first
/// ENDOREPEAT's `Iterate()` (`iteration 1 > count-1 == -1`) terminates
/// immediately. Matches the specified `RepeatersStack` push-before-count
/// semantics documented in `repeat_edges.rs`.
#[test]
fn repeat_zero_count_runs_body_once() {
    let f = fixture(
        "\
REPEAT : 0 : 0 : 0 :  : 0 : 0
Keyboard : A : KeyDown
ENDREPEAT
Keyboard : B : KeyDown
",
    );
    start_and_wait(&f);
    assert_eq!(f.rig.send_keys(), with_stop_cleanup(vec![key(65), key(66)]));
    assert!(f.rig.messages().is_empty());
}

/// Nested REPEAT: outer 2 x inner 3 -> A,B,B,B per outer pass.
#[test]
fn nested_repeat_multiplies_iterations() {
    let f = fixture(
        "\
REPEAT : 2 : 0 : 0 :  : 0 : 0
Keyboard : A : KeyDown
REPEAT : 3 : 0 : 0 :  : 0 : 0
Keyboard : B : KeyDown
ENDREPEAT
ENDREPEAT
",
    );
    start_and_wait(&f);
    assert_eq!(
        f.rig.send_keys(),
        with_stop_cleanup(vec![
            key(65),
            key(66),
            key(66),
            key(66),
            key(65),
            key(66),
            key(66),
            key(66),
        ])
    );
    assert!(f.rig.messages().is_empty());
}

/// EXIT LOOP guarded by `IF ITERATION EQUALS : 2`: iteration 1 completes
/// normally — A, then the false IF skips to ENDIF and B (still inside
/// the loop body) runs — iteration 2 runs A then EXIT LOOP pops the
/// repeater and jumps past the matching ENDOREPEAT, so B and further
/// iterations never run again; C after the loop does.
#[test]
fn exit_loop_inside_repeat_breaks_early() {
    let f = fixture(
        "\
REPEAT : 5 : 0 : 0 :  : 0 : 0
Keyboard : A : KeyDown
IF ITERATION EQUALS : 2 : 0
EXIT LOOP
ENDIF
Keyboard : B : KeyDown
ENDREPEAT
Keyboard : C : KeyDown
",
    );
    start_and_wait(&f);
    assert_eq!(
        f.rig.send_keys(),
        with_stop_cleanup(vec![key(65), key(66), key(65), key(67)])
    );
    assert!(f.rig.messages().is_empty());
}

/// EXIT LOOP inside the INNER of two nested REPEATs breaks only the
/// inner loop: the outer loop still runs its full count, re-entering
/// the inner REPEAT (fresh counter) on the second pass.
#[test]
fn exit_loop_in_inner_repeat_breaks_only_inner() {
    let f = fixture(
        "\
REPEAT : 2 : 0 : 0 :  : 0 : 0
Keyboard : A : KeyDown
REPEAT : 5 : 0 : 0 :  : 0 : 0
Keyboard : B : KeyDown
EXIT LOOP
Keyboard : X : KeyDown
ENDREPEAT
Keyboard : C : KeyDown
ENDREPEAT
Keyboard : Z : KeyDown
",
    );
    start_and_wait(&f);
    assert_eq!(
        f.rig.send_keys(),
        with_stop_cleanup(vec![
            key(65),
            key(66),
            key(67),
            key(65),
            key(66),
            key(67),
            key(90),
        ])
    );
    assert!(f.rig.messages().is_empty());
}

/// EXIT LOOP in the OUTER body after the inner loop finished breaks
/// the outer loop: the depth-counted scan skips the (already-run)
/// inner pair's ENDREPEAT only when it is ahead — here the matching
/// ENDREPEAT is the outer one, and the outer repeater is popped.
#[test]
fn exit_loop_in_outer_body_after_inner_breaks_outer() {
    let f = fixture(
        "\
REPEAT : 3 : 0 : 0 :  : 0 : 0
REPEAT : 2 : 0 : 0 :  : 0 : 0
Keyboard : B : KeyDown
ENDREPEAT
Keyboard : A : KeyDown
EXIT LOOP
Keyboard : C : KeyDown
ENDREPEAT
Keyboard : Z : KeyDown
",
    );
    start_and_wait(&f);
    assert_eq!(
        f.rig.send_keys(),
        with_stop_cleanup(vec![key(66), key(66), key(65), key(90)])
    );
    assert!(f.rig.messages().is_empty());
}

// ---------- IF / ELSE / ENDIF ----------

/// IF false -> ELSE branch: `IF PROCESS EXISTS` reports false (host
/// default), the IF's depth-counted skip lands ON the ELSE index and the
/// engine's +1 resumes inside the else-branch (B), then ENDIF is a
/// no-op and C runs. A (the true-branch body) is skipped.
#[test]
fn if_false_takes_else_branch() {
    let f = fixture(
        "\
IF PROCESS EXISTS : no_such_process_xyz
Keyboard : A : KeyDown
ELSE
Keyboard : B : KeyDown
ENDIF
Keyboard : C : KeyDown
",
    );
    start_and_wait(&f);
    assert!(f.rig.log_contains("process_exists", "no_such_process_xyz"));
    assert_eq!(f.rig.send_keys(), with_stop_cleanup(vec![key(66), key(67)]));
    assert!(f.rig.messages().is_empty());
}

/// IF true -> true-branch body runs; the ELSE command then skips to the
/// matching ENDIF (depth-counted), so B is skipped and C runs.
#[test]
fn if_true_skips_else_branch() {
    let f = fixture(
        "\
IF PROCESS EXISTS : some_process
Keyboard : A : KeyDown
ELSE
Keyboard : B : KeyDown
ENDIF
Keyboard : C : KeyDown
",
    );
    f.rig.process_exists_result.store(true, Ordering::SeqCst);
    start_and_wait(&f);
    assert_eq!(f.rig.send_keys(), with_stop_cleanup(vec![key(65), key(67)]));
    assert!(f.rig.messages().is_empty());
}

/// Malformed IF with NO ENDIF and a false condition:
/// `skip_to_else_or_endif` finds no depth-0 ELSE/ENDIF, so it returns the
/// LAST command index; the engine's +1 exits the command loop — every
/// command from the IF onward (including the last one) is skipped. Only
/// the pre-IF key runs. No error is shown.
#[test]
fn if_false_without_endif_skips_to_end() {
    let f = fixture(
        "\
Keyboard : Z : KeyDown
IF PROCESS EXISTS : no_such_process_xyz
Keyboard : A : KeyDown
Keyboard : B : KeyDown
",
    );
    start_and_wait(&f);
    assert_eq!(f.rig.send_keys(), with_stop_cleanup(vec![key(90)]));
    assert!(f.rig.messages().is_empty());
}

/// Same malformed shape but the condition is TRUE: no jump happens, so
/// the body runs normally to the end of the list — a missing ENDIF only
/// matters on the false path.
#[test]
fn if_true_without_endif_runs_body_to_end() {
    let f = fixture(
        "\
IF PROCESS EXISTS : some_process
Keyboard : A : KeyDown
Keyboard : B : KeyDown
",
    );
    f.rig.process_exists_result.store(true, Ordering::SeqCst);
    start_and_wait(&f);
    assert_eq!(f.rig.send_keys(), with_stop_cleanup(vec![key(65), key(66)]));
    assert!(f.rig.messages().is_empty());
}

/// IF false with an ELSE but still no ENDIF: the IF's skip lands ON the
/// ELSE index and +1 enters the else-body; since the ELSE command itself
/// is never processed, its own `skip_to_endif` never runs — the else
/// body simply executes to the end of the list.
#[test]
fn if_false_else_without_endif_runs_else_body() {
    let f = fixture(
        "\
IF PROCESS EXISTS : no_such_process_xyz
Keyboard : A : KeyDown
ELSE
Keyboard : B : KeyDown
",
    );
    start_and_wait(&f);
    assert_eq!(f.rig.send_keys(), with_stop_cleanup(vec![key(66)]));
    assert!(f.rig.messages().is_empty());
}

// ---------- LABEL inside REPEAT ----------

/// A LABEL inside a REPEAT body resolves through the load-time label
/// map on every pass, and a GOTO whose target stays inside the repeat
/// boundaries does NOT pop the repeater — the loop keeps iterating.
/// Per pass: LABEL (no-op), A, GOTO : skip -> ENDOREPEAT; B is skipped.
/// Two passes -> A,A then C after the loop.
#[test]
fn label_inside_repeat_and_goto_within_bounds() {
    let f = fixture(
        "\
REPEAT : 2 : 0 : 0 :  : 0 : 0
LABEL : top
Keyboard : A : KeyDown
GOTO : skip
Keyboard : B : KeyDown
LABEL : skip
ENDREPEAT
Keyboard : C : KeyDown
",
    );
    start_and_wait(&f);
    assert_eq!(
        f.rig.send_keys(),
        with_stop_cleanup(vec![key(65), key(65), key(67)])
    );
    assert!(f.rig.messages().is_empty());
}

// ---------- malformed / unmatched structure (control-flow audit) ----------

/// A stray ELSE (no enclosing IF) still runs `skip_to_endif`: the
/// commands between ELSE and ENDIF are skipped, execution resumes
/// after ENDIF. No error is shown.
#[test]
fn stray_else_skips_to_endif() {
    let f = fixture(
        "\
Keyboard : A : KeyDown
ELSE
Keyboard : B : KeyDown
ENDIF
Keyboard : C : KeyDown
",
    );
    start_and_wait(&f);
    assert_eq!(f.rig.send_keys(), with_stop_cleanup(vec![key(65), key(67)]));
    assert!(f.rig.messages().is_empty());
}

/// A stray ENDREPEAT with an empty repeater stack is a plain no-op.
#[test]
fn stray_endrepeat_is_noop() {
    let f = fixture(
        "\
Keyboard : A : KeyDown
ENDREPEAT
Keyboard : B : KeyDown
",
    );
    start_and_wait(&f);
    assert_eq!(f.rig.send_keys(), with_stop_cleanup(vec![key(65), key(66)]));
    assert!(f.rig.messages().is_empty());
}

/// EXIT LOOP outside any REPEAT with no ENDREPEAT ahead: the scan
/// finds nothing and returns the last index, so the rest of the macro
/// is silently skipped (documented parity).
#[test]
fn exit_loop_outside_repeat_without_endrepeat_truncates() {
    let f = fixture(
        "\
Keyboard : A : KeyDown
EXIT LOOP
Keyboard : B : KeyDown
",
    );
    start_and_wait(&f);
    assert_eq!(f.rig.send_keys(), with_stop_cleanup(vec![key(65)]));
    assert!(f.rig.messages().is_empty());
}

/// EXIT LOOP outside any REPEAT but with a later REPEAT..ENDREPEAT:
/// the forward scan counts that later REPEAT as nesting, so its
/// ENDREPEAT only brings the depth back to 0 and no depth-0
/// ENDREPEAT is ever found — the unterminated path returns the last
/// index and the rest of the macro (including the later loop) is
/// silently skipped, exactly like the no-ENDREPEAT case above.
#[test]
fn exit_loop_outside_repeat_with_later_loop_truncates() {
    let f = fixture(
        "\
Keyboard : A : KeyDown
EXIT LOOP
Keyboard : B : KeyDown
REPEAT : 2 : 0 : 0 :  : 0 : 0
Keyboard : C : KeyDown
ENDREPEAT
Keyboard : Z : KeyDown
",
    );
    start_and_wait(&f);
    assert_eq!(f.rig.send_keys(), with_stop_cleanup(vec![key(65)]));
    assert!(f.rig.messages().is_empty());
}

/// GOTO from outside into a REPEAT body: no repeater is pushed, so
/// ENDREPEAT is a no-op and the body tail runs exactly once.
#[test]
fn goto_into_repeat_body_runs_once() {
    let f = fixture(
        "\
GOTO : inside
REPEAT : 3 : 0 : 0 :  : 0 : 0
LABEL : inside
Keyboard : A : KeyDown
ENDREPEAT
Keyboard : B : KeyDown
",
    );
    start_and_wait(&f);
    assert_eq!(f.rig.send_keys(), with_stop_cleanup(vec![key(65), key(66)]));
    assert!(f.rig.messages().is_empty());
}

/// EXIT LOOP reached by GOTO into a REPEAT body whose REPEAT never
/// executed: the forward scan finds that loop's ENDREPEAT, but the
/// repeater stack is empty, so — like EXIT LOOP before a stray
/// ENDREPEAT — it reports the empty-stack error and playback
/// continues at the next row instead of jumping. The body tail and
/// the row after ENDREPEAT each run once; no hang, no silent skip.
#[test]
fn exit_loop_after_goto_into_repeat_body_reports_and_continues() {
    let f = fixture(
        "\
GOTO : inside
REPEAT : 3 : 0 : 0 :  : 0 : 0
LABEL : inside
EXIT LOOP
Keyboard : A : KeyDown
ENDREPEAT
Keyboard : B : KeyDown
",
    );
    start_and_wait(&f);
    assert_eq!(f.rig.send_keys(), with_stop_cleanup(vec![key(65), key(66)]));
    let messages = f.rig.messages();
    assert_eq!(messages.len(), 1, "messages: {messages:?}");
    assert!(
        messages[0].contains("Error executing command 'EXIT LOOP'"),
        "messages: {messages:?}"
    );
}

/// Nested IF: a false outer condition skips the whole inner
/// IF/ELSE/ENDIF and lands in the OUTER else branch.
#[test]
fn nested_if_false_outer_takes_outer_else() {
    let f = fixture(
        "\
IF PROCESS EXISTS : no_such_process_xyz
IF PROCESS EXISTS : some_process
Keyboard : A : KeyDown
ELSE
Keyboard : B : KeyDown
ENDIF
ELSE
Keyboard : C : KeyDown
ENDIF
Keyboard : Z : KeyDown
",
    );
    start_and_wait(&f);
    assert_eq!(f.rig.send_keys(), with_stop_cleanup(vec![key(67), key(90)]));
    assert!(f.rig.messages().is_empty());
}

/// A negative fixed REPEAT count behaves like 0: the body runs once
/// (first ENDREPEAT already passes the `count - 1` threshold).
#[test]
fn repeat_negative_count_runs_body_once() {
    let f = fixture(
        "\
REPEAT : -5 : 0 : 0 :  : 0 : 0
Keyboard : A : KeyDown
ENDREPEAT
Keyboard : B : KeyDown
",
    );
    start_and_wait(&f);
    assert_eq!(f.rig.send_keys(), with_stop_cleanup(vec![key(65), key(66)]));
    assert!(f.rig.messages().is_empty());
}

/// Duplicate LABELs: the first registration wins, so GOTO lands on
/// the first label even though a second identical label exists later.
#[test]
fn duplicate_label_first_wins() {
    let f = fixture(
        "\
GOTO : dup
LABEL : dup
Keyboard : A : KeyDown
GOTO : end
LABEL : dup
Keyboard : B : KeyDown
LABEL : end
Keyboard : C : KeyDown
",
    );
    start_and_wait(&f);
    assert_eq!(f.rig.send_keys(), with_stop_cleanup(vec![key(65), key(67)]));
    assert!(f.rig.messages().is_empty());
}

/// Label lookup is case-sensitive: GOTO : Top does not find LABEL : top
/// and is a no-op, so execution falls through.
#[test]
fn goto_label_lookup_is_case_sensitive() {
    let f = fixture(
        "\
GOTO : Top
Keyboard : A : KeyDown
GOTO : end
LABEL : top
Keyboard : B : KeyDown
LABEL : end
Keyboard : C : KeyDown
",
    );
    start_and_wait(&f);
    assert_eq!(f.rig.send_keys(), with_stop_cleanup(vec![key(65), key(67)]));
    assert!(f.rig.messages().is_empty());
}

/// Label names match EXACTLY at playback — no trimming, no invisible-
/// character folding, no space-lookalike folding (unlike Find, which
/// normalizes all of those for searching). A GOTO whose name differs
/// from every LABEL only by padding / a trailing space / a zero-width
/// space / a non-breaking space is a missing label: it falls through.
/// The identically-spelled pair jumps. This is the user-visible side
/// of the dialog split (LABEL stores trimmed, GOTO stores verbatim):
/// padding typed into the GOTO dialog never matches the trimmed
/// LABEL, while padding authored in the file on BOTH rows does.
#[test]
fn goto_label_names_match_whitespace_and_invisibles_exactly() {
    let cases: &[(&str, &[i32])] = &[
        // Padded GOTO, plain LABEL: miss, fall through (A, then C).
        (
            "GOTO :  top\nKeyboard : A : KeyDown\nGOTO : end\nLABEL : top\nKeyboard : B : KeyDown\nLABEL : end\nKeyboard : C : KeyDown\n",
            &[65, 67],
        ),
        // Padded on both rows: hit, A skipped.
        (
            "GOTO :  top\nKeyboard : A : KeyDown\nLABEL :  top\nKeyboard : B : KeyDown\n",
            &[66],
        ),
        // Trailing space on the LABEL only: miss.
        (
            "GOTO : top\nKeyboard : A : KeyDown\nGOTO : end\nLABEL : top \nKeyboard : B : KeyDown\nLABEL : end\nKeyboard : C : KeyDown\n",
            &[65, 67],
        ),
        // Trailing space on both rows: hit.
        (
            "GOTO : top \nKeyboard : A : KeyDown\nLABEL : top \nKeyboard : B : KeyDown\n",
            &[66],
        ),
        // Zero-width space inside the LABEL name: the plain spelling
        // misses, the identical spelling hits.
        (
            "GOTO : top\nKeyboard : A : KeyDown\nGOTO : end\nLABEL : t\u{200b}op\nKeyboard : B : KeyDown\nLABEL : end\nKeyboard : C : KeyDown\n",
            &[65, 67],
        ),
        (
            "GOTO : t\u{200b}op\nKeyboard : A : KeyDown\nLABEL : t\u{200b}op\nKeyboard : B : KeyDown\n",
            &[66],
        ),
        // Non-breaking space is not a plain space.
        (
            "GOTO : a b\nKeyboard : A : KeyDown\nGOTO : end\nLABEL : a\u{a0}b\nKeyboard : B : KeyDown\nLABEL : end\nKeyboard : C : KeyDown\n",
            &[65, 67],
        ),
    ];
    for (text, expected) in cases {
        let f = fixture(text);
        start_and_wait(&f);
        let expected: Vec<String> = expected.iter().map(|vk| key(*vk)).collect();
        assert_eq!(f.rig.send_keys(), with_stop_cleanup(expected), "{text:?}");
        assert!(f.rig.messages().is_empty(), "{text:?}");
    }
}

/// Empty / blank label names from a hand-edited file (the dialogs
/// reject blank names, so these are file-only shapes): `LABEL : `
/// loads as the empty name, `GOTO : ` targets it, and the pair is a
/// working jump; a single-space name on both rows likewise. The
/// bare `LABEL` displayed row (blank detail column) loads as the
/// empty name too. But the truncated spellings `LABEL :` and
/// `GOTO :` (no trailing space) are parse errors, so the whole
/// macro fails to load rather than silently dropping the row.
#[test]
fn empty_and_blank_label_names_from_file() {
    // Empty name on both rows: GOTO lands past B.
    let f = fixture("GOTO : \nKeyboard : B : KeyDown\nLABEL : \nKeyboard : C : KeyDown\n");
    start_and_wait(&f);
    assert_eq!(f.rig.send_keys(), with_stop_cleanup(vec![key(67)]));
    assert!(f.rig.messages().is_empty());

    // Single-space name on both rows: GOTO lands past B.
    let f = fixture("GOTO :  \nKeyboard : B : KeyDown\nLABEL :  \nKeyboard : C : KeyDown\n");
    start_and_wait(&f);
    assert_eq!(f.rig.send_keys(), with_stop_cleanup(vec![key(67)]));
    assert!(f.rig.messages().is_empty());

    openrecorder_engine::register_command_parsers();
    assert_eq!(mcr::parse_commands("LABEL\n").unwrap().len(), 1);
    for text in ["LABEL :\n", "GOTO :\n"] {
        assert!(
            mcr::parse_commands(text).is_err(),
            "{text:?} must be a parse error"
        );
    }
}

/// GOTO crossing IF structure: there is no IF state on the playback
/// stack, so jumping into a branch runs it regardless of the
/// condition (which is never evaluated), jumping into the ELSE
/// branch does not trigger the ELSE skip, and jumping out of a
/// branch to a label still inside the enclosing REPEAT keeps the
/// repeater iterating.
#[test]
fn goto_crossing_if_branches() {
    // Into the IF body from outside: A runs even though the
    // condition is false (and is never evaluated); the ELSE row
    // then skips B as usual.
    let f = fixture(
        "\
GOTO : in
IF PROCESS EXISTS : no_such_process_xyz
LABEL : in
Keyboard : A : KeyDown
ELSE
Keyboard : B : KeyDown
ENDIF
Keyboard : C : KeyDown
",
    );
    start_and_wait(&f);
    assert!(!f.rig.log_contains("process_exists", "no_such_process_xyz"));
    assert_eq!(f.rig.send_keys(), with_stop_cleanup(vec![key(65), key(67)]));
    assert!(f.rig.messages().is_empty());

    // Into the ELSE branch: the ELSE row itself never processes, so
    // its skip-to-ENDIF never fires and B runs.
    let f = fixture(
        "\
GOTO : els
IF PROCESS EXISTS : no_such_process_xyz
Keyboard : A : KeyDown
ELSE
LABEL : els
Keyboard : B : KeyDown
ENDIF
Keyboard : C : KeyDown
",
    );
    start_and_wait(&f);
    assert_eq!(f.rig.send_keys(), with_stop_cleanup(vec![key(66), key(67)]));
    assert!(f.rig.messages().is_empty());

    // Out of the IF body to a label inside the enclosing REPEAT:
    // the repeater is kept, so C runs once per pass.
    let f = fixture(
        "\
REPEAT : 2 : 0 : 0 :  : 0 : 0
IF PROCESS EXISTS : some_process
GOTO : out
Keyboard : A : KeyDown
ELSE
Keyboard : B : KeyDown
ENDIF
LABEL : out
Keyboard : C : KeyDown
ENDREPEAT
Keyboard : D : KeyDown
",
    );
    f.rig.process_exists_result.store(true, Ordering::SeqCst);
    start_and_wait(&f);
    assert_eq!(
        f.rig.send_keys(),
        with_stop_cleanup(vec![key(67), key(67), key(68)])
    );
    assert!(f.rig.messages().is_empty());
}

/// GOTO to a label on the LAST row: the jump lands on the label,
/// the engine's +1 steps past the end, and playback finishes
/// normally (no out-of-range, no wrap into another pass).
#[test]
fn goto_label_on_last_row_ends_playback() {
    let f = fixture(
        "\
GOTO : end
Keyboard : A : KeyDown
LABEL : end
",
    );
    start_and_wait(&f);
    assert_eq!(f.rig.send_keys(), with_stop_cleanup(vec![]));
    assert!(f.rig.messages().is_empty());
}

/// Re-entering a REPEAT via a backward GOTO to a label before it
/// starts the loop fresh each time: the clipboard counter exits
/// after the second entry, and A has run the full count twice —
/// no repeater state from the first entry leaks into the second.
#[test]
fn goto_back_before_repeat_reenters_it_fresh() {
    let f = fixture(
        "\
LABEL : top
REPEAT : 2 : 0 : 0 :  : 0 : 0
Keyboard : A : KeyDown
ENDREPEAT
INCREMENT CLIPBOARD : 1
IF CLIPBOARD EQUALS : 2 : 0 : 0
GOTO : done
ELSE
GOTO : top
ENDIF
LABEL : done
Keyboard : B : KeyDown
",
    );
    f.rig.set_clipboard("0");
    start_and_wait(&f);
    assert_eq!(
        f.rig.send_keys(),
        with_stop_cleanup(vec![key(65), key(65), key(65), key(65), key(66)])
    );
    assert!(f.rig.messages().is_empty());
}

/// A tight LABEL/GOTO self-loop must also PAUSE promptly (not only
/// stop): the worker checks the pause flag at every command
/// boundary, parks without finishing, resumes into the same loop,
/// and a later stop still ends it.
#[test]
fn tight_goto_loop_pauses_and_resumes() {
    let f = fixture(
        "\
LABEL : top
GOTO : top
",
    );
    f.engine.start();
    std::thread::sleep(Duration::from_millis(100));
    f.engine.pause();
    assert!(
        wait_for(|| f.engine.is_paused(), 2000),
        "tight GOTO loop did not pause"
    );
    assert_eq!(finished_count(&f.events), 0);
    f.engine.resume();
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(finished_count(&f.events), 0);
    f.engine.stop();
    assert!(
        wait_for(|| finished_count(&f.events) == 1, 2000),
        "tight GOTO loop did not stop after resume"
    );
}

/// IF ITERATION EQUALS with MOD and iteration number 0 (only reachable
/// from a hand-edited file — the edit dialog clamps to >= 1): the
/// condition cannot be evaluated, so playback must take the ELSE
/// branch and report the error, NOT fall through into the IF body as
/// if the condition were true.
#[test]
fn if_iteration_mod_zero_takes_else_branch_and_reports() {
    let f = fixture(
        "\
REPEAT : 2 : 0 : 0 :  : 0 : 0
IF ITERATION EQUALS : 0 : 1
Keyboard : A : KeyDown
ELSE
Keyboard : B : KeyDown
ENDIF
ENDREPEAT
Keyboard : C : KeyDown
",
    );
    start_and_wait(&f);
    assert_eq!(
        f.rig.send_keys(),
        with_stop_cleanup(vec![key(66), key(66), key(67)])
    );
    assert!(!f.rig.messages().is_empty());
}

/// IF FILE EXISTS with a bare wildcard cannot be evaluated (empty
/// directory part): playback must report the error and take the ELSE
/// branch, NOT fall through into the IF body as if the file existed.
#[test]
fn if_file_exists_bare_wildcard_takes_else_branch_and_reports() {
    let f = fixture(
        "\
IF FILE EXISTS : *.txt
Keyboard : A : KeyDown
ELSE
Keyboard : B : KeyDown
ENDIF
Keyboard : C : KeyDown
",
    );
    start_and_wait(&f);
    assert_eq!(f.rig.send_keys(), with_stop_cleanup(vec![key(66), key(67)]));
    assert!(f
        .rig
        .messages()
        .iter()
        .any(|m| m.contains("IF FILE EXISTS")));
}

/// A tight LABEL/GOTO loop with no delay must stay stoppable: the
/// worker checks the stop flag at every command boundary.
#[test]
fn tight_goto_loop_stops_promptly() {
    let f = fixture(
        "\
LABEL : top
GOTO : top
",
    );
    f.engine.start();
    std::thread::sleep(Duration::from_millis(200));
    f.engine.stop();
    assert!(
        wait_for(|| finished_count(&f.events) == 1, 2000),
        "tight GOTO loop did not stop"
    );
}

/// A huge REPEAT with an empty body must stay stoppable for the same
/// reason (ENDREPEAT/REPEAT boundaries check the stop flag).
#[test]
fn huge_repeat_empty_body_stops_promptly() {
    let f = fixture(
        "\
REPEAT : 2000000000 : 0 : 0 :  : 0 : 0
ENDREPEAT
",
    );
    f.engine.start();
    std::thread::sleep(Duration::from_millis(200));
    f.engine.stop();
    assert!(
        wait_for(|| finished_count(&f.events) == 1, 2000),
        "huge REPEAT did not stop"
    );
}

// ---------- GOTO out of nested REPEATs (control-flow audit) ----------

/// GOTO from an inner REPEAT to a label in the OUTER loop body (past
/// the inner ENDREPEAT) must pop only the inner repeater: the outer
/// loop still iterates its full count. If the inner repeater stays on
/// the stack, the outer ENDREPEAT pops/iterates the INNER loop
/// instead, so the body runs inner-count times and the outer count is
/// lost (A,B x3 then C, instead of A,B x2 then C).
#[test]
fn goto_from_inner_repeat_to_outer_body_pops_only_inner() {
    let f = fixture(
        "\
REPEAT : 2 : 0 : 0 :  : 0 : 0
REPEAT : 3 : 0 : 0 :  : 0 : 0
Keyboard : A : KeyDown
GOTO : mid
ENDREPEAT
LABEL : mid
Keyboard : B : KeyDown
ENDREPEAT
Keyboard : C : KeyDown
",
    );
    start_and_wait(&f);
    assert_eq!(
        f.rig.send_keys(),
        with_stop_cleanup(vec![key(65), key(66), key(65), key(66), key(67)])
    );
    assert!(f.rig.messages().is_empty());
}

/// GOTO from a nested REPEAT to a label past BOTH loops must pop both
/// repeaters. A leftover outer repeater is observable after the jump:
/// `IF ITERATION EQUALS : 1` would still see it (iteration 0) and take
/// the true branch even though no loop is active any more.
#[test]
fn goto_out_of_nested_repeat_pops_both_repeaters() {
    let f = fixture(
        "\
REPEAT : 2 : 0 : 0 :  : 0 : 0
REPEAT : 3 : 0 : 0 :  : 0 : 0
Keyboard : A : KeyDown
GOTO : out
ENDREPEAT
ENDREPEAT
LABEL : out
IF ITERATION EQUALS : 1 : 0
Keyboard : B : KeyDown
ELSE
Keyboard : C : KeyDown
ENDIF
",
    );
    start_and_wait(&f);
    assert_eq!(f.rig.send_keys(), with_stop_cleanup(vec![key(65), key(67)]));
    assert!(f.rig.messages().is_empty());
}

/// Same jump, but an unrelated REPEAT..ENDREPEAT sits after the target
/// label. The boundary of each active loop is its MATCHING ENDREPEAT,
/// so the later loop must not make the target look "inside" the
/// nested loops: both repeaters pop, the later loop runs its own
/// count, and no stale repeater remains for IF ITERATION afterwards.
#[test]
fn goto_out_of_nested_repeat_before_later_loop_pops_both() {
    let f = fixture(
        "\
REPEAT : 2 : 0 : 0 :  : 0 : 0
REPEAT : 3 : 0 : 0 :  : 0 : 0
Keyboard : A : KeyDown
GOTO : out
ENDREPEAT
ENDREPEAT
LABEL : out
Keyboard : B : KeyDown
REPEAT : 2 : 0 : 0 :  : 0 : 0
Keyboard : C : KeyDown
ENDREPEAT
IF ITERATION EQUALS : 1 : 0
Keyboard : D : KeyDown
ELSE
Keyboard : E : KeyDown
ENDIF
",
    );
    start_and_wait(&f);
    assert_eq!(
        f.rig.send_keys(),
        with_stop_cleanup(vec![key(65), key(66), key(67), key(67), key(69)])
    );
    assert!(f.rig.messages().is_empty());
}

// ---------- crossing IF/REPEAT structure (control-flow audit 2) ----------

/// Crossing structure: the ELSE/ENDIF sits AFTER the loop's ENDREPEAT,
/// so a false IF skips clean over the ENDREPEAT. The jump leaves the
/// loop, so its repeater must pop (like GOTO out of a loop) — a stale
/// entry is observable afterwards: `IF ITERATION EQUALS : 1` would
/// still see iteration 0 and take the true branch (C) even though no
/// loop is active any more. Expected: B (else branch), then D.
#[test]
fn if_false_skip_crossing_endrepeat_pops_repeater() {
    let f = fixture(
        "\
REPEAT : 2 : 0 : 0 :  : 0 : 0
IF PROCESS EXISTS : no_such_process_xyz
Keyboard : A : KeyDown
ENDREPEAT
ELSE
Keyboard : B : KeyDown
ENDIF
IF ITERATION EQUALS : 1 : 0
Keyboard : C : KeyDown
ELSE
Keyboard : D : KeyDown
ENDIF
",
    );
    start_and_wait(&f);
    assert_eq!(f.rig.send_keys(), with_stop_cleanup(vec![key(66), key(68)]));
    assert!(f.rig.messages().is_empty());
}

/// Same crossing from the other side: a true IF runs its body, then
/// ELSE skips to the ENDIF — which sits after the ENDREPEAT, so the
/// skip crosses (and must pop) the loop. Expected: A once, then D
/// (no stale repeater for IF ITERATION to observe).
#[test]
fn else_skip_crossing_endrepeat_pops_repeater() {
    let f = fixture(
        "\
REPEAT : 2 : 0 : 0 :  : 0 : 0
IF PROCESS EXISTS : some_process
Keyboard : A : KeyDown
ELSE
Keyboard : B : KeyDown
ENDREPEAT
ENDIF
IF ITERATION EQUALS : 1 : 0
Keyboard : C : KeyDown
ELSE
Keyboard : D : KeyDown
ENDIF
",
    );
    f.rig.process_exists_result.store(true, Ordering::SeqCst);
    start_and_wait(&f);
    assert_eq!(f.rig.send_keys(), with_stop_cleanup(vec![key(65), key(68)]));
    assert!(f.rig.messages().is_empty());
}

/// ENDREPEAT rows pair with REPEAT rows by nesting depth: the second
/// ENDREPEAT is the outer loop's matching closer (so C, after it,
/// runs once), and the third ENDREPEAT closes no active loop and is
/// a no-op. There is no spelling for an "extra" ENDREPEAT inside a
/// loop body — depth pairing makes it that loop's closer.
#[test]
fn endrepeat_pairs_by_depth_and_stray_is_noop() {
    let f = fixture(
        "\
REPEAT : 3 : 0 : 0 :  : 0 : 0
REPEAT : 2 : 0 : 0 :  : 0 : 0
Keyboard : A : KeyDown
ENDREPEAT
Keyboard : B : KeyDown
ENDREPEAT
Keyboard : C : KeyDown
ENDREPEAT
",
    );
    start_and_wait(&f);
    assert_eq!(
        f.rig.send_keys(),
        with_stop_cleanup(vec![
            key(65),
            key(65),
            key(66),
            key(65),
            key(65),
            key(66),
            key(65),
            key(65),
            key(66),
            key(67),
        ])
    );
    assert!(f.rig.messages().is_empty());
}

/// GOTO from the outer loop into the INNER loop's body (the inner
/// REPEAT row never executes, so no inner repeater is pushed): the
/// inner ENDREPEAT closes no active loop and must not iterate the
/// OUTER loop — B is inside the outer body and runs per iteration.
#[test]
fn goto_into_inner_repeat_body_endrepeat_does_not_iterate_outer() {
    let f = fixture(
        "\
REPEAT : 2 : 0 : 0 :  : 0 : 0
GOTO : inside
REPEAT : 3 : 0 : 0 :  : 0 : 0
LABEL : inside
Keyboard : A : KeyDown
ENDREPEAT
Keyboard : B : KeyDown
ENDREPEAT
",
    );
    start_and_wait(&f);
    assert_eq!(
        f.rig.send_keys(),
        with_stop_cleanup(vec![key(65), key(66), key(65), key(66)])
    );
    assert!(f.rig.messages().is_empty());
}

/// EXIT LOOP reached by GOTO into the inner body (inner repeater
/// never pushed): its forward scan finds the INNER ENDREPEAT, so it
/// must not pop the OUTER repeater — B runs per outer iteration.
#[test]
fn exit_loop_into_inner_body_does_not_pop_outer() {
    let f = fixture(
        "\
REPEAT : 2 : 0 : 0 :  : 0 : 0
GOTO : inside
REPEAT : 3 : 0 : 0 :  : 0 : 0
LABEL : inside
EXIT LOOP
ENDREPEAT
Keyboard : B : KeyDown
ENDREPEAT
Keyboard : C : KeyDown
",
    );
    start_and_wait(&f);
    assert_eq!(
        f.rig.send_keys(),
        with_stop_cleanup(vec![key(66), key(66), key(67)])
    );
    assert!(f.rig.messages().is_empty());
}

/// An unterminated REPEAT leaves its repeater on the stack at the
/// end of a playback pass; the next pass (NumberOfPlaybacks = 2)
/// must start with a fresh stack, not observe the stale entry via
/// IF ITERATION (A) or accumulate a sibling entry per pass.
#[test]
fn unterminated_repeat_does_not_leak_into_next_pass() {
    let f = fixture(
        "\
IF ITERATION EQUALS : 1 : 0
Keyboard : A : KeyDown
ELSE
Keyboard : B : KeyDown
ENDIF
REPEAT : 2 : 0 : 0 :  : 0 : 0
Keyboard : C : KeyDown
",
    );
    let mut settings = Settings::default();
    settings.number_of_playbacks = 2;
    f.engine.set_settings(settings);
    start_and_wait(&f);
    assert_eq!(
        f.rig.send_keys(),
        with_stop_cleanup(vec![key(66), key(67), key(66), key(67)])
    );
    assert!(f.rig.messages().is_empty());
}

/// A stray ELSE with no ENDIF anywhere after it: the skip finds no
/// terminator and lands on the last command, so the rest of the
/// macro (B) is silently skipped — the same capped-scan truncation
/// as a false IF without ENDIF. No error, no hang.
#[test]
fn stray_else_without_endif_truncates_rest() {
    let f = fixture(
        "\
Keyboard : A : KeyDown
ELSE
Keyboard : B : KeyDown
",
    );
    start_and_wait(&f);
    assert_eq!(f.rig.send_keys(), with_stop_cleanup(vec![key(65)]));
    assert!(f.rig.messages().is_empty());
}

/// A stray ENDIF (no enclosing IF) is a plain no-op.
#[test]
fn stray_endif_is_noop() {
    let f = fixture(
        "\
Keyboard : A : KeyDown
ENDIF
Keyboard : B : KeyDown
",
    );
    start_and_wait(&f);
    assert_eq!(f.rig.send_keys(), with_stop_cleanup(vec![key(65), key(66)]));
    assert!(f.rig.messages().is_empty());
}

/// Crossing structure, REPEAT opened inside an IF whose ELSE sits
/// before the ENDREPEAT. True: A runs once, then ELSE skips to the
/// ENDIF past the ENDREPEAT, popping the repeater — the loop does
/// not iterate and B never runs. False: the IF skip lands in the
/// else body, B runs once and the ENDREPEAT closes no active loop.
#[test]
fn crossing_repeat_inside_if_endrepeat_after_else() {
    let text = "\
IF PROCESS EXISTS : some_process
REPEAT : 2 : 0 : 0 :  : 0 : 0
Keyboard : A : KeyDown
ELSE
Keyboard : B : KeyDown
ENDREPEAT
ENDIF
Keyboard : C : KeyDown
";
    let f = fixture(text);
    f.rig.process_exists_result.store(true, Ordering::SeqCst);
    start_and_wait(&f);
    assert_eq!(f.rig.send_keys(), with_stop_cleanup(vec![key(65), key(67)]));
    assert!(f.rig.messages().is_empty());

    let f = fixture(text);
    start_and_wait(&f);
    assert_eq!(f.rig.send_keys(), with_stop_cleanup(vec![key(66), key(67)]));
    assert!(f.rig.messages().is_empty());
}

/// EXIT LOOP inside a REPEAT with no ENDREPEAT: the forward scan
/// finds no terminator and returns the last index, so the rest of
/// the body (B) is skipped and playback ends. No error, no hang —
/// the body does not repeat despite the count of 2.
#[test]
fn exit_loop_inside_unterminated_repeat_skips_rest_of_body() {
    let f = fixture(
        "\
REPEAT : 2 : 0 : 0 :  : 0 : 0
Keyboard : A : KeyDown
EXIT LOOP
Keyboard : B : KeyDown
",
    );
    start_and_wait(&f);
    assert_eq!(f.rig.send_keys(), with_stop_cleanup(vec![key(65)]));
    assert!(f.rig.messages().is_empty());
}

// ---------- audit pins: multiple ELSE, pause/stop in nested loops,
// prompt counts, skipped-branch side effects ----------

/// Two ELSEs for one IF (hand-edited / malformed structure): the IF's
/// false skip lands on the FIRST ELSE, so only the first else body
/// runs — the second ELSE is then executed as a command and skips to
/// the ENDIF, so its body never runs. On the true path the first
/// ELSE skips straight to the ENDIF and neither else body runs.
#[test]
fn multiple_else_only_first_else_body_runs() {
    let text = "\
IF PROCESS EXISTS : some_process
Keyboard : A : KeyDown
ELSE
Keyboard : B : KeyDown
ELSE
Keyboard : C : KeyDown
ENDIF
Keyboard : D : KeyDown
";
    let f = fixture(text);
    start_and_wait(&f);
    assert_eq!(f.rig.send_keys(), with_stop_cleanup(vec![key(66), key(68)]));
    assert!(f.rig.messages().is_empty());

    let f = fixture(text);
    f.rig.process_exists_result.store(true, Ordering::SeqCst);
    start_and_wait(&f);
    assert_eq!(f.rig.send_keys(), with_stop_cleanup(vec![key(65), key(68)]));
    assert!(f.rig.messages().is_empty());
}

/// PAUSE PLAYBACK inside nested REPEATs: each pause parks at the
/// next command boundary with both repeater counters intact, and
/// resume continues the same iteration — no body command is lost
/// or replayed across the four pauses.
#[test]
fn pause_resume_inside_nested_repeat_preserves_counters() {
    let f = fixture(
        "\
REPEAT : 2 : 0 : 0 :  : 0 : 0
REPEAT : 2 : 0 : 0 :  : 0 : 0
Keyboard : A : KeyDown
PAUSE PLAYBACK
ENDREPEAT
Keyboard : B : KeyDown
ENDREPEAT
Keyboard : C : KeyDown
",
    );
    let downs = |f: &Fixture, vk: i32| f.rig.send_keys().iter().filter(|k| **k == key(vk)).count();
    f.engine.start();
    for expected_a in 1..=4 {
        assert!(
            wait_for(|| downs(&f, 65) == expected_a && f.engine.is_paused(), 5000),
            "pause {expected_a} did not park inside the nested loop"
        );
        // Parked: the outer body (B) has only run for completed
        // inner loops, and playback has not finished.
        assert_eq!(downs(&f, 66), (expected_a - 1) / 2);
        assert_eq!(finished_count(&f.events), 0);
        f.engine.resume();
    }
    assert!(
        wait_for(|| finished_count(&f.events) == 1, 5000),
        "playback did not finish after the last resume"
    );
    assert_eq!(
        f.rig.send_keys(),
        with_stop_cleanup(vec![
            key(65),
            key(65),
            key(66),
            key(65),
            key(65),
            key(66),
            key(67)
        ])
    );
    assert!(f.rig.messages().is_empty());
}

/// BREAKPOINT inside a nested REPEAT stops playback at that
/// boundary (the rest of both bodies never runs), and starting the
/// same engine again runs from the top with a fresh repeater stack
/// instead of resuming the aborted iteration.
#[test]
fn breakpoint_inside_nested_repeat_stops_and_restart_is_fresh() {
    let f = fixture(
        "\
REPEAT : 3 : 0 : 0 :  : 0 : 0
REPEAT : 3 : 0 : 0 :  : 0 : 0
Keyboard : A : KeyDown
BREAKPOINT
Keyboard : B : KeyDown
ENDREPEAT
Keyboard : C : KeyDown
ENDREPEAT
Keyboard : D : KeyDown
",
    );
    start_and_wait(&f);
    assert_eq!(f.rig.send_keys(), with_stop_cleanup(vec![key(65)]));
    assert_eq!(f.rig.call_count("pb:stop_playback"), 1);
    assert!(f.rig.messages().is_empty());

    // Restart: A runs once more and the breakpoint stops it again —
    // B/C/D still never run, so no stale repeater state leaked.
    // The rig has no host-side stop latch (see `Rig::is_stopped`),
    // so this restart needs no manual flag clearing to model a
    // real host — and the A/stop counts below prove the second
    // run really dispatched instead of being suppressed.
    f.engine.start();
    assert!(
        wait_for(|| finished_count(&f.events) == 2, 5000),
        "restarted playback did not finish"
    );
    let a_downs = f.rig.send_keys().iter().filter(|k| **k == key(65)).count();
    assert_eq!(a_downs, 2);
    // The breakpoint dispatched again on the restarted run (its
    // entry stop check did not early-return on a stale latch).
    assert_eq!(f.rig.call_count("pb:stop_playback"), 2);
    for vk in [66, 67, 68] {
        assert!(
            !f.rig.send_keys().contains(&key(vk)),
            "key {vk} ran despite the breakpoint"
        );
    }
    assert!(f.rig.messages().is_empty());
}

/// Prompt-sourced REPEAT counts of 0 and negative values behave
/// like the fixed-count quirk: the body runs exactly once, then
/// playback continues after ENDREPEAT. The prompt is asked once
/// per REPEAT execution (here: once, not per body pass).
#[test]
fn repeat_prompt_zero_and_negative_run_body_once() {
    for answer in [0, -3] {
        let f = fixture(
            "\
REPEAT : 0 : 1 : 0 : How many : 0 : 0
Keyboard : A : KeyDown
ENDREPEAT
Keyboard : B : KeyDown
",
        );
        *f.rig.prompt_int.lock().unwrap() = Some(answer);
        start_and_wait(&f);
        assert_eq!(
            f.rig.send_keys(),
            with_stop_cleanup(vec![key(65), key(66)]),
            "prompt answer {answer}"
        );
        assert_eq!(f.rig.call_count("prompt_int"), 1);
        assert!(f.rig.messages().is_empty());
    }
}

/// A false IF branch is skipped with no side effects: a BREAKPOINT,
/// PAUSE PLAYBACK and REPEAT inside it never execute, so playback
/// neither stops nor parks, no repeater is left on the stack for
/// the IF ITERATION after the ENDIF, and the else body runs.
#[test]
fn if_false_skipped_branch_has_no_side_effects() {
    let f = fixture(
        "\
IF PROCESS EXISTS : no_such_process_xyz
BREAKPOINT
PAUSE PLAYBACK
REPEAT : 5 : 0 : 0 :  : 0 : 0
Keyboard : A : KeyDown
ENDREPEAT
ELSE
Keyboard : B : KeyDown
ENDIF
IF ITERATION EQUALS : 1 : 0
Keyboard : C : KeyDown
ELSE
Keyboard : D : KeyDown
ENDIF
",
    );
    start_and_wait(&f);
    assert_eq!(f.rig.send_keys(), with_stop_cleanup(vec![key(66), key(68)]));
    assert!(!f.engine.is_paused());
    assert!(f.rig.messages().is_empty());
}

// ---------- audit pins: crossing IF/REPEAT the other way round,
// deeply nested structure through real playback ----------

/// Crossing structure, ELSE inside the loop but ENDIF after the
/// ENDREPEAT, on the FALSE path (the true path is
/// `else_skip_crossing_endrepeat_pops_repeater`): the IF skip lands
/// on the ELSE inside the body, so the else body is part of the
/// loop and runs once per iteration; the ENDIF after the loop is
/// then a plain no-op. Expected: B, B, C.
#[test]
fn if_false_else_inside_repeat_endif_after_endrepeat_repeats_else_body() {
    let f = fixture(
        "\
REPEAT : 2 : 0 : 0 :  : 0 : 0
IF PROCESS EXISTS : no_such_process_xyz
Keyboard : A : KeyDown
ELSE
Keyboard : B : KeyDown
ENDREPEAT
ENDIF
Keyboard : C : KeyDown
",
    );
    start_and_wait(&f);
    assert_eq!(
        f.rig.send_keys(),
        with_stop_cleanup(vec![key(66), key(66), key(67)])
    );
    assert!(f.rig.messages().is_empty());
}

/// Crossing structure, IF body inside the loop but ELSE/ENDIF after
/// the ENDREPEAT, on the TRUE path (the false path is
/// `if_false_skip_crossing_endrepeat_pops_repeater`): the body runs
/// once per iteration, and the ELSE reached after the loop skips
/// its body to the ENDIF instead of running it. Expected: A, A, C.
#[test]
fn if_true_body_inside_repeat_else_after_endrepeat_skips_else_body() {
    let f = fixture(
        "\
REPEAT : 2 : 0 : 0 :  : 0 : 0
IF PROCESS EXISTS : some_process
Keyboard : A : KeyDown
ENDREPEAT
ELSE
Keyboard : B : KeyDown
ENDIF
Keyboard : C : KeyDown
",
    );
    f.rig.process_exists_result.store(true, Ordering::SeqCst);
    start_and_wait(&f);
    assert_eq!(
        f.rig.send_keys(),
        with_stop_cleanup(vec![key(65), key(65), key(67)])
    );
    assert!(f.rig.messages().is_empty());
}

/// Deeply nested mixed structure through real playback: 64 REPEATs
/// around 64 IFs (all true) run the innermost body exactly once and
/// unwind cleanly, and a false outermost IF skips 64 nested IFs to
/// its ELSE. No recursion is involved on either path, so depth is
/// bounded by the command list, not the call stack.
#[test]
fn deeply_nested_repeat_and_if_playback() {
    const DEPTH: usize = 64;
    let mut text = String::new();
    for _ in 0..DEPTH {
        text.push_str("REPEAT : 1 : 0 : 0 :  : 0 : 0\n");
    }
    for _ in 0..DEPTH {
        text.push_str("IF PROCESS EXISTS : some_process\n");
    }
    text.push_str("Keyboard : A : KeyDown\n");
    for _ in 0..DEPTH {
        text.push_str("ENDIF\n");
    }
    for _ in 0..DEPTH {
        text.push_str("ENDREPEAT\n");
    }
    text.push_str("Keyboard : C : KeyDown\n");
    let f = fixture(&text);
    f.rig.process_exists_result.store(true, Ordering::SeqCst);
    start_and_wait(&f);
    assert_eq!(f.rig.send_keys(), with_stop_cleanup(vec![key(65), key(67)]));
    assert!(f.rig.messages().is_empty());

    // The rig answers every IF PROCESS EXISTS the same way, so the
    // false outermost condition is IF ITERATION (no loop is active);
    // the 64 nested IFs would all be true if the skip failed.
    let mut text = String::from("IF ITERATION EQUALS : 1 : 0\n");
    for _ in 0..DEPTH {
        text.push_str("IF PROCESS EXISTS : some_process\n");
    }
    text.push_str("Keyboard : A : KeyDown\n");
    for _ in 0..DEPTH {
        text.push_str("ENDIF\n");
    }
    text.push_str("ELSE\nKeyboard : B : KeyDown\nENDIF\nKeyboard : C : KeyDown\n");
    let f = fixture(&text);
    f.rig.process_exists_result.store(true, Ordering::SeqCst);
    start_and_wait(&f);
    assert_eq!(f.rig.send_keys(), with_stop_cleanup(vec![key(66), key(67)]));
    assert!(f.rig.messages().is_empty());
}

// ---------- audit pins: dynamic-count re-resolution, nested
// IF ITERATION, save-after-play round-trip, EXIT LOOP in a branch ----------

/// A clipboard-count REPEAT resolves its count once per ENTRY, from
/// the clipboard at that moment, and the running loop keeps that
/// snapshot even when the body mutates the clipboard: the inner
/// loop first reads 2 (body increments the clipboard to 4 across
/// its two passes — the count does not grow mid-loop), then the
/// second outer pass re-enters it and reads the new value 4
/// (clipboard ends at 8). A x(2+4), not A x(2+2) or an unbounded
/// chase of the incrementing clipboard.
#[test]
fn nested_clipboard_repeat_reresolves_per_outer_entry() {
    let f = fixture(
        "\
REPEAT : 2 : 0 : 0 :  : 0 : 0
REPEAT : 0 : 0 : 1 :  : 0 : 0
Keyboard : A : KeyDown
INCREMENT CLIPBOARD : 1
ENDREPEAT
ENDREPEAT
Keyboard : Z : KeyDown
",
    );
    f.rig.set_clipboard("2");
    start_and_wait(&f);
    assert_eq!(
        f.rig.send_keys(),
        with_stop_cleanup(vec![
            key(65),
            key(65),
            key(65),
            key(65),
            key(65),
            key(65),
            key(90),
        ])
    );
    assert_eq!(
        f.rig.clipboard.lock().unwrap().clone(),
        Some("8".to_string())
    );
    assert!(f.rig.messages().is_empty());
}

/// `IF ITERATION` reads the INNERMOST active loop only: inside the
/// inner REPEAT it sees the inner counter (A B A per outer pass),
/// after the inner ENDREPEAT the outer counter is visible again
/// (D on outer pass 1, C on pass 2), and a later sequential REPEAT
/// starts from a fresh counter (E then F) instead of inheriting
/// either finished loop's state.
#[test]
fn if_iteration_reads_innermost_then_outer_then_fresh() {
    let f = fixture(
        "\
REPEAT : 2 : 0 : 0 :  : 0 : 0
REPEAT : 3 : 0 : 0 :  : 0 : 0
IF ITERATION EQUALS : 2 : 0
Keyboard : B : KeyDown
ELSE
Keyboard : A : KeyDown
ENDIF
ENDREPEAT
IF ITERATION EQUALS : 2 : 0
Keyboard : C : KeyDown
ELSE
Keyboard : D : KeyDown
ENDIF
ENDREPEAT
REPEAT : 2 : 0 : 0 :  : 0 : 0
IF ITERATION EQUALS : 1 : 0
Keyboard : E : KeyDown
ELSE
Keyboard : F : KeyDown
ENDIF
ENDREPEAT
",
    );
    start_and_wait(&f);
    assert_eq!(
        f.rig.send_keys(),
        with_stop_cleanup(vec![
            key(65),
            key(66),
            key(65),
            key(68),
            key(65),
            key(66),
            key(65),
            key(67),
            key(69),
            key(70),
        ])
    );
    assert!(f.rig.messages().is_empty());
}

/// Playing a dynamic-count REPEAT resolves the count into the
/// command (prompt answer 2, clipboard 2, a random draw), and
/// saving afterwards writes that resolved count next to the mode
/// flag — but reloading must restore the dynamic mode, not turn
/// the macro into a fixed-count loop: the loader's mode setters
/// zero the count again, and the prompt text / random upper limit
/// survive the round-trip.
#[test]
fn dynamic_repeat_save_after_play_reloads_as_dynamic() {
    let text = "\
REPEAT : 0 : 1 : 0 : How many : 0 : 0
Keyboard : A : KeyDown
ENDREPEAT
REPEAT : 0 : 0 : 1 : clip prompt : 0 : 0
Keyboard : B : KeyDown
ENDREPEAT
REPEAT : 0 : 0 : 0 : rand prompt : 1 : 1
Keyboard : C : KeyDown
ENDREPEAT
";
    let commands = parse(text);
    let rig = Rig::new();
    rig.set_clipboard("2");
    *rig.prompt_int.lock().unwrap() = Some(2);
    let engine = PlaybackEngine::new(
        Box::new(rig.clone()),
        Box::new(rig.clone()),
        Settings::default(),
    );
    engine.load_commands(commands.clone());
    let events = Arc::new(Mutex::new(Vec::new()));
    let events2 = events.clone();
    engine.add_event_handler(move |e| events2.lock().unwrap().push(e));
    engine.start();
    assert!(
        wait_for(|| finished_count(&events) == 1, 5000),
        "playback did not finish"
    );
    // Prompt and clipboard loops ran twice each; the random loop
    // (upper 1) ran once or twice.
    let keys = rig.send_keys();
    assert_eq!(keys.iter().filter(|k| **k == key(65)).count(), 2);
    assert_eq!(keys.iter().filter(|k| **k == key(66)).count(), 2);
    assert!((1..=2).contains(&keys.iter().filter(|k| **k == key(67)).count()));

    let saved: Vec<String> = commands
        .iter()
        .map(|c| c.lock().unwrap().to_line())
        .collect();
    let reloaded: Vec<String> = parse(&saved.join("\n"))
        .iter()
        .map(|c| c.lock().unwrap().to_line())
        .collect();
    let reloaded_loops: Vec<&String> = reloaded
        .iter()
        .filter(|line| line.starts_with("REPEAT") || *line == "ENDREPEAT")
        .collect();
    assert_eq!(
        reloaded_loops,
        vec![
            "REPEAT : 0 : 1 : 0 : How many : 0 : 0",
            "ENDREPEAT",
            "REPEAT : 0 : 0 : 1 : clip prompt : 0 : 0",
            "ENDREPEAT",
            "REPEAT : 0 : 0 : 0 : rand prompt : 1 : 1",
            "ENDREPEAT",
        ]
    );
    assert!(rig.messages().is_empty());
}

/// EXIT LOOP inside an IF/ELSE branch of a REPEAT body: on the
/// false path the branch holding EXIT LOOP is skipped and the loop
/// runs its full count; on the true path it breaks on the first
/// pass and the rest of the body never runs.
#[test]
fn exit_loop_inside_if_else_branch_of_repeat() {
    let text = "\
REPEAT : 3 : 0 : 0 :  : 0 : 0
IF PROCESS EXISTS : some_process
EXIT LOOP
ELSE
Keyboard : A : KeyDown
ENDIF
Keyboard : B : KeyDown
ENDREPEAT
Keyboard : Z : KeyDown
";
    let f = fixture(text);
    start_and_wait(&f);
    assert_eq!(
        f.rig.send_keys(),
        with_stop_cleanup(vec![
            key(65),
            key(66),
            key(65),
            key(66),
            key(65),
            key(66),
            key(90),
        ])
    );
    assert!(f.rig.messages().is_empty());

    let f = fixture(text);
    f.rig.process_exists_result.store(true, Ordering::SeqCst);
    start_and_wait(&f);
    assert_eq!(f.rig.send_keys(), with_stop_cleanup(vec![key(90)]));
    assert!(f.rig.messages().is_empty());
}
