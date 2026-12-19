//! Regression tests for the wave-15 playback-hotkey idempotency fix in
//! `PlaybackEngine::register_playback_hotkeys` / `unregister_playback_hotkeys`
//! (`crates/engine/src/playback.rs`).
//!
//! `finish()` deliberately leaves the abort/pause chords armed (the specified
//! `PlaybackForm` keeps `_hkAbort`/`_hkPause` for hotkey-restart), and both
//! real backends FAIL `try_register_hotkey` on an already-held chord. The
//! re-arm path (`rearm_playback_chord`) therefore:
//!   * skips a chord still tracked as armed and identical to the desired one,
//!   * unregisters a STALE tracked chord before registering the new one,
//!   * drops the live chord on an explicit unbind (`vk == 0`),
//!   * leaves tracking untouched on a corrupt vk (negative or past
//!     the byte range).
//!
//! Losing track of a live registration orphans it: the guarded unregister
//! (WAIT FOR USER's `PlaybackForm.PausePlayWaitForUser` `.Registered`-flag
//! cleanup, `FormClosing`, launcher `playback_finished`) reads the tracked
//! slots, so an orphaned chord could never be released and a foreign hotkey
//! squatting the settings chord could never take the key.
//!
//! The `Rig` host below mirrors `playback_semantics.rs`: clone-shared,
//! records every call, keeps armed hotkey callbacks, and — like the real
//! backends — fails `try_register_hotkey` on an already-held chord.

use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use openrecorder_engine::host::{PlatformHost, PlaybackHost};
use openrecorder_engine::mcr;
use openrecorder_engine::playback::{PlaybackEngine, PlaybackEvent};
use openrecorder_engine::primitives::HotkeyModifiers;
use openrecorder_engine::settings::Settings;
use openrecorder_engine::{RecordedCall, SharedCommand};

// ---------- Rig: clone-shared recording host ----------

type HotkeyCallback = Box<dyn FnMut() + Send>;
type HotkeyHandlers = Arc<Mutex<Vec<(i32, HotkeyModifiers, HotkeyCallback)>>>;
type ResumeWaitHook = Arc<Mutex<Option<Arc<dyn Fn() + Send + Sync>>>>;

#[derive(Clone)]
struct Rig {
    log: Arc<Mutex<Vec<RecordedCall>>>,
    started: Arc<Instant>,
    tick: Arc<AtomicI64>,
    stopped: Arc<AtomicBool>,
    hotkeys: HotkeyHandlers,
    /// Bumped by every hotkey (un)registration so `press_hotkey` can tell
    /// whether the fired callback unregistered chords mid-press.
    hotkey_epoch: Arc<AtomicI64>,
    /// Mirrors the UI contract (`record_play.rs` `resume_play_wait_for_user`
    /// -> `engine.register_playback_hotkeys()`): the real PlaybackHost
    /// re-arms the playback chords when WAIT FOR USER resumes. The Rig
    /// can't reach the engine, so tests install the callback here.
    on_resume_wait: ResumeWaitHook,
}

impl Rig {
    fn new() -> Self {
        Self {
            log: Arc::new(Mutex::new(Vec::new())),
            started: Arc::new(Instant::now()),
            tick: Arc::new(AtomicI64::new(0)),
            stopped: Arc::new(AtomicBool::new(false)),
            hotkeys: Arc::new(Mutex::new(Vec::new())),
            hotkey_epoch: Arc::new(AtomicI64::new(0)),
            on_resume_wait: Arc::new(Mutex::new(None)),
        }
    }

    fn rec(&self, name: &'static str, args: String) {
        let at_ms = self.started.elapsed().as_millis() as u64;
        self.log
            .lock()
            .unwrap()
            .push(RecordedCall { name, args, at_ms });
    }

    fn calls(&self) -> Vec<RecordedCall> {
        self.log.lock().unwrap().clone()
    }

    fn clear_log(&self) {
        self.log.lock().unwrap().clear();
    }

    /// Count of recorded calls named `name` whose args contain `needle`.
    fn count_calls(&self, name: &str, needle: &str) -> usize {
        self.calls()
            .iter()
            .filter(|c| c.name == name && c.args.contains(needle))
            .count()
    }

    /// Whether `(vk, mods)` is currently armed on the mock OS.
    fn hotkey_armed(&self, vk: i32, mods: HotkeyModifiers) -> bool {
        self.hotkeys
            .lock()
            .unwrap()
            .iter()
            .any(|(k, m, _)| *k == vk && *m == mods)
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
        cb();
        if self.hotkey_epoch.load(Ordering::SeqCst) == epoch {
            let mut hotkeys = self.hotkeys.lock().unwrap();
            let ins = pos.min(hotkeys.len());
            hotkeys.insert(ins, (vk, mods, cb));
        }
        true
    }
}

