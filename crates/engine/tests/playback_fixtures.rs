//! Integration tests: realistic `.mcr` fixtures from
//! `tests/fixtures/mcr/` (see `MANIFEST.md`) smoke-played end-to-end
//! through `PlaybackEngine` on a clone-shared recording host — the
//! `playback_semantics.rs` `Rig` pattern extended with screen capture,
//! pixel and window-state knobs.
//!
//! `Settings::playback_ignore_timeouts` is set for every run so the
//! fixtures' real-world `DELAY : 20000` pauses collapse to no-ops; the
//! waits that matter (WAIT FOR / WAIT FOR USER) are driven through the
//! host's `tick_count`, hotkey callbacks and input watches instead.
//!
//! Fixtures intentionally excluded from completion playback:
//! - `16-malformed-edge.mcr` / `21-edge-errors.mcr` — parse-level aborts
//!   (see `malformed_fixtures_abort_parse_and_must_not_play`).
//! - `10-labels-goto.mcr` — parses fine but `GOTO : start` at the top
//!   makes playback non-terminating by design (see
//!   `labels_goto_fixture_loops_until_stopped`).
//! - `22-wait-window-timeouts/titles/process.mcr`,
//!   `23-wait-for-window-process-edge.mcr`, `31-process-cmds-edge.mcr` —
//!   constant host answers contradict themselves across timeout-0
//!   appear/disappear waits (documented in the non-terminating section).
//! - `26-flow-nest-goto-label.mcr`, `34-delay-prefix-commands.mcr`,
//!   `36-field-edge-numeric.mcr`, `35-escapes-raw-fields.mcr` —
//!   GOTO/wait loops and a ~12-day random DELAY, non-terminating
//!   (loops-until-stopped tests).
//! - `37-realworld-daily-report.mcr`, `37-realworld-game-macro.mcr`,
//!   `26-flow-nest-random-repeat.mcr` — terminate but cost ~80-120s /
//!   ~2min / ~25-30s real time; excluded for suite speed (documented in
//!   `realworld_fixtures_play_to_completion`).

use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use openrecorder_engine::host::{
    InputWatch, PlatformHost, PlaybackHost, ScreenCapture, ScreenCaptureRgb24,
};
use openrecorder_engine::mcr;
use openrecorder_engine::playback::{PlaybackEngine, PlaybackEvent};
use openrecorder_engine::primitives::{HotkeyModifiers, KeyboardEventType, MouseEventCodes, Rect};
use openrecorder_engine::settings::Settings;
use openrecorder_engine::SharedCommand;

const FIXTURE_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/fixtures/mcr");

/// Serialises the RUN CSHARP fixture tests with each other: they force
/// the no-dotnet fallback by pointing `OPENRECORDER_DOTNET` at a
/// nonexistent binary, and env vars are process-global. Only RUN CSHARP
/// reads the var, so other fixtures are unaffected.
static RUN_CSHARP_ENV_LOCK: Mutex<()> = Mutex::new(());

/// RAII guard: forces the RUN CSHARP no-dotnet fallback for one test,
/// restoring the previous `OPENRECORDER_DOTNET` value on drop.
struct NoDotnetGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
    old: Option<String>,
}

impl NoDotnetGuard {
    fn new() -> Self {
        let lock = RUN_CSHARP_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let old = std::env::var(openrecorder_engine::csharp_runner::DOTNET_ENV_VAR).ok();
        std::env::set_var(
            openrecorder_engine::csharp_runner::DOTNET_ENV_VAR,
            "/nonexistent/dotnet-for-test",
        );
        NoDotnetGuard { _lock: lock, old }
    }
}

impl Drop for NoDotnetGuard {
    fn drop(&mut self) {
        match &self.old {
            Some(v) => std::env::set_var(openrecorder_engine::csharp_runner::DOTNET_ENV_VAR, v),
            None => std::env::remove_var(openrecorder_engine::csharp_runner::DOTNET_ENV_VAR),
        }
    }
}

// ---------- Rig: clone-shared recording host ----------

#[derive(Debug, Clone)]
struct Call {
    name: &'static str,
    args: String,
}

type HotkeyHandlers = Arc<Mutex<Vec<(i32, HotkeyModifiers, Box<dyn FnMut() + Send>)>>>;
type WatchHandlers = Arc<Mutex<Vec<Box<dyn FnMut() + Send>>>>;

#[derive(Clone)]
struct Rig {
    log: Arc<Mutex<Vec<Call>>>,
    cursor: Arc<Mutex<Option<(i32, i32)>>>,
    clipboard: Arc<Mutex<Option<String>>>,
    stopped: Arc<AtomicBool>,
    tick: Arc<AtomicI64>,
    screen_size: Arc<Mutex<(i32, i32)>>,
    /// Full-screen RGB24 image; `capture_screen_rgb24` crops `rect` out of
    /// it. `None` = capture unsupported (the headless failure path).
    capture: Arc<Mutex<Option<ScreenCaptureRgb24>>>,
    /// When `Some`, `get_pixel_rgb` returns it for every coordinate;
    /// otherwise the pixel is sampled out of `capture`.
    pixel_rgb: Arc<Mutex<Option<u32>>>,
    fg_rect: Arc<Mutex<Option<Rect>>>,
    fg_title: Arc<Mutex<Option<String>>>,
    fg_special: Arc<AtomicBool>,
    window_exists_result: Arc<AtomicBool>,
    /// Per-title `window_exists` overrides, checked before the
    /// global result (fixtures mixing timeout-0 appear and
    /// disappear waits need both answers at once).
    window_exists_by_title: Arc<Mutex<Vec<(String, bool)>>>,
    process_exists_result: Arc<AtomicBool>,
    wait_cursor: Arc<AtomicBool>,
    buttons_swapped: Arc<AtomicBool>,
    confirm: Arc<AtomicBool>,
    prompt_int: Arc<Mutex<Option<i32>>>,
    prompt_string_result: Arc<Mutex<String>>,
    hotkeys: HotkeyHandlers,
    hotkey_epoch: Arc<AtomicI64>,
    watches: WatchHandlers,
    messages: Arc<Mutex<Vec<String>>>,
}

