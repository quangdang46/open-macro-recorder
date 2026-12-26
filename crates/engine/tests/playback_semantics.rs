//! Integration tests: `PlaybackEngine` driven end-to-end through scripted
//! `.mcr` text and a recording `Rig` host implementing both `PlatformHost`
//! and `PlaybackHost` (the `MockHost` pattern, but clone-shared so the test
//! keeps a handle after the engine takes ownership of the trait objects).
//!
//! Covers the flow/jump semantics the unit tests don't reach through the
//! engine: GOTO out-of/inside REPEAT repeater pop-or-keep, unterminated
//! EXIT LOOP, nested repeats, ENDOREPEAT counter persistence, PLAY MACRO
//! inlining via `MacroCommandsCollection` + `FileMacroParser`, repeat-count
//! sources (clipboard/prompt), delay speed coefficient + the <30ms
//! keyboard speedup, hotkey-driven pause/resume/abort, WAIT FOR USER
//! input/timeout paths and WAIT FOR timeout. Unit-level coverage in
//! `playback.rs`/`commands/*` is not duplicated.

use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use openrecorder_engine::collection::{FileMacroParser, MacroCommandsCollection};
use openrecorder_engine::commands::flow::{EndRepeatCommand, PlayMacroCommand};
use openrecorder_engine::commands::input::{DelayCommand, KeyboardCommand};
use openrecorder_engine::commands_wait::RepeatCommand;
use openrecorder_engine::host::{InputWatch, PlatformHost, PlaybackHost};
use openrecorder_engine::mcr;
use openrecorder_engine::playback::{PlaybackEngine, PlaybackEvent};
use openrecorder_engine::primitives::{HotkeyModifiers, KeyboardEventType, Rect};
use openrecorder_engine::settings::Settings;
use openrecorder_engine::RecordedCall;
use openrecorder_engine::{MacroCommand, SharedCommand};

// ---------- Rig: clone-shared recording host ----------