impl PlatformHost for Rig {
    fn send_key(&self, vk: i32, event: openrecorder_engine::primitives::KeyboardEventType) {
        self.rec("send_key", format!("(vk={vk}, {event:?})"));
    }
    fn try_register_hotkey(
        &self,
        vk: i32,
        mods: HotkeyModifiers,
        on_press: Box<dyn FnMut() + Send>,
    ) -> bool {
        self.rec("try_register_hotkey", format!("(vk={vk}, mods={mods:?})"));
        let mut hotkeys = self.hotkeys.lock().unwrap();
        // Win32 `RegisterHotKey` fails with ERROR_HOTKEY_ALREADY_REGISTERED
        // when the chord is already held — including by ourselves. This is
        // exactly the backend behaviour the idempotency fix works around.
        if hotkeys.iter().any(|(k, m, _)| *k == vk && *m == mods) {
            return false;
        }
        hotkeys.push((vk, mods, on_press));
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
    fn tick_count(&self) -> i64 {
        self.tick.load(Ordering::SeqCst)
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
        let hook = self.on_resume_wait.lock().unwrap().clone();
        if let Some(hook) = hook {
            hook();
        }
    }
}

// ---------- helpers ----------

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

fn parse(text: &str) -> Vec<SharedCommand> {
    openrecorder_engine::register_command_parsers();
    mcr::parse_commands(text).unwrap()
}

/// Engine over a `Rig` with the resume-wait hook wired to re-arm the
/// playback chords, exactly like the UI `PlaybackHost` does.
fn engine_with_resume_hook(
    settings: Settings,
    commands: Vec<SharedCommand>,
) -> (Arc<PlaybackEngine>, Rig) {
    let rig = Rig::new();
    let engine = Arc::new(PlaybackEngine::new(
        Box::new(rig.clone()),
        Box::new(rig.clone()),
        settings,
    ));
    engine.load_commands(commands);
    let engine2 = engine.clone();
    *rig.on_resume_wait.lock().unwrap() = Some(Arc::new(move || {
        engine2.register_playback_hotkeys();
    }));
    (engine, rig)
}

// Default settings chords: abort = Q+Ctrl (0x51), pause = P+Ctrl (0x50).
const ABORT_VK: i32 = 0x51;
const PAUSE_VK: i32 = 0x50;

// ---------- tests ----------

/// (1) Registering the same chords twice keeps tracking: the second call
/// must not touch the host at all (no unregister, no re-register — the
/// backend would fail the duplicate anyway). The guarded
/// `unregister_playback_hotkeys` afterwards must still release BOTH armed
/// chords — proof the slots were never orphaned.
#[test]
fn reregister_same_chords_is_idempotent_and_unregister_clears() {
    let rig = Rig::new();
    let engine = PlaybackEngine::new(
        Box::new(rig.clone()),
        Box::new(rig.clone()),
        Settings::default(),
    );

    engine.register_playback_hotkeys();
    engine.register_playback_hotkeys(); // identical re-arm (finish/WAIT resume path)

    // Exactly one registration attempt per chord across BOTH calls, and
    // zero unregisters — the second call was a pure skip.
    assert_eq!(rig.count_calls("try_register_hotkey", "vk=81"), 1);
    assert_eq!(rig.count_calls("try_register_hotkey", "vk=80"), 1);
    assert_eq!(rig.count_calls("unregister_hotkey", ""), 0);
    assert!(rig.hotkey_armed(ABORT_VK, HotkeyModifiers::CONTROL));
    assert!(rig.hotkey_armed(PAUSE_VK, HotkeyModifiers::CONTROL));

    engine.unregister_playback_hotkeys();
    assert_eq!(rig.count_calls("unregister_hotkey", "vk=81"), 1);
    assert_eq!(rig.count_calls("unregister_hotkey", "vk=80"), 1);
    assert!(!rig.hotkey_armed(ABORT_VK, HotkeyModifiers::CONTROL));
    assert!(!rig.hotkey_armed(PAUSE_VK, HotkeyModifiers::CONTROL));
    // Nothing left to fire — tracking and OS state agree.
    assert!(!rig.press_hotkey(ABORT_VK));
    assert!(!rig.press_hotkey(PAUSE_VK));
}

/// (2) Re-arming with a DIFFERENT abort chord at the same slot: the stale
/// tracked chord is unregistered BEFORE the new one registers (a live
/// registration must not be orphaned), while the unchanged pause chord is
/// left alone — no unregister, no re-register attempt.
#[test]
fn rearm_replaces_stale_tracked_chord() {
    let rig = Rig::new();
    let engine = PlaybackEngine::new(
        Box::new(rig.clone()),
        Box::new(rig.clone()),
        Settings::default(),
    );
    engine.register_playback_hotkeys();
    rig.clear_log();

    // Same pause chord, new abort chord B (0x42) with the same Ctrl mod.
    let mut settings = Settings::default();
    settings.abort_play_key = 0x42;
    engine.set_settings(settings);
    engine.register_playback_hotkeys();

    // Stale abort chord released exactly once, then the new chord armed.
    assert_eq!(rig.count_calls("unregister_hotkey", "vk=81"), 1);
    assert_eq!(rig.count_calls("try_register_hotkey", "vk=66"), 1);
    // Pause chord untouched: no second registration attempt, no unregister.
    assert_eq!(rig.count_calls("try_register_hotkey", "vk=80"), 0);
    assert_eq!(rig.count_calls("unregister_hotkey", "vk=80"), 0);

    // Order matters: the stale chord must be freed before the new
    // registration is attempted (real backends would fail otherwise only
    // if chords collided — here the assertion pins the specified-order cleanup).
    let calls = rig.calls();
    let unreg_pos = calls
        .iter()
        .position(|c| c.name == "unregister_hotkey" && c.args.contains("vk=81"))
        .expect("unregister of stale abort chord");
    let reg_pos = calls
        .iter()
        .position(|c| c.name == "try_register_hotkey" && c.args.contains("vk=66"))
        .expect("register of new abort chord");
    assert!(unreg_pos < reg_pos, "stale chord must unregister first");

    assert!(rig.hotkey_armed(0x42, HotkeyModifiers::CONTROL));
    assert!(!rig.hotkey_armed(ABORT_VK, HotkeyModifiers::CONTROL));
    assert!(rig.hotkey_armed(PAUSE_VK, HotkeyModifiers::CONTROL));

    // The tracked slot now points at B: the guarded unregister releases B,
    // not the orphaned Q chord.
    engine.unregister_playback_hotkeys();
    assert_eq!(rig.count_calls("unregister_hotkey", "vk=66"), 1);
    assert!(!rig.hotkey_armed(0x42, HotkeyModifiers::CONTROL));
}

/// (3) `unregister_playback_hotkeys` with nothing registered is a no-op —
/// the `Registered`-flag guard means no host calls at all (a foreign
/// hotkey squatting the settings chord is never touched).
#[test]
fn unregister_with_nothing_registered_is_noop() {
    let rig = Rig::new();
    let engine = PlaybackEngine::new(
        Box::new(rig.clone()),
        Box::new(rig.clone()),
        Settings::default(),
    );

    engine.unregister_playback_hotkeys();
    engine.unregister_playback_hotkeys(); // idempotent

    assert_eq!(
        rig.calls().len(),
        0,
        "unexpected host calls: {:?}",
        rig.calls()
    );
}

/// (4) WAIT FOR USER cycle: the engine-side guarded unregister
/// (`PlaybackProxy::pause_play_wait_for_user`, C#
/// `PausePlayWaitForUser`'s `.Registered` guards) releases both playback
/// chords when the wait begins; on resume the UI contract re-arms them via
/// `register_playback_hotkeys`. The abort chord must be functional
/// afterwards — it stops the infinite GOTO loop that follows the wait.
#[test]
fn wait_for_user_guarded_cycle_restores_abort_hotkey() {
    let (engine, rig) = engine_with_resume_hook(
        Settings::default(),
        parse(
            "\
WAIT FOR USER : 88 : 3 : 0 : 60000
LABEL : x
GOTO : x
",
        ),
    );
    let events = Arc::new(Mutex::new(Vec::new()));
    let events2 = events.clone();
    engine.add_event_handler(move |e| events2.lock().unwrap().push(e));

    engine.start();
    // Wait entered: PlaybackProxy unregistered the playback chords and the
    // WAIT FOR USER command armed its own resume (X) + abort (Q+Ctrl) chords.
    assert!(wait_for(
        || rig.hotkey_armed(0x58, HotkeyModifiers::ALT | HotkeyModifiers::CONTROL),
        3000
    ));
    assert!(rig.count_calls("unregister_hotkey", "vk=81") >= 1);
    assert!(!rig.hotkey_armed(PAUSE_VK, HotkeyModifiers::CONTROL));

    // Resume the wait via its own hotkey; the hook re-arms playback chords.
    assert!(rig.press_hotkey(0x58));
    assert!(wait_for(
        || rig.hotkey_armed(ABORT_VK, HotkeyModifiers::CONTROL)
            && rig.hotkey_armed(PAUSE_VK, HotkeyModifiers::CONTROL),
        3000
    ));
    // Playback continued into the infinite GOTO loop.
    assert!(wait_for(|| engine.worker_alive(), 3000));

    // The restored abort chord stops playback — proof re-registration
    // produced a live, tracked binding (not an orphaned or failed one).
    assert!(rig.press_hotkey(ABORT_VK));
    assert!(wait_for(
        || engine.is_stopped() && !engine.worker_alive(),
        3000
    ));
    assert!(wait_for(
        || events
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, PlaybackEvent::Finished { .. })),
        3000
    ));
}