impl Rig {
    fn new() -> Self {
        Self {
            log: Arc::new(Mutex::new(Vec::new())),
            cursor: Arc::new(Mutex::new(None)),
            clipboard: Arc::new(Mutex::new(None)),
            stopped: Arc::new(AtomicBool::new(false)),
            tick: Arc::new(AtomicI64::new(0)),
            screen_size: Arc::new(Mutex::new((0, 0))),
            capture: Arc::new(Mutex::new(None)),
            pixel_rgb: Arc::new(Mutex::new(None)),
            fg_rect: Arc::new(Mutex::new(None)),
            fg_title: Arc::new(Mutex::new(None)),
            fg_special: Arc::new(AtomicBool::new(false)),
            window_exists_result: Arc::new(AtomicBool::new(false)),
            window_exists_by_title: Arc::new(Mutex::new(Vec::new())),
            process_exists_result: Arc::new(AtomicBool::new(false)),
            wait_cursor: Arc::new(AtomicBool::new(false)),
            buttons_swapped: Arc::new(AtomicBool::new(false)),
            confirm: Arc::new(AtomicBool::new(false)),
            prompt_int: Arc::new(Mutex::new(None)),
            prompt_string_result: Arc::new(Mutex::new(String::new())),
            hotkeys: Arc::new(Mutex::new(Vec::new())),
            hotkey_epoch: Arc::new(AtomicI64::new(0)),
            watches: Arc::new(Mutex::new(Vec::new())),
            messages: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn rec(&self, name: &'static str, args: String) {
        self.log.lock().unwrap().push(Call { name, args });
    }

    fn has_call(&self, name: &str) -> bool {
        self.log.lock().unwrap().iter().any(|c| c.name == name)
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

    fn advance_tick(&self, ms: i64) {
        self.tick.fetch_add(ms, Ordering::SeqCst);
    }

    /// Fire the most recent hotkey registered for `vk`; the registration
    /// survives the press unless the wait's tail unregistered it (tracked
    /// via `hotkey_epoch`, same scheme as `playback_semantics::Rig`).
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
    fn screen_width(&self) -> i32 {
        self.rec("screen_width", "()".into());
        self.screen_size.lock().unwrap().0
    }
    fn screen_height(&self) -> i32 {
        self.rec("screen_height", "()".into());
        self.screen_size.lock().unwrap().1
    }
    /// `rect` edges are exclusive on right/bottom (callers pass `x1 + 1` /
    /// `y1 + 1`); crops the stored full-screen image.
    fn capture_screen_rgb24(&self, rect: Rect) -> Option<ScreenCaptureRgb24> {
        self.capture_screen_rgb24_located(rect).map(|cap| cap.image)
    }

    /// Located variant (bead open-recorder-rs-74h): the crop clamps
    /// negative/off-fixture edges, so the buffer's pixel (0,0) is the
    /// clamped `(x0, y0)`, not necessarily `rect.left`/`rect.top`.
    fn capture_screen_rgb24_located(&self, rect: Rect) -> Option<ScreenCapture> {
        self.rec("capture_screen_rgb24", format!("({rect:?})"));
        let full = self.capture.lock().unwrap().clone()?;
        let x0 = rect.left.max(0);
        let y0 = rect.top.max(0);
        let x1 = rect.right.min(full.width);
        let y1 = rect.bottom.min(full.height);
        if x1 <= x0 || y1 <= y0 {
            return None;
        }
        let w = full.width as usize;
        let mut rgb24 = Vec::with_capacity(((x1 - x0) * (y1 - y0) * 3) as usize);
        for y in y0..y1 {
            let row = ((y as usize) * w + x0 as usize) * 3;
            let row_end = ((y as usize) * w + x1 as usize) * 3;
            rgb24.extend_from_slice(&full.rgb24[row..row_end]);
        }
        Some(ScreenCapture {
            origin_x: x0,
            origin_y: y0,
            image: ScreenCaptureRgb24 {
                width: x1 - x0,
                height: y1 - y0,
                rgb24,
            },
        })
    }
    fn get_pixel_rgb(&self, x: i32, y: i32) -> Option<u32> {
        self.rec("get_pixel_rgb", format!("({x}, {y})"));
        if let Some(p) = *self.pixel_rgb.lock().unwrap() {
            return Some(p);
        }
        let cap = self.capture.lock().unwrap().clone()?;
        if x < 0 || y < 0 || x >= cap.width || y >= cap.height {
            return None;
        }
        let i = ((y * cap.width + x) * 3) as usize;
        let b = &cap.rgb24[i..i + 3];
        Some(((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32)
    }
    fn get_foreground_window_rect(&self) -> Option<Rect> {
        self.rec("get_foreground_window_rect", "()".into());
        *self.fg_rect.lock().unwrap()
    }
    fn is_foreground_window_special(&self) -> bool {
        self.fg_special.load(Ordering::SeqCst)
    }
    fn window_titles(&self) -> Vec<String> {
        self.rec("window_titles", "()".into());
        Vec::new()
    }
    fn foreground_window_title(&self) -> Option<String> {
        self.rec("foreground_window_title", "()".into());
        self.fg_title.lock().unwrap().clone()
    }
    fn window_exists(&self, title: &str, treat_as_regex: bool) -> bool {
        self.rec(
            "window_exists",
            format!("({title:?}, regex={treat_as_regex})"),
        );
        if let Some((_, result)) = self
            .window_exists_by_title
            .lock()
            .unwrap()
            .iter()
            .find(|(t, _)| t == title)
        {
            return *result;
        }
        self.window_exists_result.load(Ordering::SeqCst)
    }
    fn close_window_by_title(&self, title: &str, treat_as_regex: bool) {
        self.rec(
            "close_window_by_title",
            format!("({title:?}, regex={treat_as_regex})"),
        );
    }
    fn switch_to_window_by_title(&self, title: &str, treat_as_regex: bool) {
        self.rec(
            "switch_to_window_by_title",
            format!("({title:?}, regex={treat_as_regex})"),
        );
    }
    fn set_window_rect_by_title(
        &self,
        title: &str,
        treat_as_regex: bool,
        state: i32,
        rect: Option<Rect>,
    ) {
        self.rec(
            "set_window_rect_by_title",
            format!("({title:?}, regex={treat_as_regex}, state={state}, rect={rect:?})"),
        );
    }
    fn process_exists(&self, name: &str, treat_as_regex: bool) -> bool {
        self.rec(
            "process_exists",
            format!("({name:?}, regex={treat_as_regex})"),
        );
        self.process_exists_result.load(Ordering::SeqCst)
    }
    fn is_wait_cursor(&self) -> bool {
        self.rec("is_wait_cursor", "()".into());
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
    fn lock_workstation(&self) {
        self.rec("lock_workstation", "()".into());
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
        self.rec("pause_playback", "()".into());
    }
    fn resume_playback(&mut self) {
        self.rec("resume_playback", "()".into());
    }
    fn stop_playback(&mut self) {
        self.rec("stop_playback", "()".into());
        self.stopped.store(true, Ordering::SeqCst);
    }
    fn pause_play_wait_for_user(&mut self) {
        self.rec("pause_play_wait_for_user", "()".into());
    }
    fn resume_play_wait_for_user(&mut self) {
        self.rec("resume_play_wait_for_user", "()".into());
    }
    fn show_message(&self, text: &str) {
        self.rec("show_message", format!("({text:?})"));
        self.messages.lock().unwrap().push(text.to_string());
    }
    /// `TopMostMessageBox` blocks the worker on a real UI; the mock
    /// records and returns immediately like `show_message`.
    fn show_message_blocking(&self, text: &str) {
        self.show_message(text);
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
        self.prompt_string_result.lock().unwrap().clone()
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
    mcr::parse_commands(text).unwrap()
}

fn fixture_text(name: &str) -> String {
    std::fs::read_to_string(format!("{FIXTURE_DIR}/{name}")).unwrap()
}

struct Fixture {
    engine: PlaybackEngine,
    rig: Rig,
    events: Arc<Mutex<Vec<PlaybackEvent>>>,
}

/// `playback_ignore_timeouts` collapses every DELAY to a no-op so the
/// fixtures' real-world 20s pauses don't stall the suite.
fn fast_settings() -> Settings {
    Settings {
        playback_ignore_timeouts: true,
        ..Default::default()
    }
}

fn play_text(settings: Settings, mcr_text: &str, configure: impl FnOnce(&Rig)) -> Fixture {
    let rig = Rig::new();
    configure(&rig);
    let engine = PlaybackEngine::new(Box::new(rig.clone()), Box::new(rig.clone()), settings);
    engine.load_commands(parse(mcr_text));
    let events = Arc::new(Mutex::new(Vec::new()));
    let events2 = events.clone();
    engine.add_event_handler(move |e| events2.lock().unwrap().push(e));
    engine.start();
    Fixture {
        engine,
        rig,
        events,
    }
}

fn play_fixture(name: &str) -> Fixture {
    play_text(fast_settings(), &fixture_text(name), |_| {})
}

fn play_fixture_with(name: &str, configure: impl FnOnce(&Rig)) -> Fixture {
    play_text(fast_settings(), &fixture_text(name), configure)
}

fn finished_count(events: &Arc<Mutex<Vec<PlaybackEvent>>>) -> usize {
    events
        .lock()
        .unwrap()
        .iter()
        .filter(|e| matches!(e, PlaybackEvent::Finished { .. }))
        .count()
}

/// `ProgressChanged` fires once per executed command. For straight-line
/// fixtures (no IF/GOTO/REPEAT flow control) that equals the parsed
/// command count — `<int> : ` delay prefixes included, since each folds
/// into its own `DelayCommand`.
fn progress_count(events: &Arc<Mutex<Vec<PlaybackEvent>>>) -> usize {
    events
        .lock()
        .unwrap()
        .iter()
        .filter(|e| matches!(e, PlaybackEvent::ProgressChanged { .. }))
        .count()
}

fn wait_finished(f: &Fixture, timeout_ms: u64) -> bool {
    wait_until(|| finished_count(&f.events) == 1, timeout_ms)
}

/// Poll `cond` until it holds or `timeout_ms` elapses. Positive-wait
/// counterpart to a bare `sleep` + assert: survives worker-thread
/// starvation instead of flaking when the slept-into window is missed.
fn wait_until(mut cond: impl FnMut() -> bool, timeout_ms: u64) -> bool {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    while Instant::now() < deadline {
        if cond() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    cond()
}

/// JoinHandle wrapper for the driver threads: `Drop` always sets `done`
/// and joins, so a panicking assert can't leak the spinner (the driver
/// loops only exit once `done` flips — previously a panic between
/// `spawn_*_driver` and `done.store(true)` left the thread running
/// forever). `join()` consumes like `JoinHandle::join`; afterwards
/// `Drop` is a no-op.
struct Driver {
    handle: Option<std::thread::JoinHandle<()>>,
    done: Arc<AtomicBool>,
}

impl Driver {
    fn join(mut self) -> std::thread::Result<()> {
        self.handle.take().unwrap().join()
    }
}

impl Drop for Driver {
    fn drop(&mut self) {
        self.done.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Spawn a driver that keeps releasing WAIT FOR USER waits: fires the
/// pending input watch and presses the fixture hotkeys (88=X, 65=A,
/// 19=Pause, plus the edge-corpus vk codes 32=Space, 1=LButton,
/// -5 and 2147483647=i32::MAX). Pressing an unregistered hotkey is a
/// no-op, so one driver covers every wait shape. `tick` stays 0, so
/// ONLY input — never a tick timeout — can release the waits (finite
/// timeouts still elapse on their own only if a tick driver also runs).
fn spawn_wait_driver(rig: &Rig, done: &Arc<AtomicBool>) -> Driver {
    let rig = rig.clone();
    let done = done.clone();
    let guard_done = done.clone();
    let handle = std::thread::spawn(move || {
        while !done.load(Ordering::SeqCst) {
            for vk in [88, 65, 19, 32, 1, -5, 2147483647] {
                rig.press_hotkey(vk);
            }
            rig.fire_watch();
            std::thread::sleep(Duration::from_millis(20));
        }
    });
    Driver {
        handle: Some(handle),
        done: guard_done,
    }
}

/// Spawn a driver advancing the mock `tick_count` at ~10x real time so
/// tick-based WAIT FOR timeouts elapse quickly.
fn spawn_tick_driver(rig: &Rig, done: &Arc<AtomicBool>) -> Driver {
    let rig = rig.clone();
    let done = done.clone();
    let guard_done = done.clone();
    let handle = std::thread::spawn(move || {
        while !done.load(Ordering::SeqCst) {
            rig.advance_tick(100);
            std::thread::sleep(Duration::from_millis(10));
        }
    });
    Driver {
        handle: Some(handle),
        done: guard_done,
    }
}

// ---------- recorded / verified samples ----------

/// `18-recorded-sample.mcr` and `19-verify-test.mcr` are both just
/// `DELAY : 20000 / COMMENT : compatibility / DELAY : 20000` — the canonical
/// recorded-macro shape. With `playback_ignore_timeouts` they finish
/// instantly.
#[test]
fn recorded_sample_fixtures_play_to_completion() {
    for name in ["18-recorded-sample.mcr", "19-verify-test.mcr"] {
        let f = play_fixture(name);
        assert!(wait_finished(&f, 5000), "{name} did not finish");
        assert_eq!(finished_count(&f.events), 1, "{name}");
    }
}

// ---------- kitchen sink ----------

/// `17-kitchen-sink.mcr` exercises ~40 command types. Host answers are
/// scripted so every conditional takes its "found/yes" branch:
/// `IF FILE EXISTS : C:\Windows\notepad.exe` is false on non-Windows
/// hosts, which makes the IF's ELSE/ENDIF scan run to the end of the
/// file — spec-faithful — so assertions only cover what BOTH paths share:
/// early input/clipboard/URL calls, `Finished`, and `SHUTDOWN` never
/// being reached (BREAKPOINT stops playback before it on the
/// Windows-like path; the scan skips it on the other).
#[test]
fn kitchen_sink_fixture_plays_to_completion() {
    let f = play_fixture_with("17-kitchen-sink.mcr", |rig| {
        rig.confirm.store(true, Ordering::SeqCst);
        rig.window_exists_result.store(true, Ordering::SeqCst);
        rig.process_exists_result.store(true, Ordering::SeqCst);
    });

    // WAIT FOR USER (: 1 : 60000) needs an input watch to release.
    let done = Arc::new(AtomicBool::new(false));
    let driver = spawn_wait_driver(&f.rig, &done);

    assert!(wait_finished(&f, 15_000), "kitchen sink did not finish");
    done.store(true, Ordering::SeqCst);
    driver.join().unwrap();

    assert_eq!(finished_count(&f.events), 1);
    // Early commands ran before any conditional could divert flow.
    assert!(f.rig.has_call("set_cursor_pos"), "mouse move/click");
    assert!(f.rig.has_call("send_mouse_button"));
    assert!(f.rig.log_contains("send_key", "vk=67"), "Ctrl+C chord");
    assert!(f.rig.has_call("clipboard_set_text"));
    assert!(f.rig.has_call("open_url"));
    assert!(f.rig.has_call("open_file"));
    assert!(f.rig.has_call("show_message"), "MESSAGE BOX ran");
    // SHUTDOWN : 4 is the last line but is unreachable: BREAKPOINT stops
    // playback before it (or the IF FILE EXISTS scan skips it).
    assert!(!f.rig.has_call("shutdown_system"));
}

// ---------- control flow / messages ----------

/// `09-control-flow.mcr`: bounded REPEATs (fixed, prompt->default 1,
/// clipboard, random 0..=50, nested with EXIT LOOP), IF ITERATION,
/// BREAKPOINT then a trailing PAUSE PLAYBACK that must never run.
#[test]
fn control_flow_fixture_plays_to_completion() {
    let f = play_fixture("09-control-flow.mcr");
    assert!(wait_finished(&f, 10_000), "control flow did not finish");
    assert_eq!(finished_count(&f.events), 1);
    // The prompt-sourced REPEAT went through PlaybackHost::prompt_int
    // (Rig returns the default -> 1 iteration).
    assert!(f.rig.has_call("prompt_int"));
    // The clipboard-sourced REPEAT read the clipboard INCREMENT CLIPBOARD
    // filled in earlier iterations.
    assert!(f.rig.call_count("clipboard_get_text") >= 1);
    assert!(f.rig.call_count("show_message") >= 1, "MESSAGE BOX ran");
    // BREAKPOINT precedes PAUSE PLAYBACK: the pause command is skipped.
    assert!(f.rig.has_call("stop_playback"));
    assert!(!f.rig.has_call("pause_playback"));
}

/// `05-messages.mcr`: three MESSAGE BOX + two IF MESSAGE. `confirm`
/// answers Yes (set before start) so both IFs fall through to the next
/// command.
#[test]
fn messages_fixture_plays_to_completion() {
    let f = play_fixture_with("05-messages.mcr", |rig| {
        rig.confirm.store(true, Ordering::SeqCst);
    });
    assert!(wait_finished(&f, 5000), "messages did not finish");
    assert_eq!(finished_count(&f.events), 1);
    assert_eq!(f.rig.call_count("show_message"), 3);
    assert_eq!(f.rig.call_count("confirm_yes_no"), 2);
}

// ---------- screen fixtures ----------

/// Build a `width`x`height` RGB24 capture that is black except for the
/// given `(x0, y0, x1, y1, 0xRRGGBB)` painted rects (x1/y1 exclusive).
fn painted_capture(
    width: i32,
    height: i32,
    rects: &[(i32, i32, i32, i32, u32)],
) -> ScreenCaptureRgb24 {
    let mut rgb24 = vec![0u8; (width * height * 3) as usize];
    for &(x0, y0, x1, y1, color) in rects {
        let (r, g, b) = (
            ((color >> 16) & 0xFF) as u8,
            ((color >> 8) & 0xFF) as u8,
            (color & 0xFF) as u8,
        );
        for y in y0.max(0)..y1.min(height) {
            for x in x0.max(0)..x1.min(width) {
                let i = ((y * width + x) * 3) as usize;
                rgb24[i] = r;
                rgb24[i + 1] = g;
                rgb24[i + 2] = b;
            }
        }
    }
    ScreenCaptureRgb24 {
        width,
        height,
        rgb24,
    }
}

/// `11-pixel-screen.mcr` with a scripted screen: every FIND PIXEL /
/// IF PIXEL FOUND / IF PIXEL COLOR EQUALS takes its TRUE branch (the
/// last one queries off-screen coords and documentedly fails), so all
/// eight commands execute.
#[test]
fn pixel_fixture_screen_commands_match_scripted_capture() {
    // Layout (0xRRGGBB): the blue block covers pixel (100,200) and the
    // IF PIXEL FOUND search rect; red/green blocks satisfy the two
    // FIND PIXELs; everything else stays black for the color-0 find.
    let capture = painted_capture(
        2048,
        1152,
        &[
            (30, 30, 210, 210, 0x0000FF),
            (300, 300, 400, 400, 0xFF0000),
            (250, 150, 350, 250, 0x00FF00),
        ],
    );
    let f = play_fixture_with("11-pixel-screen.mcr", |rig| {
        *rig.screen_size.lock().unwrap() = (2048, 1152);
        *rig.capture.lock().unwrap() = Some(capture);
        *rig.fg_rect.lock().unwrap() = Some(Rect::new(0, 0, 2048, 1152));
    });

    assert!(wait_finished(&f, 10_000), "pixel fixture did not finish");
    assert_eq!(finished_count(&f.events), 1);
    // All three FIND PIXELs matched -> cursor moved to each hit.
    assert_eq!(f.rig.call_count("set_cursor_pos"), 3);
    // IF PIXEL FOUND branches held -> execution reached the
    // IF PIXEL COLOR EQUALS commands, which sample get_pixel_rgb.
    assert!(f.rig.log_contains("get_pixel_rgb", "(100, 200)"));
    assert!(f.rig.call_count("capture_screen_rgb24") >= 3);
}

/// Same fixture with a screen size but NO capture: `find_pixel` reaches
/// `capture_screen_rgb24`, gets `None`, and the first IF PIXEL FOUND is
/// false — its ELSE/ENDIF scan runs off the end of the file. The
/// documented empty-capture failure path, still terminating cleanly.
#[test]
fn pixel_fixture_empty_capture_takes_failure_path() {
    let f = play_fixture_with("11-pixel-screen.mcr", |rig| {
        *rig.screen_size.lock().unwrap() = (100, 100);
    });
    assert!(wait_finished(&f, 10_000), "pixel fixture did not finish");
    assert_eq!(finished_count(&f.events), 1);
    // The capture was attempted and came back empty.
    assert!(f.rig.call_count("capture_screen_rgb24") >= 1);
    // No match -> no cursor moves, and the failed IF skipped the
    // IF PIXEL COLOR EQUALS tail (get_pixel_rgb never reached).
    assert!(!f.rig.has_call("set_cursor_pos"));
    assert!(!f.rig.has_call("get_pixel_rgb"));
}

/// `12-image-screen.mcr` with no capture support: FIND IMAGE / IF IMAGE
/// take the documented not-found path (capture attempted, condition
/// false, the first IF IMAGE's scan skips to end) and playback still
/// finishes.
#[test]
fn image_fixture_empty_capture_takes_failure_path() {
    let f = play_fixture_with("12-image-screen.mcr", |rig| {
        *rig.screen_size.lock().unwrap() = (100, 100);
        *rig.cursor.lock().unwrap() = Some((10, 10));
    });
    assert!(wait_finished(&f, 10_000), "image fixture did not finish");
    assert_eq!(finished_count(&f.events), 1);
    // capture_with_cursor_park ran and the capture came back empty.
    assert!(f.rig.call_count("capture_screen_rgb24") >= 1);
}

/// `13-run-csharp.mcr`: without a usable `dotnet` each RUN CSHARP
/// surfaces the documented unsupported-execution message (internal notes
/// A1) through the playback host and continues. The no-dotnet path is
/// forced via `OPENRECORDER_DOTNET` so the test is deterministic on
/// machines that do have an SDK (where the scripts would execute).
#[test]
fn run_csharp_fixture_reports_unsupported() {
    let _no_dotnet = NoDotnetGuard::new();
    let f = play_fixture("13-run-csharp.mcr");
    // Each missing-dotnet probe is bounded by the 2s supervisor
    // reap on Linux, so three commands need >6s, not 5s.
    assert!(wait_finished(&f, 20_000), "run csharp did not finish");
    assert_eq!(finished_count(&f.events), 1);
    assert_eq!(f.rig.call_count("show_message"), 3);
    assert!(f
        .rig
        .messages
        .lock()
        .unwrap()
        .iter()
        .all(|m| m.contains("RUN CSHARP execution is not supported")));
}

// ---------- wait / window fixtures ----------

/// `08-wait-for-user.mcr`: six WAIT FOR USER commands covering the
/// hotkey form (with and without modifiers, incl. 10s/5s tick timeouts
/// that never elapse at tick=0) and the wait-for-anything form (incl.
/// timeout 0 = forever). The driver presses the resume hotkeys and
/// fires the input watches; tick stays 0 so ONLY input releases the
/// waits — deterministic.
#[test]
fn wait_for_user_fixture_releases_on_scripted_input() {
    let f = play_fixture("08-wait-for-user.mcr");
    let done = Arc::new(AtomicBool::new(false));
    let driver = spawn_wait_driver(&f.rig, &done);
    assert!(wait_finished(&f, 15_000), "wait-for-user did not finish");
    done.store(true, Ordering::SeqCst);
    driver.join().unwrap();
    assert_eq!(finished_count(&f.events), 1);
    // Hotkey waits registered their resume chords and unregistered them.
    assert!(f.rig.call_count("try_register_hotkey") >= 3);
    assert!(f.rig.has_call("unregister_hotkey"));
    // Anything-waits armed input watches.
    assert!(f.rig.call_count("watch_any_input") >= 3);
    assert!(f.rig.has_call("pause_play_wait_for_user"));
    assert!(f.rig.has_call("resume_play_wait_for_user"));
}

/// `07-windows-processes.mcr`: the WAIT FOR appear waits pass instantly
/// (`window_exists` scripted true); the `disappear` waits (3s) elapse
/// via the tick driver. `IF WINDOW IN FOCUS` answers true for
/// "Notepad" then false for "Chrome : Canary" (single foreground
/// title), so the second IF's ELSE/ENDIF scan ends the file early —
/// still a clean finish exercising the window/process surface.
#[test]
fn windows_processes_fixture_plays_to_completion() {
    let f = play_fixture_with("07-windows-processes.mcr", |rig| {
        rig.window_exists_result.store(true, Ordering::SeqCst);
        rig.process_exists_result.store(true, Ordering::SeqCst);
        *rig.fg_title.lock().unwrap() = Some("Notepad".to_string());
    });

    let done = Arc::new(AtomicBool::new(false));
    let ticker = spawn_tick_driver(&f.rig, &done);
    assert!(wait_finished(&f, 15_000), "windows fixture did not finish");
    done.store(true, Ordering::SeqCst);
    ticker.join().unwrap();

    assert_eq!(finished_count(&f.events), 1);
    assert!(f.rig.has_call("window_exists"));
    assert!(f.rig.has_call("close_window_by_title"));
    assert!(f.rig.has_call("switch_to_window_by_title"));
    assert!(f.rig.has_call("foreground_window_title"));
}

/// `20-edge-fields.mcr`: all-valid field edge cases. Needs
/// `window_exists` true (two timeout-0 WAIT FORs) and one input watch
/// for the `WAIT FOR USER : x : y : 1 : 0` anything-wait. The first
/// IF PIXEL COLOR EQUALS fails on the empty screen and its scan runs
/// off the end — documented early-exit, still Finished.
#[test]
fn edge_fields_fixture_plays_to_completion() {
    let f = play_fixture_with("20-edge-fields.mcr", |rig| {
        rig.window_exists_result.store(true, Ordering::SeqCst);
    });
    let done = Arc::new(AtomicBool::new(false));
    let driver = spawn_wait_driver(&f.rig, &done);
    assert!(wait_finished(&f, 10_000), "edge fields did not finish");
    done.store(true, Ordering::SeqCst);
    driver.join().unwrap();
    assert_eq!(finished_count(&f.events), 1);
    assert!(f.rig.has_call("watch_any_input"));
    assert!(f.rig.has_call("window_exists"));
    // The Mouse commands before the first IF ran; everything after the
    // failed IF's scan (OPEN FILE, GOTO, tail Keyboard) is skipped.
    assert!(f.rig.has_call("send_mouse_button"));
}

// ---------- simple command fixtures ----------

/// The remaining realistic fixtures are pure input/clipboard/file-URL
/// command streams — every host call is recorded, nothing blocks.
/// `confirm = true` keeps the IF MESSAGE branches on their
/// fall-through path. NOTE: TYPE TEXT/DATE/ENVIRONMENT run the specified
/// clipboard dance with REAL sleeps (~1.7s each, unaffected by
/// `playback_ignore_timeouts`), so fixtures 04/14 need ~15s.
#[test]
fn simple_fixtures_play_to_completion() {
    for name in [
        "01-delays.mcr",
        "02-mouse.mcr",
        "03-keyboard.mcr",
        "04-text-clipboard.mcr",
        "14-escapes.mcr",
        "15-compiled-exe-trailer.mcr",
    ] {
        let f = play_fixture_with(name, |rig| {
            rig.confirm.store(true, Ordering::SeqCst);
        });
        assert!(wait_finished(&f, 60_000), "{name} did not finish");
        assert_eq!(finished_count(&f.events), 1, "{name}");
        match name {
            // DELAYs are host-silent; the delay-prefixed Mouse Click,
            // Enter KeyPress and TYPE TEXT still ran their host calls.
            "01-delays.mcr" | "15-compiled-exe-trailer.mcr" => {
                assert!(f.rig.has_call("set_cursor_pos"), "{name}");
                assert!(f.rig.has_call("send_mouse_button"), "{name}");
                assert!(f.rig.has_call("send_key"), "{name}");
                assert!(f.rig.has_call("clipboard_set_text"), "{name}");
                assert_eq!(
                    progress_count(&f.events),
                    parse(&fixture_text(name)).len(),
                    "{name}"
                );
            }
            // 19 Mouse commands: 18 position the cursor (the
            // `useCurXY=1` Click skips it), 23 button/wheel injections
            // (Click/RightClick are down+up pairs; HorizontalWheel
            // injects like Wheel).
            "02-mouse.mcr" => {
                assert_eq!(f.rig.call_count("set_cursor_pos"), 18, "{name}");
                assert_eq!(f.rig.call_count("send_mouse_button"), 23, "{name}");
                assert_eq!(
                    progress_count(&f.events),
                    parse(&fixture_text(name)).len(),
                    "{name}"
                );
            }
            // 33 Keyboard commands -> 57 send_key calls (KeyPress is a
            // down+up pair) plus the 3 modifier KeyUps at finish and
            // releases for the 6 keys left held (Escape, F13,
            // ShiftLeft, ControlLeft, A via SystemKeyDown, KeyCode200).
            "03-keyboard.mcr" => {
                assert_eq!(f.rig.call_count("send_key"), 66, "{name}");
                assert!(!f.rig.has_call("set_cursor_pos"), "{name}");
                assert!(!f.rig.has_call("send_mouse_button"), "{name}");
                assert_eq!(
                    progress_count(&f.events),
                    parse(&fixture_text(name)).len(),
                    "{name}"
                );
            }
            // 4 TYPE TEXT + 2 TYPE DATE + 2 TYPE ENVIRONMENT clipboard
            // dances (each: clear + set + Ctrl+V) and 4 SET CLIPBOARD.
            // The first IF CLIPBOARD EQUALS is false and has no
            // ELSE/ENDIF, so its scan runs off the end — INCREMENT
            // CLIPBOARD, CLEAR CLIPBOARD, PASTE and WAIT FOR CURSOR
            // never run (hence no is_wait_cursor).
            "04-text-clipboard.mcr" => {
                assert_eq!(f.rig.call_count("clipboard_clear"), 8, "{name}");
                assert_eq!(f.rig.call_count("send_key"), 35, "{name}");
                assert_eq!(f.rig.call_count("prompt_string"), 1, "{name}");
                assert!(f.rig.has_call("clipboard_get_text"), "{name}");
                assert!(!f.rig.has_call("is_wait_cursor"), "{name}");
                assert_eq!(progress_count(&f.events), 13, "{name}");
            }
            // Only the 3 TYPE TEXTs before the IFs run their clipboard
            // dances (3 clears, 12 paste send_keys + 3 finish KeyUps);
            // the false IF CLIPBOARD EQUALS scans off the end, skipping
            // the trailing TYPE TEXTs and SET CLIPBOARD.
            "14-escapes.mcr" => {
                assert_eq!(f.rig.call_count("show_message"), 1, "{name}");
                assert_eq!(f.rig.call_count("confirm_yes_no"), 1, "{name}");
                assert_eq!(f.rig.call_count("clipboard_clear"), 3, "{name}");
                assert_eq!(f.rig.call_count("send_key"), 15, "{name}");
                assert_eq!(progress_count(&f.events), 7, "{name}");
            }
            _ => unreachable!("unexpected fixture {name}"),
        }
    }
}

/// `15-compiled-exe-trailer.mcr` parses to exactly the four real
/// commands — the `abortkey=...` trailer line is not a command.
#[test]
fn compiled_exe_trailer_line_is_not_a_command() {
    let cmds = parse(&fixture_text("15-compiled-exe-trailer.mcr"));
    assert_eq!(cmds.len(), 4);
    let names: Vec<String> = cmds
        .iter()
        .map(|c| c.lock().unwrap().command_name().to_string())
        .collect();
    assert_eq!(
        names,
        vec!["DELAY", "MOUSE", "KEYBOARD", "TYPE TEXT"]
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>()
    );
}

// ---------- corpus 22-37: files/urls, input, file/process/window cmds ----------

/// `06-files-urls.mcr`: OPEN WEBSITE/OPEN FILE, two bare `IF FILE EXISTS`
/// lines with no ENDIF (a false check scans to EOF — spec-faithful, so the
/// DELETE/COPY/PLAY MACRO/RASCONNECT/SHUTDOWN tail may be skipped),
/// DELETE/COPY on nonexistent paths, PLAY MACRO as a runtime no-op
/// (`load_commands` does not inline collections), RASCONNECT ->
/// `connect_vpn`, SHUTDOWN -> `shutdown_system`.
#[test]
fn files_urls_fixture_plays_to_completion() {
    let f = play_fixture("06-files-urls.mcr");
    assert!(wait_finished(&f, 10_000), "files/urls did not finish");
    assert_eq!(finished_count(&f.events), 1);
    // These run before the first IF FILE EXISTS regardless of its answer.
    assert!(f.rig.has_call("open_url"));
    assert!(f.rig.has_call("open_file"));
}

/// `28-keyboard-*.mcr` / `29-mouse-*.mcr`: pure input-command streams —
/// modifier chords, event-name/keycode edge fields (`KeyCode+68`,
/// `keycode65`, `none`, `bogusEvent`), `R`/`C` coord prefixes and i32
/// extremes (wheel delta uses `wrapping_mul`), truncated field tails.
/// Every host call is recorded; nothing blocks.
#[test]
fn keyboard_and_mouse_fixtures_play_to_completion() {
    for name in [
        "28-keyboard-chords.mcr",
        "28-keyboard-events.mcr",
        "28-keyboard-keycode.mcr",
        "28-keyboard-keys.mcr",
        "29-mouse-coords.mcr",
        "29-mouse-events.mcr",
        "29-mouse-recorded.mcr",
        "29-mouse-wheel.mcr",
    ] {
        let f = play_fixture(name);
        assert!(wait_finished(&f, 15_000), "{name} did not finish");
        assert_eq!(finished_count(&f.events), 1, "{name}");
        // Straight-line streams: every parsed command (delay-prefix
        // DelayCommands included) produced a ProgressChanged.
        assert_eq!(
            progress_count(&f.events),
            parse(&fixture_text(name)).len(),
            "{name}"
        );
        if name.starts_with("28-keyboard") {
            // Pure keyboard streams: send_key per key event, zero mouse.
            assert!(f.rig.call_count("send_key") >= 10, "{name}");
            assert!(!f.rig.has_call("set_cursor_pos"), "{name}");
            assert!(!f.rig.has_call("send_mouse_button"), "{name}");
        } else {
            // Pure mouse streams: cursor moves + button/wheel injects.
            // No keyboard commands, so the only send_key calls are the
            // three modifier KeyUps the engine emits at finish.
            assert!(f.rig.call_count("set_cursor_pos") >= 1, "{name}");
            assert!(f.rig.call_count("send_mouse_button") >= 1, "{name}");
            assert_eq!(f.rig.call_count("send_key"), 3, "{name}");
        }
    }
}

/// `30-file-cmds-*.mcr`: OPEN FILE (`open_file` recorded), IF FILE
/// EXISTS chains with no ENDIF (first false check scans to EOF),
/// DELETE/COPY FILE doing REAL fs ops on nonexistent fixture paths
/// only, and RUN CSHARP -> unsupported-execution messages (no-dotnet
/// path forced — see `run_csharp_fixture_reports_unsupported`).
#[test]
fn file_cmd_fixtures_play_to_completion() {
    let _no_dotnet = NoDotnetGuard::new();
    for name in [
        "30-file-cmds-delete-copy.mcr",
        "30-file-cmds-if-exists.mcr",
        "30-file-cmds-open-file.mcr",
        "30-file-cmds-run-csharp.mcr",
    ] {
        let f = play_fixture(name);
        assert!(wait_finished(&f, 15_000), "{name} did not finish");
        assert_eq!(finished_count(&f.events), 1, "{name}");
        match name {
            // DELETE FILE / COPY FILE are real fs ops on nonexistent
            // fixture paths — they have NO host-call surface at all.
            // The only send_key calls are the three modifier KeyUps
            // the engine emits at finish.
            "30-file-cmds-delete-copy.mcr" => {
                assert_eq!(f.rig.call_count("send_key"), 3, "{name}");
                assert!(!f.rig.has_call("open_file"), "{name}");
                assert_eq!(
                    progress_count(&f.events),
                    parse(&fixture_text(name)).len(),
                    "{name}"
                );
            }
            // IF FILE EXISTS is pure fs too: the first false check's
            // ELSE/ENDIF-less scan runs off the end, so at most a few
            // probes run — but never any host surface beyond finish.
            "30-file-cmds-if-exists.mcr" => {
                assert_eq!(f.rig.call_count("send_key"), 3, "{name}");
                assert!(!f.rig.has_call("open_file"), "{name}");
            }
            // Eight OPEN FILE commands (one delay-prefixed) -> eight
            // open_file calls.
            "30-file-cmds-open-file.mcr" => {
                assert_eq!(f.rig.call_count("open_file"), 8, "{name}");
                assert!(f.rig.log_contains("open_file", "notepad.exe"), "{name}");
                assert_eq!(
                    progress_count(&f.events),
                    parse(&fixture_text(name)).len(),
                    "{name}"
                );
            }
            // Six RUN CSHARP commands -> six unsupported-execution
            // messages through the playback host.
            "30-file-cmds-run-csharp.mcr" => {
                assert_eq!(f.rig.call_count("show_message"), 6, "{name}");
                assert!(f
                    .rig
                    .messages
                    .lock()
                    .unwrap()
                    .iter()
                    .all(|m| m.contains("RUN CSHARP execution is not supported")));
                assert_eq!(
                    progress_count(&f.events),
                    parse(&fixture_text(name)).len(),
                    "{name}"
                );
            }
            _ => unreachable!("unexpected fixture {name}"),
        }
    }
}

/// `31-process-cmds-wait-exists.mcr`: every WAIT FOR PROCESS is an
/// `appear` (or a `disappear` whose timeout elapses), so
/// `process_exists = true` satisfies the instant checks and the tick
/// driver covers the two `disappear` timeouts (10s/1.5s of mock tick).
/// `31-process-cmds-edge.mcr` is NOT here — see the non-terminating
/// note below (its `p : Appear`/`p : appear : notanum` pair contradicts
/// any constant host answer).
#[test]
fn process_wait_exists_fixture_plays_to_completion() {
    let f = play_fixture_with("31-process-cmds-wait-exists.mcr", |rig| {
        rig.process_exists_result.store(true, Ordering::SeqCst);
    });
    let done = Arc::new(AtomicBool::new(false));
    let ticker = spawn_tick_driver(&f.rig, &done);
    assert!(wait_finished(&f, 15_000), "wait-exists did not finish");
    done.store(true, Ordering::SeqCst);
    ticker.join().unwrap();
    assert_eq!(finished_count(&f.events), 1);
    assert!(f.rig.has_call("process_exists"));
}

/// `32-window-cmds-*.mcr`: SWITCH TO/CLOSE/MOVE WINDOW and the
/// IF WINDOW IN FOCUS / IF WINDOW EXISTS families — no waits, so a
/// scripted `window_exists = true` + foreground title is enough.
/// `fg_title = "Untitled - Notepad"` satisfies the `.*Notepad.*` regex
/// and the bare `Notepad` like-match; the `Untitled :: - Notepad`
/// captions unescape to "Untitled : - Notepad" (colon, not dash) and
/// do NOT match — documented per-fixture below. The stray `ELSE`/`ENDIF`
/// pair in `32-window-cmds-if.mcr` has no owning IF and is inert.
#[test]
fn window_cmd_fixtures_play_to_completion() {
    for name in [
        "32-window-cmds-if.mcr",
        "32-window-cmds-move.mcr",
        "32-window-cmds-switch-close.mcr",
        "32-window-cmds-workflow.mcr",
    ] {
        let f = play_fixture_with(name, |rig| {
            rig.window_exists_result.store(true, Ordering::SeqCst);
            *rig.fg_title.lock().unwrap() = Some("Untitled - Notepad".to_string());
        });
        assert!(wait_finished(&f, 10_000), "{name} did not finish");
        assert_eq!(finished_count(&f.events), 1, "{name}");
        match name {
            // IF#1 `Notepad` like-matches "Untitled - Notepad"; IF#2's
            // `Untitled :: - Notepad` unescapes to "Untitled : - Notepad"
            // which does NOT regex-match the dash title -> false, and
            // its ELSE/ENDIF scan (through the six nested IF WINDOW
            // EXISTS) runs off the end — the SWITCH/CLOSE tail and the
            // window_exists probes never run. Exactly two focus probes.
            "32-window-cmds-if.mcr" => {
                assert_eq!(f.rig.call_count("foreground_window_title"), 2, "{name}");
                assert!(!f.rig.has_call("window_exists"), "{name}");
            }
            // Six MOVE WINDOW commands -> six set_window_rect_by_title.
            "32-window-cmds-move.mcr" => {
                assert_eq!(f.rig.call_count("set_window_rect_by_title"), 6, "{name}");
            }
            // Seven SWITCH TO WINDOW + five CLOSE WINDOW commands.
            "32-window-cmds-switch-close.mcr" => {
                assert_eq!(f.rig.call_count("switch_to_window_by_title"), 7, "{name}");
                assert_eq!(f.rig.call_count("close_window_by_title"), 5, "{name}");
            }
            // Scripted host: 2 SWITCH (one delay-prefixed), 2 MOVE
            // (one per IF body), 1 unconditional CLOSE (`200 :`), 1
            // IF WINDOW EXISTS probe, 2 IF WINDOW IN FOCUS probes.
            // The last IN FOCUS checks `Untitled :: - Notepad` which
            // unescapes to "Untitled : - Notepad" — no match on the
            // dash title — so its `100 : CLOSE WINDOW : Notepad` is
            // skipped by the ELSE/ENDIF scan.
            "32-window-cmds-workflow.mcr" => {
                assert_eq!(f.rig.call_count("switch_to_window_by_title"), 2, "{name}");
                assert_eq!(f.rig.call_count("set_window_rect_by_title"), 2, "{name}");
                assert_eq!(f.rig.call_count("close_window_by_title"), 1, "{name}");
                assert_eq!(f.rig.call_count("window_exists"), 1, "{name}");
                assert_eq!(f.rig.call_count("foreground_window_title"), 2, "{name}");
            }
            _ => unreachable!("unexpected fixture {name}"),
        }
    }
}

/// `33-playmacro-*.mcr`: PLAY MACRO is a runtime no-op under
/// `load_commands` (no collection inlining — referenced files need not
/// exist), so basic/edge are comment+no-op streams; child/parent still
/// exercise their own LABEL/GOTO flow (`GOTO : parent_end` /
/// `GOTO : child_exit` resolve within each flat file). The lowercase
/// `play macro` line is an unknown command and is skipped.
#[test]
fn playmacro_fixtures_play_to_completion() {
    for name in [
        "33-playmacro-basic.mcr",
        "33-playmacro-child.mcr",
        "33-playmacro-edge.mcr",
        "33-playmacro-parent.mcr",
    ] {
        let f = play_fixture(name);
        assert!(wait_finished(&f, 10_000), "{name} did not finish");
        assert_eq!(finished_count(&f.events), 1, "{name}");
        match name {
            // PLAY MACRO is a runtime no-op: no host calls beyond the
            // finish boilerplate, and every parsed command (comments,
            // the delay-prefixed PLAY MACRO) still produced a
            // ProgressChanged — straight-line, so it equals parse len.
            "33-playmacro-basic.mcr" => {
                assert_eq!(f.rig.call_count("send_key"), 3, "{name}");
                assert_eq!(
                    progress_count(&f.events),
                    parse(&fixture_text(name)).len(),
                    "{name}"
                );
            }
            // child: LABEL/GOTO flow plus one `Keyboard : A : KeyPress`
            // -> 2 command send_key calls + 3 finish KeyUps.
            "33-playmacro-child.mcr" => {
                assert_eq!(f.rig.call_count("send_key"), 5, "{name}");
            }
            // edge: REPEAT/IF FILE EXISTS wrap PLAY MACRO no-ops; no
            // input commands -> finish boilerplate only.
            "33-playmacro-edge.mcr" | "33-playmacro-parent.mcr" => {
                assert_eq!(f.rig.call_count("send_key"), 3, "{name}");
            }
            _ => unreachable!("unexpected fixture {name}"),
        }
    }
}

/// `34-delay-prefix-values/quirks/whitespace.mcr`: `<int> : ` delay
/// prefixes fold into DelayCommands (ignored under
/// `playback_ignore_timeouts`) across DELAY/Mouse/Keyboard and the
/// quirk lines (`100 : NOT A REAL COMMAND` emits the delay then drops
/// the unknown command; `200 : 100 : DELAY : 5` double-prefix;
/// `+0`/`-0`/whitespace prefixes). NOT `34-delay-prefix-commands.mcr`
/// — that one is non-terminating (see below).
#[test]
fn delay_prefix_fixtures_play_to_completion() {
    for name in [
        "34-delay-prefix-values.mcr",
        "34-delay-prefix-quirks.mcr",
        "34-delay-prefix-whitespace.mcr",
    ] {
        let f = play_fixture(name);
        assert!(wait_finished(&f, 10_000), "{name} did not finish");
        assert_eq!(finished_count(&f.events), 1, "{name}");
        // The fixture's whole point: every `<int> : ` prefix folded
        // into a DelayCommand, so the executed-command count (one
        // ProgressChanged each) equals the parsed command count —
        // including prefixes before unknown commands (`100 : NOT A
        // REAL COMMAND`) and the double-prefix quirk.
        assert_eq!(
            progress_count(&f.events),
            parse(&fixture_text(name)).len(),
            "{name}"
        );
        if name == "34-delay-prefix-whitespace.mcr" {
            // Both Mouse commands survive (the `100 :  Mouse`
            // leading-space keyword parses too) -> two cursor
            // moves + two Click down/up pairs.
            assert_eq!(f.rig.call_count("set_cursor_pos"), 2, "{name}");
            assert_eq!(f.rig.call_count("send_mouse_button"), 4, "{name}");
        } else {
            // values/quirks are pure DELAY streams — no input host
            // calls beyond the finish boilerplate.
            assert_eq!(f.rig.call_count("send_key"), 3, "{name}");
            assert!(!f.rig.has_call("set_cursor_pos"), "{name}");
            assert!(!f.rig.has_call("send_mouse_button"), "{name}");
        }
    }
}

/// `35-escapes-clipboard-csharp.mcr`: `{#crlf#}` / ` :: ` payload
/// escapes in SET CLIPBOARD, IF CLIPBOARD EQUALS and RUN CSHARP. (The
/// sibling `35-escapes-raw-fields.mcr` is non-terminating — see the
/// loops-until-stopped section: its `LABEL : lbl{#crlf#}x` /
/// `GOTO : lbl{#crlf#}x` pair matches literally and self-loops.)
#[test]
fn escapes_clipboard_csharp_fixture_plays_to_completion() {
    let f = play_fixture("35-escapes-clipboard-csharp.mcr");
    assert!(wait_finished(&f, 15_000), "clipboard-csharp did not finish");
    assert_eq!(finished_count(&f.events), 1);
}

/// `35-escapes-text-payloads.mcr`: ten TYPE TEXT commands — each runs
/// the specified clipboard dance with a REAL ~1.7s sleep (unaffected by
/// `playback_ignore_timeouts`), so this fixture alone costs ~17s.
/// `confirm = true` keeps IF MESSAGE on its fall-through path.
#[test]
fn escapes_text_payloads_fixture_plays_to_completion() {
    let f = play_fixture_with("35-escapes-text-payloads.mcr", |rig| {
        rig.confirm.store(true, Ordering::SeqCst);
    });
    assert!(wait_finished(&f, 40_000), "text payloads did not finish");
    assert_eq!(finished_count(&f.events), 1);
    assert!(f.rig.call_count("send_key") >= 10, "TYPE TEXT ran");
}

/// `35-escapes-window-titles.mcr`: escaped window/process captions.
/// `window_exists = false` is REQUIRED — the `disappear : 0` wait is
/// timeout-0 and only a constant `false` satisfies it; the `appear :
/// 5000` wait then elapses via the tick driver. The later
/// `IF WINDOW EXISTS` is false, so its ELSE/ENDIF-less scan runs off
/// the end (the WAIT FOR PROCESS tail is skipped — still Finished).
#[test]
fn escapes_window_titles_fixture_plays_to_completion() {
    let f = play_fixture("35-escapes-window-titles.mcr");
    let done = Arc::new(AtomicBool::new(false));
    let ticker = spawn_tick_driver(&f.rig, &done);
    assert!(wait_finished(&f, 15_000), "window titles did not finish");
    done.store(true, Ordering::SeqCst);
    ticker.join().unwrap();
    assert_eq!(finished_count(&f.events), 1);
    assert!(f.rig.has_call("window_exists"));
}

/// `36-field-edge-empty-middle.mcr`: empty fields mid-list across
/// TYPE TEXT/OPEN FILE/SET CLIPBOARD/Mouse/Keyboard/REPEAT. The
/// `WAIT FOR USER : 88 : 3 :  : 1000` has an EMPTY anything flag ->
/// hotkey wait on vk 88 inside a fixed `REPEAT : 4`; the wait driver
/// presses it each pass.
#[test]
fn field_edge_empty_middle_fixture_releases_on_scripted_input() {
    let f = play_fixture("36-field-edge-empty-middle.mcr");
    let done = Arc::new(AtomicBool::new(false));
    let driver = spawn_wait_driver(&f.rig, &done);
    assert!(wait_finished(&f, 15_000), "empty-middle did not finish");
    done.store(true, Ordering::SeqCst);
    driver.join().unwrap();
    assert_eq!(finished_count(&f.events), 1);
}

/// `36-field-edge-numeric.mcr` is effectively NON-TERMINATING: its
/// `DELAY : 5 : 1 : 2147483647` sets `randomize = 1` with
/// `randomize_milliseconds = i32::MAX`, and `pause_execution` adds
/// `rand(0..2147483647)` REAL milliseconds on top of the base delay —
/// `playback_ignore_timeouts` only scales `pause_in_milliseconds`, not
/// the random component (spec-faithful), so the expected sleep is ~12
/// days. `stop()` still interrupts the 50ms pause slices, so the
/// loops-until-stopped contract holds. The later
/// `WAIT FOR USER : 88 : 3 : 0 : 2147483647` hotkey wait and the
/// `anything = 1` variant are never reached.
#[test]
fn field_edge_numeric_fixture_loops_until_stopped() {
    let f = play_fixture("36-field-edge-numeric.mcr");
    // Positive wait first: the worker must actually be running — a bare
    // sleep + assert flakes when the worker thread is starved past the
    // window. The 300ms dwell then gives a wrongly-terminating run time
    // to emit Finished before the negative count check.
    assert!(
        wait_until(|| f.engine.worker_alive(), 3000),
        "random-DELAY sleep should still run"
    );
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(finished_count(&f.events), 0);
    f.engine.stop();
    assert!(wait_finished(&f, 5000), "stop did not finish playback");
    assert_eq!(finished_count(&f.events), 1);
}

/// `36-field-edge-values.mcr`: `=`/`;`/tab/space payloads and extra
/// trailing fields. Both `GOTO`s target labels that don't exist ->
/// documented no-op. `confirm = true` keeps IF MESSAGE on the
/// fall-through path so the `WAIT FOR USER : 88 : 3 : 0 : 5000` tail
/// actually runs — the wait driver presses vk 88. Five TYPE
/// TEXT/DATE/ENVIRONMENT commands run the real clipboard dance (~9s).
#[test]
fn field_edge_values_fixture_releases_on_scripted_input() {
    let f = play_fixture_with("36-field-edge-values.mcr", |rig| {
        rig.confirm.store(true, Ordering::SeqCst);
    });
    let done = Arc::new(AtomicBool::new(false));
    let driver = spawn_wait_driver(&f.rig, &done);
    assert!(wait_finished(&f, 30_000), "values did not finish");
    done.store(true, Ordering::SeqCst);
    driver.join().unwrap();
    assert_eq!(finished_count(&f.events), 1);
}

/// `36-field-edge-trailing.mcr`: trailing `" :"` / empty tail fields.
/// `window_exists = true` is REQUIRED — `WAIT FOR : win title :
/// appear :` has an empty ms -> 0 = forever, satisfied only by
/// appear+true. `WAIT FOR PROCESS : proc : disappear :` is satisfied
/// by the default `process_exists = false`. The first `GOTO : done :`
/// has no such LABEL -> no-op; the false `IF WINDOW IN FOCUS` scan
/// skips the IF CLIPBOARD tail.
#[test]
fn field_edge_trailing_fixture_plays_to_completion() {
    let f = play_fixture_with("36-field-edge-trailing.mcr", |rig| {
        rig.window_exists_result.store(true, Ordering::SeqCst);
    });
    assert!(wait_finished(&f, 15_000), "trailing did not finish");
    assert_eq!(finished_count(&f.events), 1);
    assert!(f.rig.has_call("window_exists"));
}

/// `24-if-pixel-*.mcr` / `25-if-image-*.mcr`: FIND/IF PIXEL and
/// FIND/IF IMAGE field edges (rect order, R/C prefixes, flag and
/// payload quirks) on an empty screen — captures return None, every
/// condition takes the documented not-found path and the first false
/// IF's ELSE/ENDIF-less scan runs off the end. Still Finished.
#[test]
fn pixel_and_image_edge_fixtures_play_to_completion() {
    for name in [
        "24-if-pixel-color-equals.mcr",
        "24-if-pixel-find-pixel.mcr",
        "24-if-pixel-found.mcr",
        "25-if-image-basics.mcr",
        "25-if-image-field-edges.mcr",
        "25-if-image-payload-quirks.mcr",
    ] {
        let f = play_fixture(name);
        assert!(wait_finished(&f, 15_000), "{name} did not finish");
        assert_eq!(finished_count(&f.events), 1, "{name}");
        // The Rig screen is 0x0 with no capture: every screen probe
        // takes the documented not-found path, the first false IF's
        // ELSE/ENDIF-less scan runs off the end, and no match ever
        // moves the cursor.
        assert!(!f.rig.has_call("set_cursor_pos"), "{name}");
        match name {
            // Eight FIND PIXEL commands, no IFs: all run. The two
            // foreground-only ones resolve the foreground window
            // first and bail (no fg window) before any dimension
            // probe; the other six bail on the 0x0 screen right
            // after the dimension probes — no capture, no reads.
            "24-if-pixel-find-pixel.mcr" => {
                assert_eq!(
                    progress_count(&f.events),
                    parse(&fixture_text(name)).len(),
                    "{name}"
                );
                assert_eq!(f.rig.call_count("screen_width"), 6, "{name}");
                assert_eq!(f.rig.call_count("screen_height"), 6, "{name}");
                assert!(!f.rig.has_call("capture_screen_rgb24"), "{name}");
            }
            // First IF PIXEL COLOR EQUALS fails and scans off the end:
            // exactly one get_pixel_rgb and NO 1x1 capture probe — the
            // Rig screen is 0x0, so the probe is outside
            // `screen_bounds()` and the fallback returns None without
            // attempting the capture (ENG-4); the 0x00FF00FF sentinel
            // still feeds the comparison, so the branch is unchanged.
            "24-if-pixel-color-equals.mcr" => {
                assert_eq!(f.rig.call_count("get_pixel_rgb"), 1, "{name}");
                assert_eq!(f.rig.call_count("capture_screen_rgb24"), 0, "{name}");
            }
            // First IF PIXEL FOUND fails on the empty screen (find_pixel
            // returns before any capture): one dimension probe pair.
            "24-if-pixel-found.mcr" => {
                assert_eq!(f.rig.call_count("screen_width"), 1, "{name}");
                assert_eq!(f.rig.call_count("screen_height"), 1, "{name}");
                assert!(!f.rig.has_call("capture_screen_rgb24"), "{name}");
            }
            // 25-if-image-*: IF IMAGE captures BEFORE checking its
            // payload (documented quirk). FIND IMAGE whose search
            // region resolves empty on the 0x0 screen (full-screen
            // or fg-window with no fg window) no longer attempts a
            // capture for it; an explicit non-empty region still
            // captures. The false IF IMAGE condition then scans
            // off the end.
            "25-if-image-basics.mcr" => {
                // Only the first IF IMAGE captures.
                assert_eq!(f.rig.call_count("capture_screen_rgb24"), 1, "{name}");
                assert!(f.rig.has_call("screen_width"), "{name}");
            }
            "25-if-image-payload-quirks.mcr" => {
                // Empty-payload fg IF IMAGE early-outs: no capture.
                assert_eq!(f.rig.call_count("capture_screen_rgb24"), 0, "{name}");
                assert!(f.rig.has_call("screen_width"), "{name}");
            }
            "25-if-image-field-edges.mcr" => {
                // 3 explicit-region FIND IMAGEs + 1 IF IMAGE.
                assert_eq!(f.rig.call_count("capture_screen_rgb24"), 4, "{name}");
                assert!(f.rig.has_call("screen_width"), "{name}");
            }
            _ => unreachable!("unexpected fixture {name}"),
        }
    }
}

/// `26-flow-nest-if-else.mcr`: five-deep IF MESSAGE -> nested
/// window/process/clipboard IFs -> ELSE cascade. `confirm = false`
/// takes the "user declined" ELSE; every inner condition is false on
/// the default host so the nested blocks scan-skip cleanly to the
/// trailing IF PIXEL FOUND.
#[test]
fn flow_nest_if_else_fixture_plays_to_completion() {
    let f = play_fixture_with("26-flow-nest-if-else.mcr", |rig| {
        rig.confirm.store(false, Ordering::SeqCst);
    });
    assert!(wait_finished(&f, 10_000), "if-else did not finish");
    assert_eq!(finished_count(&f.events), 1);
    assert!(f.rig.has_call("confirm_yes_no"));
}

/// `26-flow-nest-repeat-depth.mcr`: REPEAT 3 { REPEAT 2 { REPEAT 4 {
/// EXIT LOOP on iteration 3 } PAUSE PLAYBACK } ... } — PAUSE PLAYBACK
/// really pauses the engine (even though the Rig's host callback only
/// records it, like the headless runner host), so the test resumes
/// like a user would; the outer BREAKPOINT then stops playback on
/// the first pass -> Finished.
#[test]
fn flow_nest_repeat_depth_fixture_plays_to_completion() {
    let f = play_fixture("26-flow-nest-repeat-depth.mcr");
    let deadline = Instant::now() + Duration::from_millis(10_000);
    while finished_count(&f.events) == 0 && Instant::now() < deadline {
        if f.engine.is_paused() && !f.engine.worker_alive() {
            f.engine.resume();
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(wait_finished(&f, 10_000), "repeat-depth did not finish");
    assert_eq!(finished_count(&f.events), 1);
    assert!(f.rig.has_call("pause_playback"));
    assert!(f.rig.has_call("stop_playback"));
}

/// `23-wait-for-cursor-edge.mcr`: WAIT FOR CURSOR keyword/field quirks
/// — `is_wait_cursor` stays false so every variant (bare, delay-
/// prefixed, trailing-field, lowercase-unknown) returns or skips
/// immediately.
#[test]
fn wait_for_cursor_edge_fixture_plays_to_completion() {
    let f = play_fixture("23-wait-for-cursor-edge.mcr");
    assert!(wait_finished(&f, 10_000), "cursor edge did not finish");
    assert_eq!(finished_count(&f.events), 1);
    assert!(f.rig.has_call("is_wait_cursor"));
}

/// `23-wait-for-user-anything.mcr`: every WAIT FOR USER uses
/// `anything = 1` (including the garbage/empty key fields) -> input
/// watches; the wait driver fires each watch. The timeout-0 variants
/// can ONLY be released this way since tick stays 0.
#[test]
fn wait_for_user_anything_fixture_releases_on_scripted_input() {
    let f = play_fixture("23-wait-for-user-anything.mcr");
    let done = Arc::new(AtomicBool::new(false));
    let driver = spawn_wait_driver(&f.rig, &done);
    assert!(wait_finished(&f, 15_000), "anything waits did not finish");
    done.store(true, Ordering::SeqCst);
    driver.join().unwrap();
    assert_eq!(finished_count(&f.events), 1);
    assert!(f.rig.call_count("watch_any_input") >= 9);
}

/// `22-wait-window-user-cursor.mcr`: WAIT FOR CURSOR + the WAIT FOR
/// USER hotkey/anything matrix. Its `WAIT FOR WINDOW : Notepad`
/// line uses the displayed name and loads as WAIT FOR (appear,
/// timeout 0), so `window_exists` is scripted true to satisfy it.
/// The extended wait driver presses the timeout-0 hotkeys (88, 32, 1 —
/// added to its press list for exactly this fixture) and fires the
/// anything watches; the tick driver covers the finite timeouts
/// (7500/2000/30000 ms of mock tick).
#[test]
fn wait_window_user_cursor_fixture_releases_on_scripted_input() {
    let f = play_fixture_with("22-wait-window-user-cursor.mcr", |rig| {
        rig.window_exists_result.store(true, Ordering::SeqCst);
    });
    let done = Arc::new(AtomicBool::new(false));
    let driver = spawn_wait_driver(&f.rig, &done);
    let ticker = spawn_tick_driver(&f.rig, &done);
    assert!(
        wait_finished(&f, 15_000),
        "user-cursor waits did not finish"
    );
    done.store(true, Ordering::SeqCst);
    driver.join().unwrap();
    ticker.join().unwrap();
    assert_eq!(finished_count(&f.events), 1);
    assert!(f.rig.call_count("watch_any_input") >= 3);
    assert!(f.rig.call_count("try_register_hotkey") >= 8);
    assert!(f.rig.has_call("window_exists"));
}

/// `23-wait-for-user-hotkey.mcr`: pure hotkey waits — the timeout-0
/// waits on vk 88 / -5 and the i32::MAX-timeout wait on vk 2147483647
/// are released by the extended press list; every finite timeout
/// (250ms..10000ms) elapses via the tick driver at ~10x real time.
#[test]
fn wait_for_user_hotkey_fixture_releases_on_scripted_input() {
    let f = play_fixture("23-wait-for-user-hotkey.mcr");
    let done = Arc::new(AtomicBool::new(false));
    let driver = spawn_wait_driver(&f.rig, &done);
    let ticker = spawn_tick_driver(&f.rig, &done);
    assert!(wait_finished(&f, 20_000), "hotkey waits did not finish");
    done.store(true, Ordering::SeqCst);
    driver.join().unwrap();
    ticker.join().unwrap();
    assert_eq!(finished_count(&f.events), 1);
    assert!(f.rig.call_count("try_register_hotkey") >= 10);
}

/// `37-realworld-file-backup.mcr` / `login-form` / `notepad-note`:
/// realistic end-to-end flows.
/// - backup: IF FILE EXISTS on UNC paths is false -> ELSE MESSAGE BOX;
///   WAIT FOR CURSOR is instant; `confirm = false` takes the ELSE
///   CLEAR CLIPBOARD tail into SHUTDOWN : 4 (= Lock -> lock_workstation).
/// - login-form / notepad-note: `window_exists = true` satisfies every
///   WAIT FOR appear instantly; notepad-note additionally wants
///   `process_exists = true` + `fg_title` for its IN FOCUS/PROCESS
///   tail. Three+two TYPE TEXT commands run the real clipboard dance.
/// SKIPPED realworld fixtures (terminate but too slow for the suite):
/// - `37-realworld-daily-report.mcr` — ~80-120s (REPEAT : 12 body,
///   TYPE DATE/TEXT clipboard-dance sleeps, three WAIT FORs).
/// - `37-realworld-game-macro.mcr` — ~2min: its `DELAY : 800 : 1 :
///   1200` inside `REPEAT : 200` adds rand(0..1200) REAL ms per pass
///   (~600ms avg x 200); `playback_ignore_timeouts` does not scale the
///   random component. Its `WAIT FOR USER : 81 : 3 : 0 : 30000` would
///   also need the tick driver — and vk 81 is the abort hotkey
///   (Ctrl+Q), so the wait driver must NOT press it.
#[test]
fn realworld_fixtures_play_to_completion() {
    let backup = play_fixture_with("37-realworld-file-backup.mcr", |rig| {
        rig.window_exists_result.store(true, Ordering::SeqCst);
        rig.process_exists_result.store(true, Ordering::SeqCst);
    });
    assert!(wait_finished(&backup, 15_000), "file-backup did not finish");
    assert_eq!(finished_count(&backup.events), 1);
    // SHUTDOWN : 4 is Lock -> lock_workstation (1/2/3 map to
    // shutdown_system codes).
    assert!(backup.rig.has_call("lock_workstation"));

    let login = play_fixture_with("37-realworld-login-form.mcr", |rig| {
        rig.window_exists_result.store(true, Ordering::SeqCst);
    });
    assert!(wait_finished(&login, 20_000), "login-form did not finish");
    assert_eq!(finished_count(&login.events), 1);
    assert!(login.rig.has_call("open_url"));

    let notepad = play_fixture_with("37-realworld-notepad-note.mcr", |rig| {
        rig.window_exists_result.store(true, Ordering::SeqCst);
        rig.process_exists_result.store(true, Ordering::SeqCst);
        *rig.fg_title.lock().unwrap() = Some("Untitled - Notepad".to_string());
    });
    assert!(
        wait_finished(&notepad, 20_000),
        "notepad-note did not finish"
    );
    assert_eq!(finished_count(&notepad.events), 1);
    assert!(notepad.rig.has_call("close_window_by_title"));
}

// ---------- corpus 38-44: case/label/keyword edges + vpn/shutdown ----------

/// `38-case-keywords.mcr`: keyword case sweep. Lowercase/mixed-case
/// keywords (`delay`, `type text`, `DeLaY`, `MoUsE`, `EndIf`,
/// `RePeAt`, `breakpoint`, `paste`, `shutdown : 1`, ...) parse to
/// the canonical commands instead of being silently dropped; only
/// `wait for cursor : 1` (a bare keyword carrying fields) is
/// skipped. Parse-only: playing it would hit the breakpoint, the
/// shutdown and a wait-forever, by design of the sweep.
#[test]
fn case_keywords_fixture_parses_canonically() {
    let text = std::fs::read_to_string(format!("{FIXTURE_DIR}/38-case-keywords.mcr")).unwrap();
    let cmds = mcr::parse_commands(&text).unwrap();
    let lines: Vec<String> = cmds.iter().map(|c| c.lock().unwrap().to_line()).collect();
    assert_eq!(lines.len(), 24, "{lines:?}");
    for want in [
        "DELAY : 5",
        "TYPE TEXT : x",
        "GOTO : x",
        "ENDIF",
        "BREAKPOINT",
        "PASTE",
        "SHUTDOWN : 1",
        "Mouse : 1 : 2 : Click : 0 : 0 : 0",
    ] {
        assert!(lines.iter().any(|l| l == want), "missing {want}: {lines:?}");
    }
}

/// `39-label-comment-collisions.mcr`: `LABELS`/`LABELED`/`COMMENTED`/
/// `COMMENTS` hit the specified `StartsWith("LABEL")`/`StartsWith("COMMENT")`
/// prefixes (payloads keep the suffix, e.g: label `S : spaced`),
/// `LABEL:no_sep_more` parses via the same prefix, lowercase
/// `label`/`comment` parse as LABEL/COMMENT, and `GOTO:ok` loads
/// via the hand-authored separator spelling (its target label
/// does not exist, so playback warns and moves on). LABEL/COMMENT are
/// no-ops, so the file is just DELAY + markers -> clean finish.
#[test]
fn label_comment_collisions_fixture_plays_to_completion() {
    let f = play_fixture("39-label-comment-collisions.mcr");
    assert!(
        wait_finished(&f, 10_000),
        "label/comment collisions did not finish"
    );
    assert_eq!(finished_count(&f.events), 1);
    // No GOTO target exists — nothing jumped, nothing blocked.
    assert!(!f.rig.has_call("stop_playback"));
}

/// `40-bare-keyword-suffixes.mcr`: bare keywords carrying ` : x` /
/// ` :` / `:x` suffixes parse to NOTHING (the bare match precedes the
/// trailing-`" :"` strip and none are field keywords), while the bare
/// `BREAKPOINT`/`PASTE`/`EXIT LOOP`/`PAUSE PLAYBACK`/`ENDREPEAT`/
/// `CLEAR CLIPBOARD`/`ENDIF`/`ELSE` lines, `TYPE TEXT:x` (the
/// hand-authored separator spelling), `TYPE TEXT : ok` and
/// `WAIT FOR CURSOR` do parse. `TYPE TEXT:x` runs first, then
/// BREAKPOINT stops playback before PASTE/EXIT LOOP can run (EXIT
/// LOOP outside a REPEAT would panic into the catch-all anyway).
#[test]
fn bare_keyword_suffixes_fixture_plays_to_completion() {
    let f = play_fixture("40-bare-keyword-suffixes.mcr");
    assert!(
        wait_finished(&f, 10_000),
        "bare keyword suffixes did not finish"
    );
    assert_eq!(finished_count(&f.events), 1);
    assert!(f.rig.has_call("stop_playback"), "BREAKPOINT ran");
    // The one clear is TYPE TEXT:x's paste-restore before the
    // BREAKPOINT; CLEAR CLIPBOARD (and TYPE TEXT : ok) follow the
    // BREAKPOINT and must not add another.
    assert_eq!(
        f.rig.call_count("clipboard_clear"),
        1,
        "only TYPE TEXT:x's paste-restore may clear the clipboard"
    );
}

/// `41-repeat-minimal.mcr`: short-field REPEAT forms — fixed count,
/// prompt flag (Rig `prompt_int` returns the default 1), clipboard flag
/// (clipboard is None -> count stays 0 -> zero iterations), prompt +
/// clipboard together (prompt wins, `else if`), plus `IF ITERATION
/// EQUALS` with and without the mod flag inside and outside a REPEAT.
/// All loops are bounded -> clean finish.
#[test]
fn repeat_minimal_fixture_plays_to_completion() {
    let f = play_fixture("41-repeat-minimal.mcr");
    assert!(wait_finished(&f, 10_000), "repeat minimal did not finish");
    assert_eq!(finished_count(&f.events), 1);
    // The two prompt-flag REPEATs asked for an iteration count.
    assert!(f.rig.call_count("prompt_int") >= 2);
    // The clipboard-flag REPEAT read the clipboard once.
    assert!(f.rig.has_call("clipboard_get_text"));
}

/// `42-empty-middle-payloads.mcr`: `X :  : y` empty-middle fields store
/// `""` — TYPE TEXT/TYPE DATE/TYPE ENVIRONMENT early-return on empty,
/// MESSAGE BOX/OPEN WEBSITE record empty args, RUN CSHARP reports
/// unsupported, IF MESSAGE falls through with `confirm = true`, and
/// `IF FILE EXISTS :  : x` (empty filename) is false -> its ELSE/ENDIF-
/// less scan runs off the end of the file (spec-faithful), skipping the
/// DELETE/GOTO/PLAY MACRO/OPEN FILE/COPY FILE/RASCONNECT/IF CLIPBOARD/
/// CLOSE WINDOW/MOVE WINDOW tail. Still a clean Finished.
#[test]
fn empty_middle_payloads_fixture_plays_to_completion() {
    let f = play_fixture_with("42-empty-middle-payloads.mcr", |rig| {
        rig.confirm.store(true, Ordering::SeqCst);
    });
    assert!(
        wait_finished(&f, 15_000),
        "empty middle payloads did not finish"
    );
    assert_eq!(finished_count(&f.events), 1);
    // The pre-IF commands ran with their empty payloads.
    assert!(f.rig.has_call("show_message"), "MESSAGE BOX ran");
    assert!(f.rig.has_call("open_url"), "OPEN WEBSITE ran");
    assert!(f.rig.has_call("confirm_yes_no"), "IF MESSAGE ran");
    // The IF FILE EXISTS tail-scan skipped everything after it.
    assert!(!f.rig.has_call("connect_vpn"), "RASCONNECT was skipped");
    assert!(!f.rig.has_call("close_window_by_title"));
}

/// `43-wait-for-user-flags.mcr`: `anything` values `yes`/`true`/empty/`0`
/// are all != `"1"`, so those waits parse key/modifier fields (all vk 88,
/// mods 3) and register hotkeys; the `1` variant waits for any input.
/// Timeouts are 500/0/100/1/1 ms of mock tick — tick stays 0, so ONLY
/// the wait driver's hotkey presses (vk 88) and input watch release them.
#[test]
fn wait_for_user_flags_fixture_releases_on_scripted_input() {
    let f = play_fixture("43-wait-for-user-flags.mcr");
    let done = Arc::new(AtomicBool::new(false));
    let driver = spawn_wait_driver(&f.rig, &done);
    assert!(
        wait_finished(&f, 15_000),
        "wait-for-user flags did not finish"
    );
    done.store(true, Ordering::SeqCst);
    driver.join().unwrap();
    assert_eq!(finished_count(&f.events), 1);
    // Four hotkey waits (yes/true/empty/0) + one anything wait (1).
    assert!(
        f.rig.call_count("try_register_hotkey") >= 8,
        "resume+abort chords"
    );
    assert!(f.rig.call_count("watch_any_input") >= 1);
}

/// `44-vpn-shutdown-cmds.mcr`: isolated RASCONNECT/SHUTDOWN lines.
/// RASCONNECT stores its name RAW — `My :: VPN` keeps the literal `::`
/// (no ` :: ` unescape on this command) and `connect_vpn` receives it
/// verbatim; `to_line` re-emits the identical line. SHUTDOWN stores the
/// raw discriminant: 1->shutdown_system(1), 2->(2), 3=LogOff->(0).
#[test]
fn vpn_shutdown_fixture_plays_to_completion() {
    let f = play_fixture("44-vpn-shutdown-cmds.mcr");
    assert!(wait_finished(&f, 10_000), "vpn/shutdown did not finish");
    assert_eq!(finished_count(&f.events), 1);
    let log = f.rig.log.lock().unwrap();
    let vpn: Vec<&str> = log
        .iter()
        .filter(|c| c.name == "connect_vpn")
        .map(|c| c.args.as_str())
        .collect();
    assert_eq!(
        vpn,
        ["(\"MyVPN\")", "(\"Work Dial-up\")", "(\"My :: VPN\")"],
        "RASCONNECT names arrive raw, :: un-unescaped"
    );
    let shutdown: Vec<&str> = log
        .iter()
        .filter(|c| c.name == "shutdown_system")
        .map(|c| c.args.as_str())
        .collect();
    // SHUTDOWN : 1 -> ShutDown -> code 1; : 2 -> Reboot -> code 2;
    // : 3 -> LogOff -> shutdown code 0 (NOT 3 — the file discriminant
    // and the host ShutdownSystem code are different enums).
    assert_eq!(shutdown, ["(code=1)", "(code=2)", "(code=0)"]);
    drop(log); // release before has_call re-locks the same mutex
    assert!(!f.rig.has_call("lock_workstation"), "no SHUTDOWN : 4");
}

// ---------- non-terminating / malformed ----------

/// Fixtures that parse cleanly but can NEVER finish against the mock
/// host's constant answers — each has a `*_loops_until_stopped`
/// contract test below pinning "worker stays alive, `stop()` ends it":
/// - `22-wait-window-timeouts.mcr` / `22-wait-window-titles.mcr` /
///   `22-wait-window-process.mcr` / `23-wait-for-window-process-edge.mcr`:
///   each mixes timeout-0 `appear` and `disappear` waits on the same
///   window/process, so no single `window_exists`/`process_exists`
///   answer satisfies both (and the huge/abs'd timeouts like
///   2147483647/999999999 ms outlive any reasonable tick driver).
/// - `31-process-cmds-edge.mcr`: `WAIT FOR PROCESS : p : Appear : 0`
///   parses `Appear` != `appear` -> waits for DISAPPEAR forever (needs
///   process_exists=false), while `p : appear : notanum` has ms=0 ->
///   waits for APPEAR forever (needs true). Same name `p` — contradiction.
/// - `35-escapes-raw-fields.mcr`: `LABEL : lbl{#crlf#}x` /
///   `GOTO : lbl{#crlf#}x` — raw (unescaped) fields on both sides match
///   literally, so the GOTO self-loops forever.
/// - `36-field-edge-numeric.mcr`: `DELAY : 5 : 1 : 2147483647` sleeps
///   `rand(0..i32::MAX)` REAL ms — `playback_ignore_timeouts` does not
///   scale the random component, so completion is ~12 days out.
/// - `37-realworld-daily-report.mcr`: terminates in principle but costs
///   ~80-120s real time (see `realworld_fixtures_play_to_completion`).
/// - `26-flow-nest-random-repeat.mcr`: terminates in principle but costs
///   ~25-30s real time (random REPEAT counts up to 10x7 nested plus TYPE
///   TEXT clipboard-dance sleeps).

/// `26-flow-nest-goto-label.mcr` parses cleanly but is non-terminating
/// BY DESIGN: the `IF CLIPBOARD EQUALS : done` guard never matches after
/// `INCREMENT CLIPBOARD`, so `GOTO : retry_outer` loops forever; the
/// tail `GOTO : spaced label target` is a second self-loop behind
/// `LABEL : finish`/`BREAKPOINT` that is never reached. Like
/// `10-labels-goto.mcr`, only `stop()` ends it.
#[test]
fn flow_nest_goto_label_fixture_loops_until_stopped() {
    let f = play_fixture("26-flow-nest-goto-label.mcr");
    // Positive wait for the live worker, then a dwell window before the
    // negative Finished count (see field_edge_numeric above).
    assert!(
        wait_until(|| f.engine.worker_alive(), 3000),
        "GOTO loop should still run"
    );
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(finished_count(&f.events), 0);
    f.engine.stop();
    assert!(wait_finished(&f, 5000), "stop did not finish playback");
    assert_eq!(finished_count(&f.events), 1);
}

/// `35-escapes-raw-fields.mcr` is non-terminating BY DESIGN: `LABEL`
/// stores its payload raw and `GOTO` reads its target raw, so both
/// keep the literal `{#crlf#}` — `GOTO : lbl{#crlf#}x` resolves to the
/// LABEL two lines up and the engine's +1 lands right back on the
/// GOTO: a tight LABEL<->GOTO self-loop (the TYPE DATE/ENVIRONMENT/
/// OPEN WEBSITE/DELETE/COPY/RASCONNECT tail never runs). Only
/// `stop()` ends it.
#[test]
fn escapes_raw_fields_fixture_loops_until_stopped() {
    let f = play_fixture("35-escapes-raw-fields.mcr");
    // Positive wait for the live worker, then a dwell window before the
    // negative Finished count (see field_edge_numeric above).
    assert!(
        wait_until(|| f.engine.worker_alive(), 3000),
        "LABEL/GOTO self-loop should still run"
    );
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(finished_count(&f.events), 0);
    f.engine.stop();
    assert!(wait_finished(&f, 5000), "stop did not finish playback");
    assert_eq!(finished_count(&f.events), 1);
}

/// `34-delay-prefix-commands.mcr` is non-terminating: it actually wedges
/// before its `GOTO : start` tail — the first `WAIT FOR : Notepad :
/// appear : 5000` (window_exists=false, tick=0, no drivers) blocks
/// forever, and the later `WAIT FOR USER : 88 : 3 : 0 : 5000` /
/// `WAIT FOR : ... : appear : 5000/10000` / `WAIT FOR PROCESS` waits
/// would too; the GOTO loop makes completion impossible regardless.
#[test]
fn delay_prefix_commands_fixture_loops_until_stopped() {
    let f = play_fixture("34-delay-prefix-commands.mcr");
    // Positive wait for the live worker, then a dwell window before the
    // negative Finished count (see field_edge_numeric above).
    assert!(
        wait_until(|| f.engine.worker_alive(), 3000),
        "wait-blocked playback should still run"
    );
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(finished_count(&f.events), 0);
    f.engine.stop();
    assert!(wait_finished(&f, 5000), "stop did not finish playback");
    assert_eq!(finished_count(&f.events), 1);
}

/// `22-wait-window-timeouts.mcr` mixes timeout-0 `appear`/`disappear`
/// waits on the same caption — `window_exists` = false satisfies every
/// `disappear` instantly but no `appear` ever completes, so the first
/// `WAIT FOR : Notepad : appear : 0 : 0` blocks forever (tick frozen at
/// 0, timeout 0 = infinite). Only `stop()` ends it.
#[test]
fn wait_window_timeouts_fixture_loops_until_stopped() {
    let f = play_fixture("22-wait-window-timeouts.mcr");
    assert!(
        wait_until(|| f.engine.worker_alive(), 3000),
        "blocked WAIT FOR should still run"
    );
    // The leading COMMENT completes -> progress 1; the first WAIT FOR
    // blocks before its own ProgressChanged.
    assert!(
        wait_until(|| progress_count(&f.events) >= 1, 3000),
        "COMMENT should have progressed"
    );
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(finished_count(&f.events), 0);
    f.engine.stop();
    assert!(wait_finished(&f, 5000), "stop did not finish playback");
    assert_eq!(finished_count(&f.events), 1);
}

/// `22-wait-window-titles.mcr`: caption/regex/`::`-escape variants —
/// the `appear : 5000` waits can't elapse (tick frozen at 0) and the
/// `appear : 0` waits are infinite, so playback parks inside a WAIT FOR
/// forever. Only `stop()` ends it.
#[test]
fn wait_window_titles_fixture_loops_until_stopped() {
    let f = play_fixture("22-wait-window-titles.mcr");
    assert!(
        wait_until(|| f.engine.worker_alive(), 3000),
        "blocked WAIT FOR should still run"
    );
    assert!(
        wait_until(|| progress_count(&f.events) >= 1, 3000),
        "COMMENT should have progressed"
    );
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(finished_count(&f.events), 0);
    f.engine.stop();
    assert!(wait_finished(&f, 5000), "stop did not finish playback");
    assert_eq!(finished_count(&f.events), 1);
}

/// `22-wait-window-process.mcr`: process-name matching variants — same
/// contradiction as the window fixture (`process_exists` = false
/// satisfies `disappear` waits but no `appear` ever completes).
#[test]
fn wait_window_process_fixture_loops_until_stopped() {
    let f = play_fixture("22-wait-window-process.mcr");
    assert!(
        wait_until(|| f.engine.worker_alive(), 3000),
        "blocked WAIT FOR PROCESS should still run"
    );
    assert!(
        wait_until(|| progress_count(&f.events) >= 1, 3000),
        "COMMENT should have progressed"
    );
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(finished_count(&f.events), 0);
    f.engine.stop();
    assert!(wait_finished(&f, 5000), "stop did not finish playback");
    assert_eq!(finished_count(&f.events), 1);
}

/// `23-wait-for-window-process-edge.mcr`: mixed window/process edge
/// fields — the leading `appear : 5000` waits only elapse via the tick
/// driver; the timeout-0/abs'd-huge `appear` waits then block forever
/// (`window_exists`/`process_exists` = false).
#[test]
fn wait_for_window_process_edge_fixture_loops_until_stopped() {
    let f = play_fixture("23-wait-for-window-process-edge.mcr");
    let done = Arc::new(AtomicBool::new(false));
    let ticker = spawn_tick_driver(&f.rig, &done);
    assert!(
        wait_until(|| f.engine.worker_alive(), 3000),
        "blocked WAIT FOR should still run"
    );
    assert!(
        wait_until(|| progress_count(&f.events) >= 1, 10_000),
        "finite-timeout waits should progress via the tick driver"
    );
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(finished_count(&f.events), 0);
    f.engine.stop();
    assert!(wait_finished(&f, 5000), "stop did not finish playback");
    assert_eq!(finished_count(&f.events), 1);
    done.store(true, Ordering::SeqCst);
    ticker.join().unwrap();
}

/// `84-wait-for-window-match.mcr` (audit T7): dedicated WAIT FOR
/// caption/match corpus — regex vs plain titles, `::` escapes, an
/// invalid-regex caption, a partial tail and a delay prefix. Scripted
/// `window_exists = true`: every `appear` wait (incl. the timeout-0
/// `Notepad`/`MissingTail` ones) is satisfied instantly while the
/// `disappear` waits burn their finite ms through the tick driver, so
/// playback runs to completion. Asserts the host saw each caption
/// UNESCAPED (` :: ` -> ` : ` on read) with the per-command regex flag.
#[test]
fn wait_for_window_match_fixture_plays_to_completion() {
    let f = play_fixture_with("84-wait-for-window-match.mcr", |rig| {
        rig.window_exists_result.store(true, Ordering::SeqCst);
    });
    let done = Arc::new(AtomicBool::new(false));
    let ticker = spawn_tick_driver(&f.rig, &done);
    assert!(wait_finished(&f, 15_000), "fixture did not finish");
    done.store(true, Ordering::SeqCst);
    ticker.join().unwrap();
    assert_eq!(finished_count(&f.events), 1);
    // Straight-line fixture: one ProgressChanged per parsed command
    // (13 = COMMENT + 10 WAIT FOR + DELAY + WAIT FOR).
    assert_eq!(progress_count(&f.events), 13);
    // Titles arrive unescaped; the regex flag rides along per command.
    for needle in [
        "(\"My Doc : Title\", regex=false)",
        "(\"a : b : c\", regex=false)",
        "(\".*notepad.*\", regex=true)",
        "(\"[A-Z].* - Document\", regex=true)",
        "(\"*wild?card*\", regex=false)",
        "(\"RegexThatNeverCompiles[\", regex=true)",
        "(\"MissingTail\", regex=false)",
        "(\"Delayed Window\", regex=true)",
    ] {
        assert!(
            f.rig.log_contains("window_exists", needle),
            "missing window_exists call {needle}"
        );
    }
}

/// `85-wait-for-window-modes.mcr` (audit T7): appear/disappear modes,
/// timeout-0 waits, `Appear` (case-insensitive mode word -> appear)
/// vs unknown `PRESENT`/`gone` (-> disappear), `Math.Abs`'d negative
/// ms and partial tails. Scripted `window_exists = false` globally
/// with a per-title true for `CaseFlagAppear`: every timeout-0 wait
/// is satisfied instantly in its own direction, while the finite
/// waits (`NeverArrives` 5000, `CaseFlagPresent`/`NegativeTimeout`/
/// `PartialTail` 250) burn their ms through the tick driver.
#[test]
fn wait_for_window_modes_fixture_plays_to_completion() {
    let f = play_fixture_with("85-wait-for-window-modes.mcr", |rig| {
        rig.window_exists_result.store(false, Ordering::SeqCst);
        rig.window_exists_by_title
            .lock()
            .unwrap()
            .push(("CaseFlagAppear".to_string(), true));
    });
    let done = Arc::new(AtomicBool::new(false));
    let ticker = spawn_tick_driver(&f.rig, &done);
    assert!(wait_finished(&f, 15_000), "fixture did not finish");
    done.store(true, Ordering::SeqCst);
    ticker.join().unwrap();
    assert_eq!(finished_count(&f.events), 1);
    // 11 = COMMENT + 8 WAIT FOR + DELAY + WAIT FOR.
    assert_eq!(progress_count(&f.events), 11);
    // Every WAIT FOR polled the host at least once — the timeout-0
    // waits exit on the FIRST check (single call each), the finite
    // waits re-poll until the tick timeout elapses.
    assert!(f.rig.call_count("window_exists") >= 9);
}

/// `31-process-cmds-edge.mcr`: `WAIT FOR PROCESS : p : Appear` loads
/// as APPEAR (case-insensitive mode word) with timeout 0, so with
/// `process_exists` = false the first wait blocks forever and the
/// rest of the fixture is never reached.
#[test]
fn process_cmds_edge_fixture_loops_until_stopped() {
    let f = play_fixture("31-process-cmds-edge.mcr");
    assert!(
        wait_until(|| f.engine.worker_alive(), 3000),
        "blocked WAIT FOR PROCESS should still run"
    );
    assert_eq!(
        progress_count(&f.events),
        0,
        "the timeout-0 appear wait should block on the first command"
    );
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(finished_count(&f.events), 0);
    f.engine.stop();
    assert!(wait_finished(&f, 5000), "stop did not finish playback");
    assert_eq!(finished_count(&f.events), 1);
}

/// `10-labels-goto.mcr` parses cleanly but is non-terminating BY DESIGN:
/// `LABEL : start` / `COMMENT` / `GOTO : start` is an infinite loop.
/// It must never be fed to a completion playback; the engine only ends
/// it via `stop()` (the abort hotkey in real use). This test documents
/// that contract: the worker stays alive until explicitly stopped.
#[test]
fn labels_goto_fixture_loops_until_stopped() {
    let f = play_fixture("10-labels-goto.mcr");
    // Positive wait for the live worker, then a dwell window before the
    // negative Finished count (see field_edge_numeric above).
    assert!(
        wait_until(|| f.engine.worker_alive(), 3000),
        "GOTO loop should still run"
    );
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(finished_count(&f.events), 0);
    f.engine.stop();
    assert!(wait_finished(&f, 5000), "stop did not finish playback");
    assert_eq!(finished_count(&f.events), 1);
}

/// The two malformed fixtures abort the whole-file parse and must
/// never reach `load_commands`: `16-malformed-edge.mcr` fails at line
/// 12 (bare `DELAY` — `array[1]` missing) and `21-edge-errors.mcr` at
/// line 2 (`FIND IMAGE : Qk1G` — valid base64, undecodable image; the
/// C# ctor has no try/catch). Later malformed lines in `16` (bare
/// `LABEL`/`COMMENT`/`GOTO`, bad ints, `C`-prefixed coords) are masked
/// by the earlier abort — covered line-by-line in `mcr_parse.rs`.
#[test]
fn malformed_fixtures_abort_parse_and_must_not_play() {
    for (name, line, line_text) in [
        ("16-malformed-edge.mcr", 12, "DELAY"),
        ("21-edge-errors.mcr", 2, "FIND IMAGE : Qk1G : 0"),
        ("59-parse-error-edges.mcr", 1, "WAIT FOR USER : 88"),
    ] {
        let err = match mcr::parse_commands(&fixture_text(name)) {
            Err(e) => e,
            Ok(_) => panic!("{name} should fail to parse"),
        };
        assert_eq!(err.line, line, "{name}");
        assert_eq!(err.line_text, line_text, "{name}");
    }
}