type HotkeyHandlers = Arc<Mutex<Vec<(i32, HotkeyModifiers, Box<dyn FnMut() + Send>)>>>;
type WatchHandlers = Arc<Mutex<Vec<Box<dyn FnMut() + Send>>>>;
type StopPlaybackHook = Arc<Mutex<Option<Arc<dyn Fn() + Send + Sync>>>>;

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
    /// Optional engine-stop hook: the real UI `PlaybackHost::stop_playback`
    /// calls `PlaybackEngine::stop()`; the Rig can't reach the engine, so
    /// tests that need that wiring install a callback here.
    on_stop_playback: StopPlaybackHook,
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
            on_stop_playback: Arc::new(Mutex::new(None)),
        }
    }

    /// Install the callback `stop_playback` invokes (see field docs).
    fn set_on_stop_playback(&self, cb: impl Fn() + Send + Sync + 'static) {
        *self.on_stop_playback.lock().unwrap() = Some(Arc::new(cb));
    }

    fn rec(&self, name: &'static str, args: String) {
        let at_ms = self.started.elapsed().as_millis() as u64;
        self.log
            .lock()
            .unwrap()
            .push(RecordedCall { name, args, at_ms });
    }

    fn has_call(&self, name: &str) -> bool {
        self.log.lock().unwrap().iter().any(|c| c.name == name)
    }

    /// Some recorded call has `name` and its args contain `needle`.
    fn log_contains(&self, name: &str, needle: &str) -> bool {
        self.log
            .lock()
            .unwrap()
            .iter()
            .any(|c| c.name == name && c.args.contains(needle))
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

impl Rig {
    fn set_clipboard(&self, text: &str) {
        *self.clipboard.lock().unwrap() = Some(text.to_string());
    }

    fn advance_tick(&self, ms: i64) {
        self.tick.fetch_add(ms, Ordering::SeqCst);
    }

    /// Fire the most recent hotkey registered for `vk`; the registration
    /// survives the press (level-triggered) unless the callback itself
    /// unregistered hotkeys — tracked via `hotkey_epoch`.
    fn press_hotkey(&self, vk: i32) -> bool {
        let epoch = self.hotkey_epoch.load(Ordering::SeqCst);
        let (pos, mods, mut cb) = {
            let mut hotkeys = self.hotkeys.lock().unwrap();
            match hotkeys.iter().rposition(|(k, _, _)| *k == vk) {
                Some(pos) => {
                    let (_, m, c) = hotkeys.remove(pos);
                    (pos, m, c)
                }
                None => return false,
            }
        };
        let _ = mods;
        cb();
        if self.hotkey_epoch.load(Ordering::SeqCst) == epoch {
            let mut hotkeys = self.hotkeys.lock().unwrap();
            let ins = pos.min(hotkeys.len());
            hotkeys.insert(ins, (vk, mods, cb));
        }
        true
    }

    /// Fire the most recent `watch_any_input` callback (user input).
    fn fire_watch(&self) -> bool {
        let cb = self.watches.lock().unwrap().pop();
        if let Some(mut cb) = cb {
            cb();
            true
        } else {
            false
        }
    }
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
        let cb = self.on_stop_playback.lock().unwrap().clone();
        if let Some(cb) = cb {
            cb();
        }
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

// VK codes used below: A=65 B=66 C=67 D=68.

// ---------- GOTO / REPEAT jump semantics ----------

/// GOTO executed while a REPEAT is on the repeater stack: the target
/// LABEL sits inside the loop body, so the repeater is kept and the loop
/// completes its fixed count. Regression test for the self-deadlock where
/// `command_kind(i)` re-locked the GOTO's own mutex (the worker holds it
/// for the whole `process()` call) — `CommandContext` now serves the
/// current index from cached `own_kind`/`own_mouse_event_code`.
#[test]
fn goto_inside_repeat_keeps_repeater() {
    let f = fixture(
        Settings::default(),
        "\
REPEAT : 2 : 0 : 0 :  : 0 : 0
Keyboard : A : KeyDown
GOTO : mid
LABEL : mid
ENDREPEAT
",
    );
    f.engine.start();
    assert!(wait_for(|| finished_count(&f.events) == 1, 5000));
    // Two iterations of the loop body: A down, GOTO->LABEL mid, ENDREPEAT.
    assert_eq!(
        f.rig.send_keys(),
        with_stop_cleanup(vec![
            "(vk=65, KeyDown)".to_string(),
            "(vk=65, KeyDown)".to_string()
        ])
    );
}

/// GOTO to a missing label is a no-op — execution continues at the next
/// command (the specified `LabelCommands.Count != 0` + try/catch path).
#[test]
fn goto_missing_label_is_noop() {
    let f = fixture(
        Settings::default(),
        "\
GOTO : nowhere
Keyboard : A : KeyDown
",
    );
    f.engine.start();
    assert!(wait_for(
        || f.engine.is_stopped() && !f.engine.worker_alive(),
        3000
    ));
    assert_eq!(
        f.rig.send_keys(),
        with_stop_cleanup(vec!["(vk=65, KeyDown)".to_string()])
    );
}

/// Unterminated EXIT LOOP (no ENDOREPEAT anywhere) jumps to
/// `commands.len() - 1` — and the engine's `+1` then ends playback, so the
/// LAST command is skipped entirely. Faithful C# quirk.
#[test]
fn exit_loop_unterminated_skips_last_command() {
    let f = fixture(
        Settings::default(),
        "\
Keyboard : A : KeyDown
EXIT LOOP
Keyboard : B : KeyDown
",
    );
    f.engine.start();
    assert!(wait_for(
        || f.engine.is_stopped() && !f.engine.worker_alive(),
        3000
    ));
    assert_eq!(
        f.rig.send_keys(),
        with_stop_cleanup(vec!["(vk=65, KeyDown)".to_string()])
    );
    assert_eq!(finished_count(&f.events), 1);
}

/// EXIT LOOP inside a REPEAT finds the matching ENDOREPEAT (depth-counted),
/// pops the repeater and resumes AFTER it — the loop body and the
/// ENDOREPEAT itself are skipped.
#[test]
fn exit_loop_inside_repeat_exits_once() {
    let f = fixture(
        Settings::default(),
        "\
REPEAT : 5 : 0 : 0 :  : 0 : 0
Keyboard : A : KeyDown
EXIT LOOP
Keyboard : B : KeyDown
ENDREPEAT
Keyboard : C : KeyDown
",
    );
    f.engine.start();
    assert!(wait_for(
        || f.engine.is_stopped() && !f.engine.worker_alive(),
        3000
    ));
    assert_eq!(
        f.rig.send_keys(),
        with_stop_cleanup(vec![
            "(vk=65, KeyDown)".to_string(),
            "(vk=67, KeyDown)".to_string()
        ])
    );
}

/// Nested REPEATs: the inner counter resets on every outer iteration —
/// 2 outer × 3 inner = 6 body executions.
#[test]
fn nested_repeats_inner_counter_resets_per_outer() {
    let f = fixture(
        Settings::default(),
        "\
REPEAT : 2 : 0 : 0 :  : 0 : 0
REPEAT : 3 : 0 : 0 :  : 0 : 0
Keyboard : A : KeyDown
ENDREPEAT
ENDREPEAT
",
    );
    f.engine.start();
    assert!(wait_for(
        || f.engine.is_stopped() && !f.engine.worker_alive(),
        3000
    ));
    assert_eq!(f.rig.send_keys().len(), 10); // 6 body + 3 cleanup + held release
    assert!(f.rig.send_keys()[..6]
        .iter()
        .all(|k| k == "(vk=65, KeyDown)"));
}

/// ENDOREPEAT with an empty repeater stack is a no-op.
#[test]
fn endrepeat_without_repeat_is_noop() {
    let f = fixture(
        Settings::default(),
        "\
Keyboard : A : KeyDown
ENDREPEAT
Keyboard : B : KeyDown
",
    );
    f.engine.start();
    assert!(wait_for(
        || f.engine.is_stopped() && !f.engine.worker_alive(),
        3000
    ));
    assert_eq!(
        f.rig.send_keys(),
        with_stop_cleanup(vec![
            "(vk=65, KeyDown)".to_string(),
            "(vk=66, KeyDown)".to_string()
        ])
    );
}

/// `number_of_playbacks = 2` runs the whole macro twice; the engine
/// reports IterationChanged per pass and PlaybackCount ends at 2.
#[test]
fn number_of_playbacks_repeats_whole_macro() {
    let s = Settings {
        number_of_playbacks: 2,
        ..Default::default()
    };
    let f = fixture(s, "Keyboard : A : KeyDown\n");
    f.engine.start();
    assert!(wait_for(
        || f.engine.is_stopped() && !f.engine.worker_alive(),
        3000
    ));
    assert_eq!(f.rig.send_keys().len(), 6); // 2 body + 3 cleanup + held release
    assert_eq!(f.engine.playback_count(), 2);
    let iterations = f
        .events
        .lock()
        .unwrap()
        .iter()
        .filter(|e| matches!(e, PlaybackEvent::IterationChanged { .. }))
        .count();
    assert_eq!(iterations, 2);
    assert_eq!(finished_count(&f.events), 1);
}

// ---------- PLAY MACRO inlining ----------

/// `PLAY MACRO` is a runtime no-op; `MacroCommandsCollection::add` inlines
/// the referenced file's commands (with `#ext<N>` suffixes) at load time.
/// Playback then runs parent + inlined child commands in order.
#[test]
fn play_macro_inlines_child_commands() {
    let dir =
        std::env::temp_dir().join(format!("openrecorder-playback-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let child = dir.join("child.mcr");
    std::fs::write(&child, "Keyboard : A : KeyDown\n").unwrap();

    let mut collection = MacroCommandsCollection::new();
    collection.set_parser(FileMacroParser::new(|text: &str| {
        openrecorder_engine::mcr::parse_commands_lossy(text)
    }));
    collection.add(sc(PlayMacroCommand {
        filename: child.to_string_lossy().to_string(),
    }));
    collection.add(key(66));
    assert_eq!(collection.len(), 3); // PLAY MACRO + inlined child + B
    assert_eq!(collection.imported_commands_counter(), 1);

    let rig = Rig::new();
    let engine = PlaybackEngine::new(
        Box::new(rig.clone()),
        Box::new(rig.clone()),
        Settings::default(),
    );
    engine.load_collection(&collection);
    engine.start();
    assert!(wait_for(
        || engine.is_stopped() && !engine.worker_alive(),
        3000
    ));
    // PLAY MACRO itself is a no-op; the inlined child A runs, then B.
    assert_eq!(
        rig.send_keys(),
        with_stop_cleanup(vec![
            "(vk=65, KeyDown)".to_string(),
            "(vk=66, KeyDown)".to_string()
        ])
    );
    // last_cmd_played subtracts ImportedCommandsCounter: curr 3 - 1 = 2.
    assert_eq!(engine.last_cmd_played(), 2);

    let _ = std::fs::remove_dir_all(&dir);
}

/// Build an engine whose parent macro is `PLAY MACRO : <child>` followed
/// by a B keypress, with `child_text` as the child file's contents.
/// Inlining flattens the child into the one playback list, so transport
/// control (pause/stop) and shared state (the clipboard counter) must
/// behave inside the child region exactly as in the parent.
fn play_macro_fixture(tag: &str, child_text: &str) -> (Rig, PlaybackEngine, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "openrecorder-playmacro-{tag}-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let child = dir.join("child.mcr");
    std::fs::write(&child, child_text).unwrap();

    let mut collection = MacroCommandsCollection::new();
    collection.set_parser(FileMacroParser::new(|text: &str| {
        openrecorder_engine::mcr::parse_commands(text).unwrap_or_default()
    }));
    collection.add(sc(PlayMacroCommand {
        filename: child.to_string_lossy().to_string(),
    }));
    collection.add(key(66)); // parent tail: B

    let rig = Rig::new();
    let engine = PlaybackEngine::new(
        Box::new(rig.clone()),
        Box::new(rig.clone()),
        Settings::default(),
    );
    engine.load_collection(&collection);
    (rig, engine, dir)
}

/// Pausing while a child macro's DELAY is in flight parks playback
/// inside the child region; resuming runs the rest of the child and
/// then the parent tail, in order, with nothing skipped or repeated.
#[test]
fn play_macro_pause_and_resume_inside_child() {
    let (rig, engine, dir) = play_macro_fixture("pause", "DELAY : 2000\nKeyboard : A : KeyDown\n");
    engine.start();
    std::thread::sleep(Duration::from_millis(60));
    assert!(rig.press_hotkey(0x50)); // pause_play_key = P
    assert!(wait_for(|| engine.is_paused(), 2000));
    // Parked inside the child: the DELAY deadline freezes while
    // paused, so neither the child's A nor the parent's B runs
    // behind the Paused status.
    std::thread::sleep(Duration::from_millis(300));
    assert!(engine.is_paused());
    assert!(rig.send_keys().is_empty(), "{:?}", rig.send_keys());

    assert!(rig.press_hotkey(0x50)); // resume
    assert!(wait_for(
        || engine.is_stopped() && !engine.worker_alive(),
        5000
    ));
    assert_eq!(
        rig.send_keys(),
        with_stop_cleanup(vec![
            "(vk=65, KeyDown)".to_string(),
            "(vk=66, KeyDown)".to_string()
        ])
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Stopping while a child macro is mid-DELAY ends the whole playback:
/// the rest of the child and the parent tail never run.
#[test]
fn play_macro_stop_inside_child_skips_parent_tail() {
    let (rig, engine, dir) = play_macro_fixture(
        "stop",
        "Keyboard : A : KeyDown\nDELAY : 5000\nKeyboard : C : KeyDown\n",
    );
    engine.start();
    // Wait until the child's first key landed, so the stop is issued
    // from inside the child region, not before it.
    assert!(wait_for(
        || rig.send_keys().iter().any(|k| k.contains("vk=65")),
        3000
    ));
    engine.stop();
    assert!(wait_for(|| !engine.worker_alive(), 3000));
    let downs: Vec<String> = rig
        .send_keys()
        .into_iter()
        .filter(|k| k.contains("KeyDown"))
        .collect();
    assert_eq!(downs, vec!["(vk=65, KeyDown)".to_string()]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A BREAKPOINT inside the child stops the whole playback, parent
/// tail included — there is no separate child run to stop.
#[test]
fn play_macro_breakpoint_in_child_stops_whole_playback() {
    let (rig, engine, dir) = play_macro_fixture(
        "breakpoint",
        "Keyboard : A : KeyDown\nBREAKPOINT\nKeyboard : C : KeyDown\n",
    );
    let engine = Arc::new(engine);
    let engine2 = engine.clone();
    rig.set_on_stop_playback(move || engine2.stop());
    engine.start();
    assert!(wait_for(
        || engine.is_stopped() && !engine.worker_alive(),
        3000
    ));
    let downs: Vec<String> = rig
        .send_keys()
        .into_iter()
        .filter(|k| k.contains("KeyDown"))
        .collect();
    assert_eq!(downs, vec!["(vk=65, KeyDown)".to_string()]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// There is no per-macro variable scope: the clipboard counter is the
/// shared state, visible in both directions — the child increments
/// the value the parent preset, and the parent sees the result after
/// the child returns.
#[test]
fn play_macro_child_shares_clipboard_counter_with_parent() {
    let (rig, engine, dir) = play_macro_fixture("clipboard", "INCREMENT CLIPBOARD : 1\n");
    rig.set_clipboard("41");
    engine.start();
    assert!(wait_for(
        || engine.is_stopped() && !engine.worker_alive(),
        3000
    ));
    assert_eq!(rig.clipboard.lock().unwrap().as_deref(), Some("42"));
    // The parent tail still ran after the child.
    assert_eq!(
        rig.send_keys(),
        with_stop_cleanup(vec!["(vk=66, KeyDown)".to_string()])
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Like `play_macro_fixture`, but the whole parent macro is given as
/// `.mcr` text with `{child}` standing for the child file's path, so a
/// test can put the PLAY MACRO row inside parent structure (a REPEAT
/// loop, labels) instead of only ahead of a tail keypress.
fn play_macro_parent_fixture(
    tag: &str,
    parent_text: &str,
    child_text: &str,
) -> (Rig, PlaybackEngine, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "openrecorder-playmacro-{tag}-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let child = dir.join("child.mcr");
    std::fs::write(&child, child_text).unwrap();

    let mut collection = MacroCommandsCollection::new();
    collection.set_parser(FileMacroParser::new(|text: &str| {
        openrecorder_engine::mcr::parse_commands(text).unwrap_or_default()
    }));
    let parent_text = parent_text.replace("{child}", &child.to_string_lossy());
    for command in parse(&parent_text) {
        collection.add(command);
    }

    let rig = Rig::new();
    let engine = PlaybackEngine::new(
        Box::new(rig.clone()),
        Box::new(rig.clone()),
        Settings::default(),
    );
    engine.load_collection(&collection);
    (rig, engine, dir)
}

/// Start a `play_macro_parent_fixture` engine, wait for it to finish,
/// and return the recorded key events.
fn run_play_macro_parent(rig: &Rig, engine: &PlaybackEngine) -> Vec<String> {
    engine.start();
    assert!(wait_for(
        || engine.is_stopped() && !engine.worker_alive(),
        3000
    ));
    rig.send_keys()
}

/// Expected `send_keys()` for a run pressing `vks` (KeyDown each),
/// including the stop cleanup.
fn expected_keys(vks: &[i32]) -> Vec<String> {
    with_stop_cleanup(vks.iter().map(|vk| format!("(vk={vk}, KeyDown)")).collect())
}

// Flow control across the PLAY MACRO boundary: inlining flattens the
// child into the one playback list (see `play_macro_fixture`), so
// there is no child call frame — one repeater stack and one structure
// matching serve parent and child alike. Only LABEL/GOTO names are
// namespaced per child file (the `#ext<N>` suffix). The tests below
// pin what that means for each flow command; BREAKPOINT stopping the
// whole playback is pinned by
// `play_macro_breakpoint_in_child_stops_whole_playback` above.

/// EXIT LOOP inside the child's own REPEAT, itself inside a parent
/// REPEAT, exits only the child loop: the rest of the child body is
/// skipped, the child tail and the parent body still run, and the
/// parent completes its full count, re-entering the child each pass.
#[test]
fn play_macro_exit_loop_in_child_loop_exits_only_child_loop() {
    let (rig, engine, dir) = play_macro_parent_fixture(
        "exit-child-loop",
        "\
REPEAT : 3 : 0 : 0 :  : 0 : 0
PLAY MACRO : {child}
Keyboard : B : KeyDown
ENDREPEAT
Keyboard : D : KeyDown
",
        "\
REPEAT : 5 : 0 : 0 :  : 0 : 0
Keyboard : A : KeyDown
EXIT LOOP
Keyboard : C : KeyDown
ENDREPEAT
Keyboard : F : KeyDown
",
    );
    let keys = run_play_macro_parent(&rig, &engine);
    // Per parent pass: A (child loop), F (child tail), B (parent
    // body); C is skipped by the EXIT LOOP every time. Then D.
    assert_eq!(
        keys,
        expected_keys(&[65, 70, 66, 65, 70, 66, 65, 70, 66, 68])
    );
    let messages = rig.messages.lock().unwrap();
    assert!(messages.is_empty(), "unexpected messages: {messages:?}");
    drop(messages);
    let _ = std::fs::remove_dir_all(&dir);
}

/// EXIT LOOP in a child with no loop of its own, played inside a
/// parent REPEAT, exits the parent loop: in the flattened list the
/// parent loop is the innermost (only) active loop, so the jump
/// lands past its ENDREPEAT — the child tail and the rest of the
/// parent body are skipped and no further parent pass runs. No
/// "Stack empty" error: a repeater was active.
#[test]
fn play_macro_exit_loop_in_child_without_child_loop_exits_parent_loop() {
    let (rig, engine, dir) = play_macro_parent_fixture(
        "exit-parent-loop",
        "\
REPEAT : 3 : 0 : 0 :  : 0 : 0
PLAY MACRO : {child}
Keyboard : B : KeyDown
ENDREPEAT
Keyboard : D : KeyDown
",
        "\
Keyboard : A : KeyDown
EXIT LOOP
Keyboard : C : KeyDown
",
    );
    let keys = run_play_macro_parent(&rig, &engine);
    assert_eq!(keys, expected_keys(&[65, 68]));
    let messages = rig.messages.lock().unwrap();
    assert!(messages.is_empty(), "unexpected messages: {messages:?}");
    drop(messages);
    let _ = std::fs::remove_dir_all(&dir);
}

/// EXIT LOOP in a child with no ENDREPEAT anywhere in the flattened
/// list (no loop in parent or child) takes the unterminated path:
/// playback ends, skipping the child tail and the parent tail alike,
/// with no error message.
#[test]
fn play_macro_exit_loop_in_child_without_any_loop_ends_playback() {
    let (rig, engine, dir) = play_macro_parent_fixture(
        "exit-no-loop",
        "\
PLAY MACRO : {child}
Keyboard : B : KeyDown
",
        "\
Keyboard : A : KeyDown
EXIT LOOP
Keyboard : C : KeyDown
",
    );
    let keys = run_play_macro_parent(&rig, &engine);
    assert_eq!(keys, expected_keys(&[65]));
    let messages = rig.messages.lock().unwrap();
    assert!(messages.is_empty(), "unexpected messages: {messages:?}");
    drop(messages);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A stray ENDREPEAT in the child, played inside a parent REPEAT, is
/// the parent loop's matching ENDREPEAT in the flattened list: it
/// iterates the parent loop (the child runs once per parent pass),
/// and the parent body after the PLAY MACRO row plus the parent's
/// own ENDREPEAT only run / no-op once the loop is done.
#[test]
fn play_macro_stray_endrepeat_in_child_iterates_parent_loop() {
    let (rig, engine, dir) = play_macro_parent_fixture(
        "stray-endrepeat",
        "\
REPEAT : 3 : 0 : 0 :  : 0 : 0
PLAY MACRO : {child}
Keyboard : B : KeyDown
ENDREPEAT
Keyboard : D : KeyDown
",
        "\
Keyboard : A : KeyDown
ENDREPEAT
Keyboard : C : KeyDown
",
    );
    let keys = run_play_macro_parent(&rig, &engine);
    // A once per parent pass (3), then the child tail C, the parent
    // body B once, and D after the loop.
    assert_eq!(keys, expected_keys(&[65, 65, 65, 67, 66, 68]));
    let _ = std::fs::remove_dir_all(&dir);
}

/// The child's REPEAT counter is its own stack entry, reset on every
/// entry: played inside a parent REPEAT, the child loop runs its
/// full count on each parent pass, and the child's ENDREPEAT never
/// advances the parent counter.
#[test]
fn play_macro_child_repeat_counter_resets_each_parent_pass() {
    let (rig, engine, dir) = play_macro_parent_fixture(
        "repeat-counter",
        "\
REPEAT : 2 : 0 : 0 :  : 0 : 0
PLAY MACRO : {child}
Keyboard : B : KeyDown
ENDREPEAT
Keyboard : D : KeyDown
",
        "\
REPEAT : 3 : 0 : 0 :  : 0 : 0
Keyboard : A : KeyDown
ENDREPEAT
",
    );
    let keys = run_play_macro_parent(&rig, &engine);
    assert_eq!(keys, expected_keys(&[65, 65, 65, 66, 65, 65, 65, 66, 68]));
    let _ = std::fs::remove_dir_all(&dir);
}

/// IF ITERATION in a child with no loop of its own reads the parent
/// loop's iteration — the repeater stack is shared, so the innermost
/// active loop is the parent's.
#[test]
fn play_macro_child_if_iteration_reads_parent_loop() {
    let (rig, engine, dir) = play_macro_parent_fixture(
        "if-iteration",
        "\
REPEAT : 3 : 0 : 0 :  : 0 : 0
PLAY MACRO : {child}
Keyboard : B : KeyDown
ENDREPEAT
",
        "\
IF ITERATION EQUALS : 2 : 0
Keyboard : A : KeyDown
ENDIF
",
    );
    let keys = run_play_macro_parent(&rig, &engine);
    // A only on the parent's second pass; B on every pass.
    assert_eq!(keys, expected_keys(&[66, 65, 66, 66]));
    let _ = std::fs::remove_dir_all(&dir);
}

/// A child GOTO resolves to the child's own LABEL even when the
/// parent uses the same label name: the child's pair is namespaced
/// with the `#ext<N>` suffix at inline time, so the jump stays
/// inside the child instead of looping back to the parent label.
#[test]
fn play_macro_child_goto_resolves_child_label_not_same_named_parent_label() {
    let (rig, engine, dir) = play_macro_parent_fixture(
        "goto-same-name",
        "\
LABEL : skip
PLAY MACRO : {child}
Keyboard : B : KeyDown
",
        "\
GOTO : skip
Keyboard : A : KeyDown
LABEL : skip
Keyboard : C : KeyDown
",
    );
    let keys = run_play_macro_parent(&rig, &engine);
    // The child GOTO skips A and lands on the child's LABEL; then the
    // parent tail B. Resolving to the parent's `skip` would replay
    // the child forever.
    assert_eq!(keys, expected_keys(&[67, 66]));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Plain label names do not cross the boundary in either direction:
/// a parent GOTO naming a label that only exists in the child is a
/// missing-label no-op, and a child GOTO naming a label that only
/// exists in the parent is likewise a no-op (its name is suffixed at
/// inline time, so it cannot match the parent's label).
#[test]
fn play_macro_goto_plain_names_do_not_cross_boundary() {
    let (rig, engine, dir) = play_macro_parent_fixture(
        "goto-cross",
        "\
GOTO : inner
Keyboard : B : KeyDown
PLAY MACRO : {child}
LABEL : target
Keyboard : D : KeyDown
",
        "\
GOTO : target
Keyboard : A : KeyDown
LABEL : inner
Keyboard : C : KeyDown
",
    );
    let keys = run_play_macro_parent(&rig, &engine);
    // Both GOTOs no-op: B, then the whole child (A, C), then D.
    assert_eq!(keys, expected_keys(&[66, 65, 67, 68]));
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------- REPEAT count sources ----------

/// Clipboard-sourced repeat count: `clipboard_number_repeats` reads the
/// clipboard text as the iteration count at REPEAT execution time.
#[test]
fn repeat_count_from_clipboard() {
    let mut repeat = RepeatCommand::new();
    repeat.set_clipboard_number_repeats(true);
    let rig = Rig::new();
    rig.set_clipboard("3");
    let engine = PlaybackEngine::new(
        Box::new(rig.clone()),
        Box::new(rig.clone()),
        Settings::default(),
    );
    engine.load_commands(vec![sc(repeat), key(65), sc(EndRepeatCommand)]);
    engine.start();
    assert!(wait_for(
        || engine.is_stopped() && !engine.worker_alive(),
        3000
    ));
    assert_eq!(rig.send_keys().len(), 7); // 3 body + 3 cleanup + held release
}

/// Prompt-sourced repeat count goes through `PlaybackHost::prompt_int`.
#[test]
fn repeat_count_from_prompt() {
    let mut repeat = RepeatCommand::new();
    repeat.set_prompt_number_repeats(true);
    let rig = Rig::new();
    *rig.prompt_int.lock().unwrap() = Some(2);
    let engine = PlaybackEngine::new(
        Box::new(rig.clone()),
        Box::new(rig.clone()),
        Settings::default(),
    );
    engine.load_commands(vec![sc(repeat), key(65), sc(EndRepeatCommand)]);
    engine.start();
    assert!(wait_for(
        || engine.is_stopped() && !engine.worker_alive(),
        3000
    ));
    assert_eq!(rig.send_keys().len(), 6); // 2 body + 3 cleanup + held release
    assert!(rig.has_call("prompt_int"));
}

// ---------- delays ----------

/// `playback_ignore_timeouts` zeroes the speed coefficient — a DELAY
/// becomes a no-op even at max playback speed.
#[test]
fn delay_ignored_when_playback_ignore_timeouts() {
    // playback_speed 9 -> coefficient would be ~2.86. The DELAY is wide
    // (1000ms -> ~2856ms scaled) so the no-op bound below can carry real
    // CI slack while a regression that actually sleeps still fails it.
    let s = Settings {
        playback_speed: 9,
        playback_ignore_timeouts: true,
        ..Default::default()
    };
    let f = fixture(s, "DELAY : 1000\nKeyboard : A : KeyDown\n");
    let start = Instant::now();
    f.engine.start();
    assert!(wait_for(
        || f.engine.is_stopped() && !f.engine.worker_alive(),
        8000
    ));
    // ignore_timeouts -> coefficient 0.0 -> scaled ms = 0 -> pause_execution
    // returns immediately (ms <= 2). The delay is a strict no-op; this bound
    // covers only engine-thread spawn + two commands + stop cleanup, with
    // generous scheduler slack (a real ~2856ms scaled delay fails it).
    assert!(start.elapsed() < Duration::from_millis(2500));
    assert_eq!(
        f.rig.send_keys(),
        with_stop_cleanup(vec!["(vk=65, KeyDown)".to_string()])
    );
}

/// At `playback_speed = 9` the coefficient is 1.3^4 ~= 2.8561, so
/// `DELAY : 30` computes round(30 * 2.8561) = 86ms and `pause_execution`
/// guarantees >= 86ms of real sleep (it only returns once its own elapsed
/// reaches the target). The unscaled ~30ms (or the speed-5 coefficient of
/// exactly 30ms) both fail the lower bound. Upper bound leaves slack for
/// <=50ms sleep-slice overshoot and scheduler jitter — wall clock, so not
/// tighter than that.
#[test]
fn delay_scales_with_speed_coefficient() {
    let s = Settings {
        playback_speed: 9,
        ..Default::default()
    };
    let f = fixture(s, "DELAY : 30\nKeyboard : A : KeyDown\n");
    let start = Instant::now();
    f.engine.start();
    assert!(wait_for(
        || f.engine.is_stopped() && !f.engine.worker_alive(),
        3000
    ));
    let elapsed = start.elapsed();
    assert!(elapsed >= Duration::from_millis(85), "elapsed {elapsed:?}");
    assert!(elapsed < Duration::from_millis(500), "elapsed {elapsed:?}");
}

/// The <30ms speedup quirk: at `playback_speed = -10` (coefficient
/// 1.3^-15 ~= 0.019) a short DELAY bracketed by two KEYBOARD commands
/// keeps coefficient 1.0 — the full ~29ms instead of the scaled ~1ms.
/// (`playback_speed` is lowered rather than the DELAY raised because the
/// quirk only applies to delays < 30ms — 29 is the largest usable value.)
#[test]
fn short_delay_between_keys_keeps_full_duration() {
    let s = Settings {
        playback_speed: -10,
        ..Default::default()
    };

    // Bracketed by keyboard commands -> speedup -> coefficient 1.0 ->
    // round(29 * 1.0) = 29ms, and pause_execution guarantees >= 29ms of
    // real sleep. The scaled ~1ms (see below) fails this bound.
    let f = fixture(
        s.clone(),
        "Keyboard : A : KeyDown\nDELAY : 29\nKeyboard : B : KeyDown\n",
    );
    let start = Instant::now();
    f.engine.start();
    assert!(wait_for(
        || f.engine.is_stopped() && !f.engine.worker_alive(),
        3000
    ));
    let bracketed = start.elapsed();
    assert!(
        bracketed >= Duration::from_millis(28),
        "elapsed {bracketed:?}"
    );
    assert!(
        bracketed < Duration::from_millis(400),
        "elapsed {bracketed:?}"
    );

    // Same delay at index 0 (no prev keyboard) -> coefficient
    // 1.3^(-10-5) ~= 0.019 -> round(29 * 0.019) = 1ms — measurably faster
    // than the bracketed run even with thread-spawn overhead included in
    // both (~28ms gap vs ~21ms at playback_speed 0). Wall-clock bounds,
    // so the comparison (not absolutes) is the load-bearing assertion.
    let f2 = fixture(s, "DELAY : 29\nKeyboard : A : KeyDown\n");
    let start = Instant::now();
    f2.engine.start();
    assert!(wait_for(
        || f2.engine.is_stopped() && !f2.engine.worker_alive(),
        3000
    ));
    let unbracketed = start.elapsed();
    assert!(
        unbracketed + Duration::from_millis(10) < bracketed,
        "unbracketed {unbracketed:?} should be ~10ms faster than bracketed {bracketed:?}"
    );
}

/// The first screen-kind command (FIND PIXEL / FIND IMAGE / IF PIXEL
/// FOUND / IF IMAGE) is preceded by a fixed 300ms pause so the screen
/// settles. NOTE: `IF PIXEL COLOR EQUALS` reports `kind() == If` and does
/// NOT trigger the pause — see the semantic-gaps note in the test report.
#[test]
fn first_screen_command_pauses_300ms() {
    let f = fixture(
        Settings::default(),
        "FIND PIXEL : 255 : 0 : 0 : 0 : 0 : 0 : 0\nKeyboard : A : KeyDown\n",
    );
    let start = Instant::now();
    f.engine.start();
    assert!(wait_for(
        || f.engine.is_stopped() && !f.engine.worker_alive(),
        3000
    ));
    // pause_execution(300, 0, None) guarantees >= 300ms of real sleep —
    // the engine's elapsed can only be larger, never smaller.
    let elapsed = start.elapsed();
    assert!(elapsed >= Duration::from_millis(295), "elapsed {elapsed:?}");
    assert!(elapsed < Duration::from_millis(1000), "elapsed {elapsed:?}");
}

// ---------- transport: pause / resume / abort / stop ----------

/// The pause hotkey pauses at the next command boundary; pressing it again
/// resumes where `curr_cmd_number` left off.
#[test]
fn pause_resume_via_hotkey_continues_at_cursor() {
    let f = fixture(
        Settings::default(),
        // 2s DELAY: wide enough that the 60ms pre-pause sleep can't be
        // starved past the delay's end (which would finish playback
        // before the hotkey lands).
        "DELAY : 2000\nKeyboard : A : KeyDown\nKeyboard : B : KeyDown\n",
    );
    f.engine.start();
    std::thread::sleep(Duration::from_millis(60));
    assert!(f.rig.press_hotkey(0x50)); // pause_play_key = P
    assert!(wait_for(|| f.engine.is_paused(), 2000));
    // The in-flight DELAY freezes while paused: the worker parks
    // inside it and no key fires behind the Paused status.
    std::thread::sleep(Duration::from_millis(300));
    assert!(f.engine.is_paused());
    assert!(f.rig.send_keys().is_empty(), "{:?}", f.rig.send_keys());

    assert!(f.rig.press_hotkey(0x50)); // pause_resume -> resume
    assert!(wait_for(
        || f.engine.is_stopped() && !f.engine.worker_alive(),
        5000
    ));
    assert_eq!(
        f.rig.send_keys(),
        with_stop_cleanup(vec![
            "(vk=65, KeyDown)".to_string(),
            "(vk=66, KeyDown)".to_string()
        ])
    );
    let statuses: Vec<String> = f
        .events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|e| match e {
            PlaybackEvent::StatusChanged(t) => Some(t.clone()),
            _ => None,
        })
        .collect();
    assert!(statuses.iter().any(|t| t.starts_with("Paused.")));
    assert!(statuses.iter().any(|t| t.starts_with("Playing...")));
}

/// The abort hotkey (Q+Ctrl by default) stops even an infinite GOTO loop.
#[test]
fn abort_hotkey_stops_infinite_loop() {
    let s = Settings {
        number_of_playbacks: 0, // infinite
        ..Default::default()
    };
    let f = fixture(s, "LABEL : x\nGOTO : x\n");
    f.engine.start();
    std::thread::sleep(Duration::from_millis(120));
    assert!(f.engine.worker_alive());
    assert!(f.rig.press_hotkey(0x51)); // abort_play_key = Q
    assert!(wait_for(
        || f.engine.is_stopped() && !f.engine.worker_alive(),
        3000
    ));
    assert!(wait_for(|| !f.engine.worker_alive(), 3000));
    assert_eq!(finished_count(&f.events), 1);
}

/// BREAKPOINT stops playback mid-list — subsequent commands never run.
/// The UI `PlaybackHost::stop_playback` contract is to stop the engine
/// (the specified `StopPlayback` reaches `PlaybackEngine.Stop`); the Rig wires
/// that via `set_on_stop_playback`.
#[test]
fn breakpoint_stops_playback() {
    let rig = Rig::new();
    let engine = Arc::new(PlaybackEngine::new(
        Box::new(rig.clone()),
        Box::new(rig.clone()),
        Settings::default(),
    ));
    engine.load_commands(parse(
        "Keyboard : A : KeyDown\nBREAKPOINT\nKeyboard : B : KeyDown\n",
    ));
    let engine2 = engine.clone();
    rig.set_on_stop_playback(move || engine2.stop());
    engine.start();
    assert!(wait_for(
        || engine.is_stopped() && !engine.worker_alive(),
        3000
    ));
    // KeyDowns only — engine.stop() also releases stuck modifiers (KeyUp).
    let downs: Vec<String> = rig
        .send_keys()
        .into_iter()
        .filter(|k| k.contains("KeyDown"))
        .collect();
    assert_eq!(downs, vec!["(vk=65, KeyDown)".to_string()]);
    assert!(rig.has_call("pb:stop_playback"));
}

// ---------- WAIT commands ----------

/// WAIT FOR USER (wait-for-anything) releases on the first watched input
/// event and brackets the wait with the playback wait hooks.
#[test]
fn wait_for_user_any_input_releases_on_watch() {
    let f = fixture(
        Settings::default(),
        "WAIT FOR USER : 88 : 3 : 1 : 0\nKeyboard : A : KeyDown\n",
    );
    f.engine.start();
    // Poll until the worker registers the input watch and fire it — a
    // fixed sleep flakes when the worker thread is starved past 80ms.
    // `fire_watch` returns false (consuming nothing) until a watch exists.
    assert!(wait_for(|| f.rig.fire_watch(), 5000));
    assert!(wait_for(
        || f.engine.is_stopped() && !f.engine.worker_alive(),
        5000
    ));
    assert!(f.rig.has_call("pb:pause_play_wait_for_user"));
    assert!(f.rig.has_call("pb:resume_play_wait_for_user"));
    assert!(f.rig.has_call("watch_any_input"));
    assert_eq!(
        f.rig.send_keys(),
        with_stop_cleanup(vec!["(vk=65, KeyDown)".to_string()])
    );
}

/// WAIT FOR USER (specific hotkey) times out via `tick_count` — the Rig's
/// controllable tick advances from a helper thread; the wait hotkey is
/// unregistered afterwards.
#[test]
fn wait_for_user_hotkey_times_out() {
    let f = fixture(
        Settings::default(),
        "WAIT FOR USER : 88 : 3 : 0 : 300\nKeyboard : A : KeyDown\n",
    );
    // Advance the mock clock ~100ms every 30ms of real time.
    let rig2 = f.rig.clone();
    let ticker = std::thread::spawn(move || {
        for _ in 0..30 {
            rig2.advance_tick(100);
            std::thread::sleep(Duration::from_millis(30));
        }
    });
    let start = Instant::now();
    f.engine.start();
    assert!(wait_for(
        || f.engine.is_stopped() && !f.engine.worker_alive(),
        8000
    ));
    ticker.join().unwrap();
    // Timing contract: the wait loop runs `ctx.pause(100, 0)` — a real
    // >=100ms sleep with NO speed-coefficient scaling — at least once
    // (tick delta starts at 0 < 300), then the unconditional trailing
    // `pause_execution(100, 0, None)` adds another guaranteed >=100ms.
    // So elapsed is provably >= ~200ms; the ticker normally satisfies the
    // 300ms tick timeout during the first in-loop pause (~100ms real).
    // Upper bound guards against a timeout regression that would spin
    // many 100ms slices (or hang until the 8s wait_for fails anyway).
    let elapsed = start.elapsed();
    assert!(elapsed >= Duration::from_millis(190), "elapsed {elapsed:?}");
    assert!(elapsed < Duration::from_millis(3000), "elapsed {elapsed:?}");
    assert!(f.rig.has_call("try_register_hotkey"));
    assert!(f.rig.log_contains("unregister_hotkey", "vk=88"));
    assert_eq!(
        f.rig.send_keys(),
        with_stop_cleanup(vec!["(vk=65, KeyDown)".to_string()])
    );
}

/// WAIT FOR WINDOW: when the window never appears the (abs'd) timeout
/// elapses and playback continues; `window_exists` is polled meanwhile.
#[test]
fn wait_for_window_times_out_and_continues() {
    let f = fixture(
        Settings::default(),
        "WAIT FOR : neverappears : appear : 300 : 0\nKeyboard : A : KeyDown\n",
    );
    // Advance tick so the timeout can elapse (the wait sleeps in 500ms
    // slices, so ~600ms real is expected).
    let rig2 = f.rig.clone();
    let ticker = std::thread::spawn(move || {
        for _ in 0..30 {
            rig2.advance_tick(100);
            std::thread::sleep(Duration::from_millis(30));
        }
    });
    let start = Instant::now();
    f.engine.start();
    assert!(wait_for(
        || f.engine.is_stopped() && !f.engine.worker_alive(),
        8000
    ));
    ticker.join().unwrap();
    // Timing contract: `wait_loop` enters because tick delta starts at 0 <
    // 300 and `window_exists` is false, then `pause_execution(500, ..)`
    // guarantees >= 500ms of real sleep; the ticker advances ~1600ms of
    // mock tick during that single slice, satisfying the 300ms timeout.
    // Exactly one 500ms slice is expected (~500-600ms total); the upper
    // bound only fails if the ticker thread is starved into extra slices.
    let elapsed = start.elapsed();
    assert!(elapsed >= Duration::from_millis(480), "elapsed {elapsed:?}");
    assert!(elapsed < Duration::from_millis(4000), "elapsed {elapsed:?}");
    assert!(f.rig.has_call("window_exists"));
    assert_eq!(
        f.rig.send_keys(),
        with_stop_cleanup(vec!["(vk=65, KeyDown)".to_string()])
    );
}

/// WAIT FOR WINDOW with the condition already true returns immediately —
/// no polling, no delay.
#[test]
fn wait_for_window_condition_already_true() {
    let f = fixture(
        Settings::default(),
        "WAIT FOR : here : appear : 0 : 0\nKeyboard : A : KeyDown\n",
    );
    f.rig.window_exists_result.store(true, Ordering::SeqCst);
    let start = Instant::now();
    f.engine.start();
    assert!(wait_for(
        || f.engine.is_stopped() && !f.engine.worker_alive(),
        3000
    ));
    // Condition already true -> `wait_loop`'s first check passes and NO
    // 500ms slice is slept; only engine spawn + two commands run. The
    // bound must stay under 500ms to catch a regression that sleeps a
    // slice, but carries CI scheduler slack above the ~ms real cost.
    assert!(start.elapsed() < Duration::from_millis(450));
    assert_eq!(
        f.rig.send_keys(),
        with_stop_cleanup(vec!["(vk=65, KeyDown)".to_string()])
    );
}

// ---------- misc playback paths ----------

/// `load_commands` rebuilds the label map from `label_name()` — GOTO works
/// on a raw command slice, not just a full collection.
#[test]
fn load_commands_slice_supports_goto() {
    let rig = Rig::new();
    let engine = PlaybackEngine::new(
        Box::new(rig.clone()),
        Box::new(rig.clone()),
        Settings::default(),
    );
    engine.load_commands(parse(
        "GOTO : end\nKeyboard : A : KeyDown\nLABEL : end\nKeyboard : B : KeyDown\n",
    ));
    engine.start();
    assert!(wait_for(
        || engine.is_stopped() && !engine.worker_alive(),
        3000
    ));
    assert_eq!(
        rig.send_keys(),
        with_stop_cleanup(vec!["(vk=66, KeyDown)".to_string()])
    );
}

/// Commands constructed directly (not parsed) drive the same engine —
/// `DelayCommand` + `EndRepeatCommand` used as structural building blocks.
#[test]
fn constructed_commands_run() {
    let rig = Rig::new();
    let engine = PlaybackEngine::new(
        Box::new(rig.clone()),
        Box::new(rig.clone()),
        Settings::default(),
    );
    engine.load_commands(vec![
        sc(DelayCommand {
            pause_in_milliseconds: 5,
            randomize: false,
            randomize_milliseconds: 0,
        }),
        key(65),
        sc(EndRepeatCommand), // no-op without a repeater
        key(66),
    ]);
    engine.start();
    assert!(wait_for(
        || engine.is_stopped() && !engine.worker_alive(),
        3000
    ));
    assert_eq!(
        rig.send_keys(),
        with_stop_cleanup(vec![
            "(vk=65, KeyDown)".to_string(),
            "(vk=66, KeyDown)".to_string()
        ])
    );
}

/// EXIT LOOP outside any REPEAT, with a later ENDOREPEAT: popping the
/// empty repeater stack is an error — reported via show_message, the
/// jump is lost and playback continues linearly (no panic).
#[test]
fn exit_loop_empty_stack_reports_error_and_continues() {
    let f = fixture(
        Settings::default(),
        "\
EXIT LOOP
ENDREPEAT
Keyboard : A : KeyDown
",
    );
    f.engine.start();
    assert!(wait_for(|| finished_count(&f.events) == 1, 5000));
    let messages = f.rig.messages.lock().unwrap();
    assert!(
        messages
            .iter()
            .any(|m| m.contains("Error executing command 'EXIT LOOP'")),
        "expected EXIT LOOP error message, got {messages:?}"
    );
    drop(messages);
    // Jump was lost: ENDOREPEAT no-ops (empty stack), then A executes once.
    assert_eq!(
        f.rig.send_keys(),
        with_stop_cleanup(vec!["(vk=65, KeyDown)".to_string()])
    );
}