/// `vk == 0` is an explicit unbind (the capture control's
/// Backspace/Delete clear): re-arming drops the live chord instead
/// of leaving the old, now-undocumented chord armed while the UI
/// shows "None". A corrupt vk (negative, or past the byte range)
/// is foreign data, not an unbind: it leaves tracking untouched —
/// attempting it would drop the live chord and then fail (or plant
/// a dead entry on a backend that accepts any VK). Neither state
/// wedges the slot: a later valid edit re-arms normally.
#[test]
fn zero_vk_unbinds_and_corrupt_vk_leaves_tracking_untouched() {
    let rig = Rig::new();
    let engine = PlaybackEngine::new(
        Box::new(rig.clone()),
        Box::new(rig.clone()),
        Settings::default(),
    );
    engine.register_playback_hotkeys();
    rig.clear_log();

    // Abort unbound (0), pause corrupt (-1).
    let mut settings = Settings::default();
    settings.abort_play_key = 0;
    settings.pause_play_key = -1;
    engine.set_settings(settings);
    engine.register_playback_hotkeys();

    // Only the unbind reaches the host: abort released once,
    // nothing registered, pause chord untouched and still armed.
    assert_eq!(rig.count_calls("unregister_hotkey", "vk=81"), 1);
    assert_eq!(rig.count_calls("unregister_hotkey", "vk=80"), 0);
    assert_eq!(rig.count_calls("try_register_hotkey", ""), 0);
    assert!(!rig.hotkey_armed(ABORT_VK, HotkeyModifiers::CONTROL));
    assert!(rig.hotkey_armed(PAUSE_VK, HotkeyModifiers::CONTROL));

    // Swap the roles, with an out-of-byte-range corrupt value:
    // abort corrupt (999), pause unbound (0). The corrupt abort
    // must not resurrect or register anything; pause drops.
    rig.clear_log();
    let mut settings = Settings::default();
    settings.abort_play_key = 999;
    settings.pause_play_key = 0;
    engine.set_settings(settings);
    engine.register_playback_hotkeys();
    assert_eq!(rig.count_calls("unregister_hotkey", "vk=80"), 1);
    assert_eq!(rig.count_calls("try_register_hotkey", ""), 0);
    assert!(!rig.hotkey_armed(PAUSE_VK, HotkeyModifiers::CONTROL));

    // Recovery: valid chords re-arm after unbind/corrupt edits —
    // the slots are not wedged and valid keys are not swallowed.
    rig.clear_log();
    engine.set_settings(Settings::default());
    engine.register_playback_hotkeys();
    assert_eq!(rig.count_calls("try_register_hotkey", "vk=81"), 1);
    assert_eq!(rig.count_calls("try_register_hotkey", "vk=80"), 1);
    assert!(rig.hotkey_armed(ABORT_VK, HotkeyModifiers::CONTROL));
    assert!(rig.hotkey_armed(PAUSE_VK, HotkeyModifiers::CONTROL));

    // A corrupt edit on top of live chords leaves both armed and
    // tracked: the guarded unregister still releases them.
    rig.clear_log();
    let mut settings = Settings::default();
    settings.abort_play_key = -5;
    settings.pause_play_key = 256;
    engine.set_settings(settings);
    engine.register_playback_hotkeys();
    assert_eq!(
        rig.calls().len(),
        0,
        "unexpected host calls: {:?}",
        rig.calls()
    );
    assert!(rig.hotkey_armed(ABORT_VK, HotkeyModifiers::CONTROL));
    assert!(rig.hotkey_armed(PAUSE_VK, HotkeyModifiers::CONTROL));

    engine.unregister_playback_hotkeys();
    assert_eq!(rig.count_calls("unregister_hotkey", "vk=81"), 1);
    assert_eq!(rig.count_calls("unregister_hotkey", "vk=80"), 1);
    assert!(!rig.hotkey_armed(ABORT_VK, HotkeyModifiers::CONTROL));
    assert!(!rig.hotkey_armed(PAUSE_VK, HotkeyModifiers::CONTROL));
}
