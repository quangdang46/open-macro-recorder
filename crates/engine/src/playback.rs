//! Port of the specification — the playback state machine.
//!
//! ## Threading model
//!
//! The C# engine mutates fields shared between the UI thread and the worker
//! thread (`_currCmdNumber`, `_bPause`, `IsStopped`, …) with no locking
//! (`_bPause`/`IsStopped` are plain bools read cross-thread). The Rust port
//! keeps all shared state in [`Shared`]: atomics for flags/counters, an
//! `Arc` for the lock-free `PlatformHost`, `Mutex`es for the playback host,
//! the settings, the loaded command snapshot, the REPEAT stack and the
//! worker/poll `JoinHandle`s.
//!
//! `PlaybackHost` and `PlaybackEngine` therefore require `Send` (see
//! `host.rs`) so `Mutex<Box<dyn ..Host>>` / `Arc<dyn PlatformHost>` can be
//! shared with the worker. `PlatformHost` methods all take `&self`, so the
//! worker holds NO lock on the host across `process()`: a `DELAY` or
//! `WAIT FOR` sleep cannot starve the mouse-poll thread's
//! `get_cursor_pos`/`tick_count`/`last_injected_input_ms` reads (the specified
//! `Host` bag is a static delegate set with no locks either).
//!
//! `PlaybackHost::is_stopped()` seen by commands is wrapped in
//! [`PlaybackProxy`], which ORs the engine's own stop flag into the UI
//! host's answer — mirroring the specified wiring where `IPlaybackHost.IsStopped`
//! delegates to `_engine.IsStopped`, and making `Stop()` visible to
//! in-flight `pause_execution` sleeps even if a host doesn't delegate.
//!
//! ## Deviations from the specified
//!
//! - The command list is SNAPSHOT at `load_*` time (`Vec<SharedCommand>` +
//!   label map + imported-row flags), not the live collection. The
//!   `Arc<Mutex<dyn MacroCommand>>` slots still share command state with the
//!   UI, but insert/remove during playback is not observed (the specified would
//!   see it). This keeps `CommandContext` borrows simple and panic-safe.
//! - `Start()`/`Resume()` guard against spawning a second worker while one
//!   is alive; `Resume()` is a no-op unless actually paused. The C# would
//!   happily spawn duplicates if misused.
//! - `Stop()` performs its cleanup inline rather than inside
//!   `playback.run_on_ui_thread` — the host mutex already serialises access,
//!   and hotkey callbacks fire on the host's input thread where blocking on
//!   the UI thread would be wrong.
//! - The 300ms pre-screen-command delay and the error message use the same
//!   calls as the specified, but the error `show_message` is invoked directly on
//!   the locked playback host instead of being marshalled via
//!   `RunOnUiThread` (the host owns marshalling policy).
//! - "Reset all RepeatCommand counters" in `Start()` is a no-op here:
//!   `RepeatState` lives on `CommandContext::repeaters`, which the engine
//!   clears — this implementation moved loop state off the command objects.
//! - `pause_execution` slices its sleep into <=50ms chunks checking
//!   `is_stopped` twice per slice, while the specified `PauseExecution` sleeps
//!   the FULL remaining time in a single `MsgWaitForMultipleObjects`
//!   call (abort latency ~= the rest of the delay). This implementation's abort
//!   latency is therefore <=~50ms — a deliberate improvement already
//!   approximated by the verified C# port (see `command.rs`).
//!
//! `PlaybackHost` still sits behind `Mutex<Box<dyn ..>>` (its methods take
//! `&mut self`), but [`PlaybackProxy`] locks it per method call rather than
//! holding a guard across `process()`. `CommandContext` needs
//! `&dyn PlatformHost`, `&mut dyn PlaybackHost`, `&[SharedCommand]`,
//! `&HashMap` and `&Settings` simultaneously; settings are cloned per
//! command and the repeaters guard is held per command (only the worker
//! ever touches it).

use std::collections::HashMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicIsize, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::thread::{JoinHandle, ThreadId};
use std::time::Duration;

use crate::collection::MacroCommandsCollection;
use crate::command::{
    hotkey_string, pause_execution, CommandContext, CommandKind, RepeatState, SharedCommand,
    StructureIndex,
};
use crate::commands::flow::{skip_to_else_or_endif, skip_to_endif};
use crate::host::{PlatformHost, PlaybackHost};
use crate::primitives::{
    effective_hotkey_chord, hotkey_chords_collide, is_armable_hotkey_vk, HotkeyModifiers,
    KeyboardEventType, MouseEventCodes,
};
use crate::settings::Settings;

/// Cursor moves closer together than this are ignored by the pause-on-mouse
/// poller when they coincide with input the playback itself injected
/// (`PlatformHost::last_injected_input_ms`). There is no C# equivalent — the
/// specified low-level mouse hook saw physical moves only; polling sees our
/// own `set_cursor_pos` calls too, so a grace window is required.
const INJECTED_MOVE_GRACE_MS: i64 = 100;

/// Empty-loop spin guard: a `LABEL`/`GOTO` (or empty `REPEAT`) cycle with
/// no `DELAY` and no OS-touching command otherwise runs ~700k commands/s
/// and pins a core at 100% for as long as the macro plays — starving the
/// UI/stop path on few-core machines and flooding `ProgressChanged`
/// handlers. The specified loop marshals every progress update to the UI
/// thread, which throttles it implicitly; this guard is the explicit
/// equivalent. It only engages when [`SPIN_GUARD_COMMANDS`] commands
/// complete inside [`SPIN_GUARD_WINDOW`] — any macro whose commands touch
/// the OS (injection, capture, clipboard) is orders of magnitude slower
/// per command and never waits.
const SPIN_GUARD_COMMANDS: u32 = 1024;
const SPIN_GUARD_WINDOW: Duration = Duration::from_millis(16);

struct SpinGuard {
    window_start: std::time::Instant,
    count: u32,
}

impl SpinGuard {
    fn new() -> Self {
        Self {
            window_start: std::time::Instant::now(),
            count: 0,
        }
    }

    /// Call once per executed command (or empty-list playback pass).
    fn tick(&mut self) {
        self.count += 1;
        if self.count < SPIN_GUARD_COMMANDS {
            return;
        }
        self.count = 0;
        let elapsed = self.window_start.elapsed();
        if elapsed < SPIN_GUARD_WINDOW {
            std::thread::sleep(SPIN_GUARD_WINDOW - elapsed);
        }
        self.window_start = std::time::Instant::now();
    }
}

/// Events the playback engine emits — the Rust equivalent of the specified
/// `ProgressChanged` / `PlaybackIterationChanged` / `StatusChanged` /
/// `PlaybackFinished` events. The `PlaybackForm` UI bead consumes these.
#[derive(Debug, Clone)]
pub enum PlaybackEvent {
    /// `(current, total)` after each command — `ProgressChanged`.
    ProgressChanged { current: usize, total: usize },
    /// `(iteration about to run, NumberOfPlaybacks)` — C#
    /// `PlaybackIterationChanged`; mirrors `lblPlayCount`.
    IterationChanged {
        iteration: usize,
        total_playbacks: i32,
    },
    /// Playback bar status text — `StatusChanged`.
    StatusChanged(String),
    /// Playback ended (finished or aborted) — `PlaybackFinished`.
    /// `last_cmd_played` mirrors `PlaybackForm.lastCmdPlayed`.
    Finished { last_cmd_played: isize },
}

/// Reentrant mutex for `Shared::hotkey_ops`. A hotkey dispatch holds
/// it across its generation check AND the action it triggers, so a
/// teardown invalidation on another thread cannot slip between the
/// two (check-then-act: the press would restart a just-closed macro
/// or abort its successor). The action itself re-enters the same
/// lock — a pause restart re-registers the chords inside `start`,
/// an abort's `Finished` handlers unregister/re-register them — so
/// a plain `Mutex` would self-deadlock there.
struct ReentrantMutex {
    state: Mutex<(Option<ThreadId>, usize)>,
    released: Condvar,
}

struct ReentrantMutexGuard<'a> {
    mutex: &'a ReentrantMutex,
}

impl ReentrantMutex {
    fn new() -> Self {
        Self {
            state: Mutex::new((None, 0)),
            released: Condvar::new(),
        }
    }

    fn lock(&self) -> ReentrantMutexGuard<'_> {
        let me = std::thread::current().id();
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            match state.0 {
                None => {
                    *state = (Some(me), 1);
                    return ReentrantMutexGuard { mutex: self };
                }
                Some(owner) if owner == me => {
                    state.1 += 1;
                    return ReentrantMutexGuard { mutex: self };
                }
                Some(_) => {
                    state = self.released.wait(state).unwrap_or_else(|e| e.into_inner());
                }
            }
        }
    }
}

impl Drop for ReentrantMutexGuard<'_> {
    fn drop(&mut self) {
        let mut state = self.mutex.state.lock().unwrap_or_else(|e| e.into_inner());
        state.1 -= 1;
        if state.1 == 0 {
            state.0 = None;
            self.mutex.released.notify_all();
        }
    }
}

/// Command snapshot taken by `load_*` — see module docs for why playback
/// doesn't hold the live `MacroCommandsCollection`.
#[derive(Clone)]
struct LoadedCommands {
    commands: Vec<SharedCommand>,
    /// REPEAT/IF matching for `commands`, built once at load so
    /// structural commands do not rescan nested bodies per command
    /// (quadratic in nesting depth across a playback).
    structure: Arc<StructureIndex>,
    label_commands: HashMap<String, usize>,
    /// Per-row PLAY MACRO-imported flags, parallel to `commands`
    /// (see `MacroCommandsCollection::imported_rows`).
    imported_rows: Vec<bool>,
}

/// `PlaybackHost` proxy handed to commands via `CommandContext` — locks the
/// shared playback mutex for the duration of EACH method call, plus the specified
/// wiring where `IPlaybackHost.IsStopped` reports
/// `inner || engine stop flag` so `Stop()` is visible to in-flight
/// `pause_execution` sleeps even if the UI host doesn't delegate
/// `is_stopped` to the engine. `PlatformHost` needs no proxy: it is shared
/// as `Arc<dyn PlatformHost>` and every method takes `&self`.
struct PlaybackProxy<'a> {
    inner: &'a Mutex<Box<dyn PlaybackHost>>,
    engine_stopped: &'a AtomicBool,
    /// The platform host, so `pause_play_wait_for_user` can perform
    /// C#'s guarded `Hotkey.Unregister` itself — host-agnostic, so
    /// headless PlaybackHosts (compiled runner, `--play`) get the
    /// same unregister-on-wait behaviour as the UI host.
    platform: &'a dyn PlatformHost,
    /// The owning `Shared`, so `resume_play_wait_for_user` can re-arm the
    /// playback chords engine-side (`ResumePlayWaitForUser` calls
    /// `RegisterPlaybackHotkeys`) for hosts that don't do it themselves.
    shared: &'a Arc<Shared>,
}

impl PlaybackProxy<'_> {
    /// `PausePlayWaitForUser` bracket after the waiting claim:
    /// unregister the playback chords, stop pause-on-mouse, run
    /// the host callback and emit the waiting status.
    fn pause_play_wait_for_user_bracket(&mut self) {
        // `PlaybackForm.PausePlayWaitForUser` unregisters `_hkAbort`
        // then `_hkPause`, each guarded by its `Registered` flag, BEFORE
        // `WaitForUser(true)` — an unregistered (lost-race/empty) chord
        // must not touch the OS binding. These are the SAME chord slots
        // `register_playback_hotkeys`/`unregister_playback_hotkeys`
        // mutate under `hotkey_ops` — take it here too or a WAIT FOR
        // USER unregister can interleave with a rearm.
        {
            let _ops = self.shared.hotkey_ops.lock();
            // Invalidate the arming generations too: a pause/abort
            // press queued before the wait must not dispatch into
            // it (abort would stop the wait, pause would restart
            // after a later teardown).
            for (vk, mods) in self.shared.take_playback_chords() {
                self.platform.unregister_hotkey(vk, mods);
            }
        }
        // `PausePlayWaitForUser` also uninstalls the PauseOnMouse hook
        // unconditionally — doing it engine-side keeps headless/compiled
        // hosts (which never install a UI-side poller) from pausing
        // mid-wait on stray mouse moves.
        self.shared.stop_mouse_pause_polling();
        // The waiting shadow (C#'s disabled `tbtnPlayPause`) was
        // armed by the claim before this bracket, so `pause()`
        // already drops requests like clicks on the disabled
        // button (the runner strip's button stays clickable).
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pause_play_wait_for_user();
        // `PlaybackForm.PausePlayWaitForUser` sets
        // `StatusText = "Waiting for user..."` inside the same Invoke
        //. UI hosts set that text through their
        // `pause_play_wait_for_user` callback; headless hosts (compiled
        // runner strip, `--play`) have no such channel, so emit the
        // `StatusChanged` event engine-side — idempotent for the UI,
        // which applies the same literal.
        self.shared.emit(PlaybackEvent::StatusChanged(
            "Waiting for user...".to_string(),
        ));
    }
}

impl PlaybackHost for PlaybackProxy<'_> {
    fn is_stopped(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_stopped()
            || self.engine_stopped.load(Ordering::SeqCst)
    }
    fn is_paused(&self) -> bool {
        // Engine flag only: hosts pause THROUGH the engine (strip /
        // hotkey / pause-on-mouse all land in `Shared::pause`), and
        // the atomic read keeps WAIT poll slices lock-free. A host
        // that satisfies `PAUSE PLAYBACK` itself blocks inside its
        // callback, so no wait is running to observe a pause then.
        self.shared.is_paused.load(Ordering::SeqCst)
    }
    fn pause_playback(&mut self) {
        let handled = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pause_playback_handled();
        // UI/launcher hosts implement `pause_playback` as
        // `engine.pause()`; headless hosts (compiled runner, `--play`,
        // scheduler) leave it a no-op, so PAUSE PLAYBACK silently ran
        // straight through there — the runner strip never popped back
        // on pause either, since it polls `engine.is_paused()`. Pause
        // engine-side too, like `stop_playback` below, unless the host
        // already did (avoids a duplicate Paused status emit) or the
        // host satisfied the pause itself (`handled` — a terminal
        // `--play` host blocks until Enter, then playback continues;
        // parking paused after that would hang with no resume surface).
        if !handled && !self.shared.is_paused.load(Ordering::SeqCst) {
            self.shared.pause();
        }
    }
    fn resume_playback(&mut self) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .resume_playback();
        // Same headless gap as `pause_playback`: resume engine-side
        // when the host didn't (still paused after its callback).
        if self.shared.is_paused.load(Ordering::SeqCst) {
            Shared::resume(self.shared);
        }
    }
    fn stop_playback(&mut self) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .stop_playback();
        // `PlaybackForm.StopPlayback()` sets `IsStopped` — the flag the
        // worker loop and in-flight `pause_execution` sleeps observe.
        // `HeadlessHost::stop_playback` only invokes-and-discards
        // `is_stopped_func`, so without this BREAKPOINT/WAIT-FOR-USER-abort
        // are silent no-ops in every headless context (compiled runner,
        // `--play`, scheduler) where the specified behaviour extp_etl genuinely halts.
        // The worker exits at the next boundary and `finish()` runs the
        // same cleanup `stop()` does (idempotent).
        self.engine_stopped.store(true, Ordering::SeqCst);
    }
    fn pause_play_wait_for_user(&mut self) {
        // Unconditional claim for direct callers; the WAIT FOR USER
        // command goes through `try_pause_play_wait_for_user` so a
        // pause that landed first freezes it before arming.
        {
            let _gate = self
                .shared
                .pause_gate
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            self.shared.waiting_for_user.store(true, Ordering::SeqCst);
        }
        self.pause_play_wait_for_user_bracket();
    }
    fn try_pause_play_wait_for_user(&mut self) -> bool {
        // Claim atomically against `pause()` (same gate): if a
        // pause already landed, arm nothing and let the command
        // freeze + retry; once claimed, `pause()` drops requests
        // for the whole bracket + wait, including the chord
        // unregisters and mouse-poll stop below.
        {
            let _gate = self
                .shared
                .pause_gate
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if self.shared.is_paused.load(Ordering::SeqCst) {
                return false;
            }
            self.shared.waiting_for_user.store(true, Ordering::SeqCst);
        }
        self.pause_play_wait_for_user_bracket();
        true
    }
    fn resume_play_wait_for_user(&mut self) {
        // `WaitForUserCommand.ProcessCommand` tail order:
        //   unregister the wait chords -> `PauseExecution(100)` ->
        //   `ResumePlayWaitForUser` -> maybe `StopPlayback`.
        // The command can't reach `hotkey_ops` through `CommandContext`,
        // so it DEFERS its chord unregisters; drain them here —
        // serialized — BEFORE the 100 ms tail sleep. Previously they
        // were drained inside `resume_play_wait_for_user_hotkeys` AFTER
        // the sleep, leaving the abort chord live ~100 ms past the
        // C#'s unregister point: a press in that window set
        // `_abortMacroCompletely` and stopped playback where the
        // specified's chord was already dead.
        self.shared.drain_wait_user_unregisters();
        // `MacroCommand.PauseExecution(100)` — the no-host overload,
        // so NO stop check. It lives here (not in the command) so it
        // always runs after the serialized unregisters; only the
        // engine's `PlaybackProxy` wraps commands in production, so
        // non-proxy `PlaybackHost`s (unit-test mocks) simply skip the
        // tail sleep.
        pause_execution(100, 0, None);
        // A stop that landed while the wait was running (or inside
        // the tail sleep above) ends the run: the restore half of
        // the tail must not run for it. Re-arming the playback
        // chords after the abort leaves the pause chord live until
        // the `Finished` handlers run — a press in that window
        // restarts the macro the user just aborted (`pause_resume`
        // on a stopped engine starts it), and a registration
        // failure would queue its warning dialog after the abort.
        // The host resume callback and the "Playing..." status
        // below likewise flash a running state (re-showing a
        // hidden strip, re-enabling its pause button) for a run
        // that is already over. The wait's own chords already
        // drained above and the waiting shadow still clears below;
        // chord/status restore for the stopped strip belongs to
        // the `Finished` handlers, which re-register or clear
        // exactly as the strip's fate requires. The wait's own
        // abort chord is unaffected: it only sets flags, so this
        // tail still restores before the command dispatches
        // `stop_playback`, like the specified order.
        let stopped = self.shared.is_stopped.load(Ordering::SeqCst) || self.is_stopped();
        if !stopped {
            self.inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .resume_play_wait_for_user();
        }
        // The gate above is check-then-act: a stop can land inside
        // the host callback (the strip abort while a UI host
        // re-registers the chords there) or inside the engine re-arm
        // below. Re-check after the callback and again after the
        // re-arm, tearing down whatever the restore armed when a
        // stop slipped in — otherwise the pause chord stays live
        // over the aborted run until `Finished` is handled, the
        // exact resurrection the gate exists to prevent. A stop
        // landing after the final re-check is indistinguishable
        // from one landing on normally-armed chords: the
        // `Finished` handlers own the strip's fate from there. No
        // successor run can be hurt by the teardown — a restart
        // cannot begin while this worker is still in the tail
        // (the liveness guard vetoes it), so the chords torn down
        // here are always this run's.
        let mut stopped = stopped;
        if !stopped && (self.shared.is_stopped.load(Ordering::SeqCst) || self.is_stopped()) {
            stopped = true;
            self.shared.unregister_playback_chords();
        }
        // `ResumePlayWaitForUser` re-registers `_hkAbort`/`_hkPause`
        // after the wait. UI hosts do this via
        // `engine.register_playback_hotkeys()`; doing it engine-side too
        // keeps headless/UI-less hosts (compiled runner, `--play`,
        // scheduler) armed — idempotent, so the UI host's own re-arm is
        // a no-op. `resume_play_wait_for_user_hotkeys` also performs any
        // WAIT FOR USER chord unregisters the early drain didn't reach
        // inside the same `hotkey_ops` section as the re-arm. Same for
        // the PauseOnMouse poll `ResumePlayWaitForUser` restarts via
        // `RestartMousePausePolling`. Both stay gated on the stop
        // checks (the poll restart re-checks `is_stopped`
        // itself; the re-arm must not resurrect chords a strip
        // close already unregistered while the wait ran, and a modal
        // suspend holding the chords down gates the re-arm inside
        // `register_playback_hotkeys_locked`).
        if !stopped {
            self.shared.resume_play_wait_for_user_hotkeys();
            if self.shared.is_stopped.load(Ordering::SeqCst) || self.is_stopped() {
                stopped = true;
                self.shared.unregister_playback_chords();
            } else {
                Shared::restart_mouse_pause_polling(self.shared);
            }
        }
        // `tbtnPlayPause.Enabled = true` again — drop the wait
        // shadow BEFORE the status emit so a pause landing between the
        // two is honored like a click on the re-enabled button. The
        // shadow clears even on the stopped path: `finish()` also
        // clears it, but a restart queued from a `Finished` handler
        // must not inherit a stale waiting flag either way.
        self.shared.waiting_for_user.store(false, Ordering::SeqCst);
        // `PlaybackForm.ResumePlayWaitForUser` restores
        // `StatusText = _playStatus` in the same Invoke
        //. Same engine-side emit rationale as
        // `pause_play_wait_for_user` — the compiled-runner strip only
        // sees `PlaybackEvent`s. Re-check the stop here: one landing
        // inside the host callback above must not flash "Playing..."
        // over the abort either.
        if !stopped && !self.shared.is_stopped.load(Ordering::SeqCst) && !self.is_stopped() {
            let status = self.shared.play_status();
            self.shared.emit(PlaybackEvent::StatusChanged(status));
        }
    }
    fn register_wait_user_chords(
        &mut self,
        _platform: &dyn PlatformHost,
        resume: Option<(i32, HotkeyModifiers)>,
        abort: Option<(i32, HotkeyModifiers)>,
        return_flow: &Arc<AtomicBool>,
        abort_macro: &Arc<AtomicBool>,
    ) -> (bool, bool) {
        // A host owning other hotkeys on the resume chord
        // yields them before the wait registers, so a shared
        // chord arms for the wait instead of failing as a
        // duplicate and skipping it. No engine lock is held
        // here; the host restores its chords from the resume
        // tail, after the wait chords drain.
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .suspend_hotkeys_for_wait_user(resume);
        // Tracked engine-side (on the shared host, which is the
        // command's platform host in production) so the modal
        // suspend can drop/park and later re-arm the pair — see
        // `Shared::register_wait_user_chords`.
        self.shared
            .register_wait_user_chords(resume, abort, return_flow, abort_macro)
    }
    fn watch_wait_user_input(
        &mut self,
        platform: &dyn PlatformHost,
        return_flow: &Arc<AtomicBool>,
    ) -> Option<Box<dyn crate::host::InputWatch>> {
        // Gate on the modal suspend: input typed/clicked into a
        // dialog that suspended every chord must not end the
        // wait. The watch stays installed; the gate lifts with
        // the last resume.
        let shared = Arc::clone(self.shared);
        let flag = Arc::clone(return_flow);
        platform.watch_any_input(Box::new(move || {
            if shared.playback_hotkey_suspend.load(Ordering::SeqCst) == 0 {
                flag.store(true, Ordering::SeqCst);
            }
        }))
    }
    fn show_message(&self, text: &str) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .show_message(text);
    }
    fn show_message_blocking(&self, text: &str) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .show_message_blocking(text);
    }
    fn show_message_captioned(&self, text: &str, caption: &str) {
        // Forward like `show_message`/`show_message_blocking` — without
        // this the trait default drops `caption` and UI hosts' titled
        // `ShowMessageTitled` path (e.g. RUN CSHARP's "Macro Recorder"
        // caption) is dead code through the engine.
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .show_message_captioned(text, caption);
    }
    fn confirm_yes_no(&self, text: &str) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .confirm_yes_no(text)
    }
    fn prompt_string(&self, text: &str, multiline: bool) -> String {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .prompt_string(text, multiline)
    }
    fn prompt_int(&self, text: &str, default_value: i32) -> i32 {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .prompt_int(text, default_value)
    }
    fn run_on_ui_thread(&self, action: Box<dyn FnOnce() + Send>) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .run_on_ui_thread(action);
    }
    fn note_injected_key(&mut self, vk: i32, event: KeyboardEventType) {
        self.shared
            .held_input
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .note_key(vk, event);
    }
    fn note_chord_key(&mut self, vk: i32, event: KeyboardEventType) {
        self.shared
            .held_input
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .note_chord_key(vk, event);
    }
    fn held_injected_keys(&self) -> Vec<i32> {
        self.shared
            .held_input
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .held_keys()
    }
    fn macro_held_injected_keys(&self) -> Vec<i32> {
        self.shared
            .held_input
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .macro_held_keys()
    }
    fn note_injected_mouse_button(&mut self, code: MouseEventCodes) {
        self.shared
            .held_input
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .note_button(code);
    }
}

/// One input the macro pressed and has not released yet.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Held {
    Key(i32),
    /// The paste chord's own modifier/'V', tracked for the stop
    /// cleanup like `Key` but not macro-held state: a chord key
    /// whose release failed stays registered here, and the next
    /// paste must press/release it as its own instead of reading
    /// it back as a key the macro is holding.
    ChordKey(i32),
    Button(MouseEventCodes),
}

/// Keys/mouse buttons the running macro injected a Down for without a
/// matching Up yet, in press order. `StopPlayback` only ever released
/// LCONTROL/RSHIFT/LMENU, so aborting (or finishing) between a recorded
/// KeyDown/ButtonDown and its Up — mid-drag, mid key-hold, RCONTROL/
/// RMENU/Win chords — left the input physically stuck. The engine
/// tracks exactly what it injected and releases the remainder on
/// stop/finish; balanced macros inject nothing extra. Pause does NOT
/// release: resume continues the same drag/chord.
#[derive(Default)]
struct HeldInput {
    held: Vec<Held>,
}

impl HeldInput {
    fn press(&mut self, item: Held) {
        self.held.retain(|h| *h != item);
        self.held.push(item);
    }
    fn release(&mut self, item: Held) {
        self.held.retain(|h| *h != item);
    }
    /// Track `item` as held without disturbing the press order of
    /// an entry already present (unlike `press`, which re-orders).
    fn ensure(&mut self, item: Held) {
        if !self.held.contains(&item) {
            self.held.push(item);
        }
    }
    fn note_key(&mut self, vk: i32, event: KeyboardEventType) {
        match event {
            KeyboardEventType::KeyDown => self.press(Held::Key(vk)),
            KeyboardEventType::KeyUp => self.release(Held::Key(vk)),
            // KeyPress is injected as down+up by the command itself.
            KeyboardEventType::KeyPress => {}
        }
    }
    fn note_chord_key(&mut self, vk: i32, event: KeyboardEventType) {
        match event {
            KeyboardEventType::KeyDown => self.press(Held::ChordKey(vk)),
            KeyboardEventType::KeyUp => self.release(Held::ChordKey(vk)),
            KeyboardEventType::KeyPress => {}
        }
    }
    fn note_button(&mut self, code: MouseEventCodes) {
        match code {
            MouseEventCodes::LeftButtonDown
            | MouseEventCodes::RightButtonDown
            | MouseEventCodes::MiddleButtonDown => self.press(Held::Button(code)),
            MouseEventCodes::LeftButtonUp => {
                self.release(Held::Button(MouseEventCodes::LeftButtonDown))
            }
            MouseEventCodes::RightButtonUp => {
                self.release(Held::Button(MouseEventCodes::RightButtonDown))
            }
            MouseEventCodes::MiddleButtonUp => {
                self.release(Held::Button(MouseEventCodes::MiddleButtonDown))
            }
            _ => {}
        }
    }
    /// Keys currently held, in press order (buttons excluded).
    fn held_keys(&self) -> Vec<i32> {
        self.held
            .iter()
            .filter_map(|h| match h {
                Held::Key(vk) | Held::ChordKey(vk) => Some(*vk),
                Held::Button(_) => None,
            })
            .collect()
    }
    /// Keys the macro itself holds, in press order: chord keys
    /// are the paste sequence's own, not macro state.
    fn macro_held_keys(&self) -> Vec<i32> {
        self.held
            .iter()
            .filter_map(|h| match h {
                Held::Key(vk) => Some(*vk),
                Held::ChordKey(_) | Held::Button(_) => None,
            })
            .collect()
    }
    /// Drain in reverse press order (LIFO), like unwinding a chord.
    fn take_all(&mut self) -> Vec<Held> {
        let mut held = std::mem::take(&mut self.held);
        held.reverse();
        held
    }
    /// Put back entries whose release injection faulted, ahead of
    /// anything noted since (they were pressed first), skipping any
    /// the worker re-pressed meanwhile. `failed` is in release
    /// (reverse press) order.
    fn restore_failed(&mut self, failed: &[Held]) {
        let mut restored: Vec<Held> = failed
            .iter()
            .rev()
            .copied()
            .filter(|h| !self.held.contains(h))
            .collect();
        restored.append(&mut self.held);
        self.held = restored;
    }
    fn is_empty(&self) -> bool {
        self.held.is_empty()
    }
}

/// WAIT FOR USER's own chords while a wait is claimed — see
/// [`Shared::wait_user_chords`]. Each chord carries whether it is
/// currently OS-registered (`false` while parked under a modal
/// suspend, or after a failed registration/re-arm).
struct WaitUserChords {
    resume: Option<(i32, HotkeyModifiers, bool)>,
    abort: Option<(i32, HotkeyModifiers, bool)>,
    return_flow: Arc<AtomicBool>,
    abort_macro: Arc<AtomicBool>,
    gen: u64,
}

/// All state shared between the `PlaybackEngine` handle (UI thread), the
/// worker thread and the hotkey/mouse-poll threads.
struct Shared {
    /// Shared, lock-free host access — every `PlatformHost` method takes
    /// `&self` (interior mutability inside the impl), so the worker and the
    /// mouse-poll thread can call it concurrently like the specified static bag.
    host: Arc<dyn PlatformHost>,
    playback: Mutex<Box<dyn PlaybackHost>>,
    /// Inputs the macro currently holds down (see [`HeldInput`]).
    held_input: Mutex<HeldInput>,
    /// Keeps this engine's interrupt cleanup registered (see
    /// `interrupt`): SIGINT/SIGTERM/SIGHUP or a Windows console
    /// Ctrl+C/close releases held input + the input block instead
    /// of leaving them stuck on platforms whose injected-input
    /// state survives the process. Set once in `build`.
    interrupt_cleanup: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    settings: Mutex<Settings>,
    /// Command snapshot of the CURRENT run — what the worker and
    /// `finish()` read. Only `start_inner` replaces it (promoting
    /// `pending_loaded`), so loading the next macro can never
    /// disturb a live or paused run.
    loaded: Mutex<Option<LoadedCommands>>,
    /// Snapshot recorded by the latest `load_*` call, promoted to
    /// `loaded` by the next `start_inner` that actually begins a
    /// run. Loading used to swap `loaded` and clear the repeater
    /// stack immediately: with a worker paused inside a DELAY the
    /// clear blocked forever (the worker holds the repeaters lock
    /// for the whole `process()` call and the delay freezes while
    /// paused, so the loading thread never returned and resume
    /// was never reached), and with a worker paused at a boundary
    /// it wiped the live REPEAT counters and left `curr` pointing
    /// into the new list, so resume truncated the loop or
    /// silently finished without running the new macro.
    pending_loaded: Mutex<Option<LoadedCommands>>,

    is_stopped: AtomicBool,
    is_paused: AtomicBool,
    /// The `PlaybackEngine` handle was dropped. A paused/stopped/
    /// finished run is cleaned up by the drop itself (held input
    /// released); a running worker keeps going and its finish
    /// cleanup releases as usual. Either way a later `pause()`
    /// (a hotkey callback holding only `Weak<Shared>`) must not
    /// park the abandoned run with input still held and nobody
    /// left to resume or stop it — `pause` drops the request
    /// while this is set. Cleared by the next `start`/`resume`
    /// that actually begins a run.
    abandoned: AtomicBool,
    /// `true` while a WAIT FOR USER command holds the playback thread —
    /// the engine-side shadow of `tbtnPlayPause.Enabled = false`
    ///. Pause
    /// requests in this window are dropped like clicks on the disabled
    /// button; the strip still shows "Waiting for user..." via the
    /// `StatusChanged` event emitted alongside.
    waiting_for_user: AtomicBool,
    /// Serializes `pause()`'s waiting-check + `is_paused` set
    /// against the WAIT FOR USER claim (`waiting_for_user` set
    /// after an `is_paused` check). Without it a pause landing
    /// between the command's entry freeze check and the waiting
    /// flag going up set `is_paused` underneath the armed wait —
    /// the timeout ran behind the "Paused" status and the resume
    /// click was consumed as the any-input signal. Held only for
    /// the flag transitions, never across host calls or emits.
    pause_gate: Mutex<()>,
    finished: AtomicBool,
    /// Thread currently delivering `Finished` inside `finish_tail`,
    /// if any. A `start()` issued from a Finished handler (the
    /// launcher drains queued ghost replays there) cannot run
    /// inline: the worker is still alive-not-done, so the liveness
    /// guard would veto it and the replay would be silently
    /// dropped; and running it inline would deliver the new run's
    /// `StatusChanged` to later handlers BEFORE this `Finished`.
    /// Such starts are queued in `pending_restart` and executed by
    /// `finish_tail` right after the emit completes.
    finished_emit_thread: Mutex<Option<std::thread::ThreadId>>,
    /// Restart queued by a Finished handler — see above.
    pending_restart: AtomicBool,
    /// `true` once `start()` has spawned a worker — gates `stop()` so a
    /// stop on a never-played engine can't emit a spurious `Finished`
    /// (cross-platform design guards on `Commands != null`; C# has no worker at all).
    has_started: AtomicBool,
    curr_cmd_number: AtomicUsize,
    count_playbacks: AtomicI64,
    /// The 300 ms pause before the FIRST screen command of a playback
    /// has been paid. Lives here (not worker-local) so pause/resume —
    /// which spawns a fresh worker for the same playback — does not
    /// pay it again before the next screen command. Reset by
    /// `start_inner` alongside the counters.
    first_screen_pause_done: AtomicBool,
    /// The `StopPlayback` input/cursor cleanup already ran for this
    /// run. `stop()` runs it immediately (abort must release the
    /// block/modifiers/held input NOW, not at the worker's next
    /// boundary) and `finish_tail()` runs it again when the worker
    /// finally exits — the second pass must not restore the cursor
    /// again (the user has taken control back during a long
    /// in-flight command), re-release the fixed modifiers (they may
    /// be physically held by then) or re-release the input block
    /// (another engine may have taken it). Only the held-input
    /// drain repeats, for inputs the in-flight command injected
    /// after the first pass — plus any fixed modifier whose first
    /// release reported failure and was retained in the registry
    /// for exactly that retry (see `release_fixed_modifier`).
    /// Reset by `start_inner` per run.
    input_cleanup_done: AtomicBool,
    /// A `block_input(true)` this engine requested was confirmed
    /// (or faulted mid-call, so it may have taken effect) and no
    /// `block_input(false)` has confirmed the release since.
    /// While set, a failed/panicking unblock is retained and
    /// retried by the next cleanup pass (finish tail, repeated
    /// stop, restart, interrupt, engine drop) instead of being
    /// forgotten with physical input possibly still blocked —
    /// the input-block analogue of a held-input registry entry
    /// whose checked release failed. Deliberately NOT reset by
    /// `start_inner`: a pending release survives into the next
    /// run, whose start retries it before injecting. Only a
    /// confirmed unblock clears it, so hosts that can never
    /// block (their `block_input(true)` already warned) never
    /// set it and their unconditional cleanup unblocks stay
    /// silent no-ops.
    input_block_held: AtomicBool,
    last_cmd_played: AtomicIsize,
    dont_restore_mouse_position: AtomicBool,

    orig_mouse_pos: Mutex<Option<(i32, i32)>>,
    /// `true` for the compiled-exe (`extp.etl` template) playback path —
    /// see [`crate::command::CommandContext::compiled_runner`].
    compiled_runner: AtomicBool,
    /// Invalidate the playback chords in `finish_tail`, BEFORE the
    /// `Finished` emit, instead of leaving them armed across the
    /// finish. Set by hosts whose strip fate is decided by the
    /// Finished handler (recorder, launcher, headless): a pause
    /// press accepted during the run but dispatching after the
    /// finish — before the handler could unregister (autoclose /
    /// launcher dispose) or re-register (stopped strip stays
    /// open) — must not restart the completed macro or abort a
    /// successor. The handler re-arms the chords when the strip
    /// stays open, so a fresh press keeps the Play-again restart;
    /// only the queued press from the finished run is dropped.
    invalidate_chords_on_finish: AtomicBool,
    /// Whether `host.time_begin_period(2)` is currently held for this
    /// engine. C# pairs `TimeBeginPeriod` in the `PlaybackForm` ctor
    /// with `TimeEndPeriod` only in `PlaybackForm_FormClosing`, so the
    /// 2 ms resolution stays up while the strip is open — including
    /// across a hotkey restart — and `finish()` (`StopPlayback`)
    /// must NOT end it. The UI strip-close path ends it via
    /// `unregister_playback_hotkeys`; `finish_tail` ends it only for
    /// the compiled runner, which has no strip close. The flag keeps
    /// begin/end paired 1:1 (Win32 refcounts, but the restart path
    /// and the host log need the balance exact) and makes the end
    /// idempotent across the several strip-close call sites.
    timer_resolution_held: AtomicBool,
    /// Whether this run holds the host keep-awake request (no idle
    /// sleep / display blank / screensaver lock mid-macro). Unlike
    /// the timer resolution this is per-RUN, not per-strip: acquired
    /// in `start_inner`, released in `finish_tail` BEFORE the
    /// `Finished` emit so a restart queued by a Finished handler
    /// re-acquires instead of the old tail releasing under the new
    /// run. Held across pause — a paused run resumed by hotkey must
    /// not inject into a lock screen either. The flag keeps
    /// acquire/release paired 1:1 across the several finish paths.
    keep_awake_held: AtomicBool,
    /// `PlayList.RepeatersStack` — lives here (not worker-local) so a
    /// pause/resume keeps the active REPEAT loops, like the specified.
    repeaters: Mutex<Vec<RepeatState>>,

    /// Chords the playback hotkeys actually registered with — the
    /// `Hotkey.Registered` flags. `WAIT FOR USER` unregisters only
    /// armed chords (`PausePlayWaitForUser` guards each
    /// `Unregister()` on `.Registered`); a chord that lost the
    /// registration race must not unregister another owner's binding.
    playback_abort_chord: Mutex<Option<(i32, HotkeyModifiers)>>,
    playback_pause_chord: Mutex<Option<(i32, HotkeyModifiers)>>,
    /// Arming generation per playback chord, bumped whenever the
    /// chord is invalidated (strip teardown, modal suspend, WAIT
    /// FOR USER bracket, settings rebind, conflict drop). A press
    /// the backend accepted while armed can dispatch only after
    /// that teardown (queued `WM_HOTKEY`, in-flight portal signal)
    /// — the callback captures its generation and drops the press
    /// when it no longer matches, instead of restarting a closed
    /// strip's macro or aborting the next session that re-armed
    /// the same chord. Chords left armed across a finish (stopped
    /// strip Play-again) keep their generation, so that restart
    /// still works.
    playback_abort_gen: AtomicU64,
    playback_pause_gen: AtomicU64,
    /// Serializes the whole rearm/unregister sequence across the two
    /// chord slots — without it `unregister_playback_hotkeys` (WAIT FOR
    /// USER) can interleave between a chord's read→unregister→register
    /// steps and orphan a fresh registration the slot no longer tracks.
    hotkey_ops: ReentrantMutex,
    /// Modal-dialog suspend DEPTH for the playback chords — the UI's
    /// modal suspend (Settings / edit dialog) drops every OS chord,
    /// playback abort/pause included, and owns the slots until the
    /// last modal closes. While depth > 0
    /// [`Shared::register_playback_hotkeys_locked`] refuses to arm,
    /// so no re-arm site (WAIT FOR USER resume tail, playback start,
    /// stopped-strip `Finished` handler) can resurrect the chords
    /// under a modal — a press there would pause/abort/restart from
    /// behind the dialog and steal the chord it is capturing. The
    /// suspend increments BEFORE taking `hotkey_ops` to unregister,
    /// and the register check runs inside `hotkey_ops`, so the two
    /// serialize: either the register arms first and the suspend's
    /// unregister drops it, or the suspend's increment lands first
    /// and the register refuses. Depth-counted for nested modals;
    /// the UI mirrors its own modal depth into this counter.
    playback_hotkey_suspend: AtomicU64,
    /// WAIT FOR USER's own chords (resume + abort) while a wait is
    /// claimed — tracked here, not just in the worker's deferred
    /// unregister list, so the modal suspend above can drop them
    /// with every other OS chord and the last resume can re-arm
    /// them for the still-live wait. `None` outside a wait (the
    /// resume tail / panic recovery drains and clears it).
    wait_user_chords: Mutex<Option<WaitUserChords>>,
    /// Arming generation for [`Shared::wait_user_chords`], bumped
    /// on every arm/park/drop so a press queued before a modal
    /// suspend cannot dispatch onto the resume's re-arm.
    wait_user_gen: AtomicU64,
    /// Serializes `Shared::start`'s run-state reset section (worker_gen
    /// bump + `is_stopped`/`finished`/`is_paused` stores) against the
    /// pause-teardown worker epilogue's `finish_if_current_gen` claim —
    /// without it a stale worker can load `is_stopped==true` before the
    /// reset and `finished==false` after it, then run `finish()` over
    /// the successor's fresh run.
    lifecycle: Mutex<()>,
    /// `true` from `spawn_worker_claimed`'s spawn attempt until the
    /// `JoinHandle` is stored (or the spawn fails). `worker_alive()`
    /// reports it so `stop()` in the spawn→store gap can't mistake the
    /// just-spawned worker for dead and run `finish()` under it.
    worker_spawning: AtomicBool,

    worker: Mutex<Option<JoinHandle<()>>>,
    /// Current spawn generation for the worker — bumped by `start()`
    /// (inside the `lifecycle` reset section, BEFORE the flag resets) and
    /// by `resume()` before `spawn_worker_claimed`. Pairs with
    /// `worker_completed` to derive the done flag atomically (see
    /// `worker_done()`).
    worker_gen: AtomicU64,
    /// Highest worker generation known complete, published via
    /// `fetch_max` in `mark_worker_done`. A separate done bool +
    /// generation check-then-store leaves a preemption window where a
    /// stale worker's late store flips done over a live successor;
    /// `fetch_max` can only ever raise this to the publisher's OWN
    /// (older-or-equal) generation, so it can't clobber a successor.
    worker_completed: AtomicU64,
    /// Claimed for the duration of `start()`/`resume()`'s whole
    /// flag-mutation→spawn sequence so a `start()` racing
    /// a `resume()` (or two `start()`s on different threads) can't both
    /// pass the liveness guard and spawn two workers — C# serializes
    /// this on the UI thread; this implementation needs the claim.
    starting: AtomicBool,
    mouse_poll_stop: AtomicBool,
    /// Bumped on every `spawn_mouse_poll`; a poll thread exits when its
    /// captured generation goes stale, so a stop→restart inside one
    /// 15 ms tick can't leave two poll threads feeding
    /// `notify_mouse_move` (which would double-count moves and trip
    /// pause-on-mouse ~2× too easily — the specified reinstalls ONE hook).
    mouse_poll_gen: AtomicU64,
    /// Live `watch_mouse_moves` hook watch for the current
    /// pause-on-mouse generation, when the host provides one (Windows
    /// LL hook). `None` while the cursor-poll fallback runs. Dropped
    /// on stop/finish/wait-for-user so the hook slot frees for the
    /// recorder / WAIT FOR USER watch (C# uninstalls its mouse hook
    /// at the same points).
    mouse_move_watch: Mutex<Option<Box<dyn crate::host::InputWatch>>>,

    // Pause-on-mouse counters (`_tmpMouseMoveCounter`/`_timeOfLastMove`).
    mouse_move_counter: AtomicI64,
    time_of_last_move: AtomicI64,

    event_handlers: Mutex<Vec<PlaybackEventHandler>>,

    /// Weak self-reference installed by `PlaybackEngine::new` so hotkey
    /// callbacks (which only receive `Weak<Shared>`) can reach `start` /
    /// `resume` / `pause_resume`, which need `Arc<Shared>` to spawn threads.
    me: Mutex<Weak<Shared>>,
}

impl Shared {
    // Poison-tolerant locks: a panicking command must not wedge the engine.
    fn playback_lock(&self) -> MutexGuard<'_, Box<dyn PlaybackHost>> {
        self.playback.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn settings_lock(&self) -> MutexGuard<'_, Settings> {
        self.settings.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn loaded_lock(&self) -> MutexGuard<'_, Option<LoadedCommands>> {
        self.loaded.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn repeaters_lock(&self) -> MutexGuard<'_, Vec<RepeatState>> {
        self.repeaters.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn worker_lock(&self) -> MutexGuard<'_, Option<JoinHandle<()>>> {
        self.worker.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn emit(&self, event: PlaybackEvent) {
        let handlers = self
            .event_handlers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        for handler in handlers {
            // A panicking subscriber must not unwind through `emit`
            // callers — `finish()` runs inside the worker's outer
            // `catch_unwind` cleanup path where a second panic would
            // abort the `Finished` emission (and, on the compiled
            // runner, skip the `time_end_period` at its tail).
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                handler(event.clone());
            }));
        }
    }

    /// Cleanup-path host calls (`stop`/`finish`) must each be contained:
    /// `finished`/`is_stopped` are already swapped when they run, so a
    /// panic in `set_cursor_pos` would skip `block_input(false)` —
    /// leaving the user's input blocked forever — and could never be
    /// retried. C# WinAPI calls fail silently instead of throwing.
    fn quiet<F: FnOnce()>(&self, f: F) {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
    }

    /// Release every key/button the macro still holds (see
    /// [`HeldInput`]), in reverse press order. Idempotent — `stop()`
    /// and `finish_tail()` both call it; whichever runs second finds
    /// an empty registry unless the worker injected more in between.
    /// Callers must release the input block first, like the fixed
    /// modifier KeyUps, so the releases are not swallowed by it.
    fn release_held_input(&self) {
        let held = self
            .held_input
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take_all();
        // A release injection that faults (host panic) or reports
        // failure through the checked variant (the backend knows
        // the event never landed) must not lose the entry: the
        // input may still be physically held, and draining it here
        // would leave nothing for the next cleanup pass (finish
        // tail, restart, interrupt, engine drop) to retry — the
        // same reason a panicking macro KeyUp stays registered.
        // Failed entries go back into the registry; the rest still
        // release.
        let mut failed: Vec<Held> = Vec::new();
        for item in held {
            let released = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match item {
                Held::Key(vk) | Held::ChordKey(vk) => {
                    self.host.send_key_checked(vk, KeyboardEventType::KeyUp)
                }
                Held::Button(down) => {
                    let up = match down {
                        MouseEventCodes::LeftButtonDown => MouseEventCodes::LeftButtonUp,
                        MouseEventCodes::RightButtonDown => MouseEventCodes::RightButtonUp,
                        _ => MouseEventCodes::MiddleButtonUp,
                    };
                    self.host.send_mouse_button_checked(up, 0)
                }
            }));
            if !matches!(released, Ok(true)) {
                failed.push(item);
            }
        }
        if !failed.is_empty() {
            self.held_input
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .restore_failed(&failed);
        }
    }

    /// One fixed-modifier KeyUp of the `StopPlayback` cleanup.
    /// These releases are unconditional (the modifier may be stuck
    /// without a registry entry — pressed before this run, or by a
    /// path that never noted it) and single-shot per run, so a
    /// release that faults or reports failure through the checked
    /// variant must not simply be forgotten: the modifier may
    /// still be physically down and no later pass would retry it
    /// (the second cleanup pass deliberately does not re-release
    /// the fixed modifiers). Retain it in the held registry
    /// instead — the drain right after this in the same cleanup
    /// retries it at once, and if that fails too the entry stays
    /// for the finish/restart/interrupt/drop passes, exactly like
    /// a macro-held key. A successful release changes nothing:
    /// no entry is added, and an existing entry still drains as
    /// before.
    fn release_fixed_modifier(&self, vk: i32) {
        let released = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.host.send_key_checked(vk, KeyboardEventType::KeyUp)
        }));
        if !matches!(released, Ok(true)) {
            self.held_input
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .ensure(Held::Key(vk));
        }
    }

    /// Shared `StopPlayback` cleanup for `stop()` and `finish_tail()`:
    /// release the input block, the fixed modifiers and anything else
    /// the macro still holds, THEN restore the pre-playback cursor
    /// position. The cursor restore must come last: restoring it
    /// while a mouse button is still held (stop/finish mid-drag)
    /// warps the drag to the restore point, so the button release
    /// drops/selects there instead of where the drag actually is.
    ///
    /// Single-shot per run (see `input_cleanup_done`): whichever of
    /// stop/finish/interrupt lands first does the full pass; later
    /// passes only drain held input injected after it.
    fn cleanup_input_and_cursor(&self) {
        if self.input_cleanup_done.swap(true, Ordering::SeqCst) {
            // Second pass: the fixed modifiers / cursor restore
            // stay single-shot, but a first-pass unblock that
            // failed is retried here (before the held drain, like
            // the first pass) — forgetting it would leave
            // physical input blocked with nothing left to retry.
            self.retry_input_block_release();
            self.release_held_input();
            return;
        }
        let dont_restore = self
            .settings_lock()
            .dont_restore_mouse_position_after_playback
            || self.dont_restore_mouse_position.load(Ordering::SeqCst);
        let orig = *self
            .orig_mouse_pos
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // BlockInput(false) BEFORE the KeyUps/button releases — the
        // releases must not be swallowed by the block itself.
        // Unconditional — also clears a stale block — but checked:
        // a failed/panicking release of a block this engine holds
        // is retained for the retry passes (see
        // `input_block_held`), not discarded.
        self.release_input_block();
        // Release any stuck modifiers. Shift is released as VK_RSHIFT
        // (0xA1), not VK_LSHIFT (0xA0): `KeyboardCommand` remaps
        // 16/160 to 161 before injecting, so 161 is the key actually
        // held on every platform (Linux/macOS map 160/161 to distinct
        // physical keys; releasing 160 left RSHIFT stuck there).
        self.release_fixed_modifier(0xA2); // LCONTROL
        self.release_fixed_modifier(0xA1); // RSHIFT (see above)
        self.release_fixed_modifier(0xA4); // LMENU
        // Anything else the macro still holds (RCONTROL, ordinary
        // keys, a mid-drag mouse button) — see `HeldInput`.
        self.release_held_input();
        if let Some((x, y)) = orig {
            if !dont_restore {
                self.quiet(|| self.host.set_cursor_pos(x, y));
            }
        }
    }

    /// Interrupt path (SIGINT/SIGTERM/SIGHUP, console Ctrl+C/close):
    /// the process is about to exit without destructors, so do the
    /// input half of `StopPlayback` now — stop flag first so the
    /// worker injects nothing more, then release the input block,
    /// fixed modifiers and anything else held. No-op when nothing
    /// is playing: an idle GUI killed from its terminal must not
    /// inject modifier KeyUps for keys the user is physically
    /// holding. Pause still cleans up (a mid-drag pause holds the
    /// button down).
    fn interrupt_cleanup(&self) {
        if (self.finished.load(Ordering::SeqCst)
            || !self.has_started.load(Ordering::SeqCst))
            && self
                .held_input
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty()
            && !self.input_block_held.load(Ordering::SeqCst)
        {
            // Idle/finished with nothing held: inject nothing. A
            // finished run whose cleanup release faulted still has
            // registry entries (or a pending input-block release)
            // — fall through so the signal path retries them
            // before the process exits. The same applies to a
            // first start that faulted before `has_started`: its
            // finish cleanup may have retained a failed release
            // (or a pending input-block release), and this path
            // is the last retry before exit, exactly like the
            // never-played arm of `stop()`.
            return;
        }
        self.is_stopped.store(true, Ordering::SeqCst);
        self.is_paused.store(false, Ordering::SeqCst);
        self.cleanup_input_and_cursor();
        self.release_keep_awake();
    }

    fn number_of_playbacks(&self) -> i32 {
        self.settings_lock().number_of_playbacks
    }

    fn block_input_enabled(&self) -> bool {
        self.settings_lock().block_input_on_playback
    }

    /// One checked `block_input(false)`, unconditional like the
    /// specified call sites (it also clears a stale block). The
    /// result used to be discarded everywhere, so a release the
    /// host refused — a Windows `BlockInput(FALSE)` that fails,
    /// a Linux grab thread that does not ungrab in time, a
    /// backend panic — left physical input blocked while every
    /// later pass believed it released. Now a confirmed release
    /// clears `input_block_held`; a failed/panicking one keeps
    /// it set (the retry passes re-attempt) and queues one
    /// backend warning so the user knows input may still be
    /// blocked instead of finding a dead keyboard/mouse with no
    /// explanation. A failure with nothing held by this engine
    /// stays silent: it can only be a stale block this engine
    /// did not take (or a host whose block attempt already
    /// warned at start/resume), and warning on every cleanup
    /// for a block that is not ours would be spurious.
    /// Panic-contained: cleanup callers must still
    /// release modifiers/held input after this.
    fn release_input_block(&self) {
        let released = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.host.block_input(false)
        }));
        if matches!(released, Ok(true)) {
            self.input_block_held.store(false, Ordering::SeqCst);
            // The release landed: a later failed release warns
            // again instead of staying latched for the host's
            // lifetime. Consecutive failures still warn once
            // (no success intervenes), and the gate's dialog
            // caps are not refunded.
            self.quiet(|| {
                self.host
                    .forget_backend_warning_key("block-input-release-failed");
            });
        } else if self.input_block_held.load(Ordering::SeqCst) {
            self.quiet(|| {
                self.host.queue_backend_warning(
                    "block-input-release-failed",
                    "Could not release the keyboard/mouse input block — \
                     physical input may still be blocked; the release \
                     will be retried (on Windows, Ctrl+Alt+Del also \
                     releases it)"
                        .to_string(),
                );
            });
        }
    }

    /// Retry a retained input-block release (see
    /// `input_block_held`); a no-op — no host call at all — when
    /// this engine holds no confirmed block, so the single-shot
    /// cleanup guarantees and other engines sharing the host are
    /// unaffected on the normal path.
    fn retry_input_block_release(&self) {
        if self.input_block_held.load(Ordering::SeqCst) {
            self.release_input_block();
        }
    }

    /// Apply the `BlockInputOnPlayback` setting at start/resume,
    /// preserving the unconditional call (a `false` actively
    /// unblocks, clearing a stale block). A requested block the
    /// host cannot perform — macOS has no equivalent, Wayland-native
    /// /headless Linux, a refused Windows `BlockInput` — used to be
    /// discarded silently: the user believed physical input was
    /// blocked while it stayed free to interfere with the macro.
    /// Queue one backend warning (GUI dialog + stderr, deduplicated
    /// by the host) instead; playback itself continues unblocked,
    /// like WAIT FOR CURSOR on a host that cannot query it.
    fn apply_block_input(&self, enabled: bool) {
        if !enabled {
            self.release_input_block();
            return;
        }
        // Mark held BEFORE the call: a backend that faults
        // mid-block may already have blocked input, and the
        // cleanup that follows the unwind (start) or the finish
        // tail (resume, whose caller contains the panic) must
        // attempt the release. A clean refusal restores the
        // previous state — it blocked nothing new, but a release
        // retained from an earlier run is still pending.
        let previously_held = self.input_block_held.swap(true, Ordering::SeqCst);
        let blocked =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.host.block_input(true)));
        match blocked {
            Ok(true) => {}
            Ok(false) => {
                self.input_block_held
                    .store(previously_held, Ordering::SeqCst);
                self.host.queue_backend_warning(
                    "block-input-unavailable",
                    "Block keyboard/mouse input during playback is unavailable \
                     on this host — physical input will not be blocked while \
                     the macro plays"
                        .to_string(),
                );
            }
            Err(payload) => {
                // Warn like a refusal (the block is unconfirmed),
                // then propagate: `start` runs its finish cleanup
                // on unwind and re-raises, `resume` contains it.
                // `input_block_held` stays set either way.
                self.quiet(|| {
                    self.host.queue_backend_warning(
                        "block-input-unavailable",
                        "Block keyboard/mouse input during playback is unavailable \
                         on this host — physical input will not be blocked while \
                         the macro plays"
                            .to_string(),
                    );
                });
                std::panic::resume_unwind(payload);
            }
        }
    }

    /// `PlayStatus` — embeds the configured hotkey text.
    fn play_status(&self) -> String {
        let s = self.settings_lock();
        format!(
            "Playing... {} to abort, {} to pause",
            hotkey_string(s.abort_play_key, s.abort_play_key_mod),
            hotkey_string(s.pause_play_key, s.pause_play_key_mod)
        )
    }

    /// `PauseStatus`.
    fn pause_status(&self) -> String {
        let s = self.settings_lock();
        format!(
            "Paused. {} to resume, {} to abort",
            hotkey_string(s.pause_play_key, s.pause_play_key_mod),
            hotkey_string(s.abort_play_key, s.abort_play_key_mod)
        )
    }

    fn worker_alive(&self) -> bool {
        // The spawn→handle-store gap: the worker exists but its
        // JoinHandle isn't visible yet — report alive so `stop()` can't
        // run `finish()` under it.
        if self.worker_spawning.load(Ordering::SeqCst) {
            return true;
        }
        self.worker_lock()
            .as_ref()
            .is_some_and(|h| !h.is_finished())
    }

    /// Done-ness derived from the generation counters: the worker loop
    /// exits via the PAUSE path without `finish()`/`is_stopped`, and
    /// `JoinHandle::is_finished()` stays false while the thread tears
    /// down — `worker_completed >= worker_gen` covers both. The
    /// invariant `worker_completed <= worker_gen` always holds (only a
    /// worker of generation `g` can publish `g`, and generations only
    /// increase), so `>=` reads as "the CURRENT generation finished".
    fn worker_done(&self) -> bool {
        self.worker_completed.load(Ordering::SeqCst) >= self.worker_gen.load(Ordering::SeqCst)
    }

    // ---------- playback control (C# public methods) ----------

    /// Port of `PlaybackEngine.Start`. Resets all state, snapshots nothing
    /// (uses the `load_*` snapshot), saves the cursor, raises the timer,
    /// spawns the worker, blocks input and registers the hotkeys.
    fn start(this: &Arc<Self>) {
        let _ = Self::start_inner(this, false, None);
    }

    /// `bypass_liveness`: only for the queued Finished-handler
    /// restart executing in `finish_tail` — the old worker (this
    /// very thread, when finish ran on it) is alive-not-done by
    /// construction, but its loop has exited and its epilogue is
    /// generation-guarded, so spawning the successor is safe.
    ///
    /// Returns `true` once the start reached the reset section (a
    /// new run is beginning); `false` when vetoed/queued. The
    /// queued-restart executor needs this: a fast macro can finish
    /// before the original `start()` releases the `starting` claim,
    /// and that veto must not lose the restart.
    fn start_inner(this: &Arc<Self>, bypass_liveness: bool, expected_gen: Option<u64>) -> bool {
        // `StartPlayback` has no empty-collection guard: the worker
        // thread starts, skips the inner loop and `StopPlayback` fires
        // `PlaybackFinished(0)` — reachable via Current mode with an
        // empty selection. Only a never-loaded engine is a no-op.
        if this.loaded_lock().is_none()
            && this
                .pending_loaded
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_none()
        {
            return false;
        }
        if this.in_finished_emit() {
            this.pending_restart.store(true, Ordering::SeqCst);
            return false;
        }
        // Guard against a second worker while one is alive (see module
        // docs). `worker_done` covers the pause-teardown window where
        // `is_finished()` hasn't flipped yet — a restart landing there
        // must not be vetoed by the dying worker.
        if !bypass_liveness && !this.worker_done() && this.worker_alive() {
            return false;
        }
        // Claim the start slot BEFORE any mutation: two concurrent
        // `start()`s could otherwise both pass the liveness guard,
        // race `register_playback_hotkeys` (first-wins backend → one
        // loser's slot bookkeeping is overwritten), and only then
        // serialize on the spawn claim — leaving an orphaned OS
        // registration nothing will unregister. C# serializes all of
        // this on the UI thread (`PlaybackForm_Shown` → `StartPlayback`).
        if this.starting.swap(true, Ordering::SeqCst) {
            return false;
        }
        let _starting_guard = StartingGuard {
            flag: &this.starting,
        };
        // Queued-restart executor: a manual start that completed
        // while the retry waited bumped the generation (and cleared
        // `pending_restart`) — this restart is superseded and must
        // not reset that run. Checked under the claim so the manual
        // start cannot interleave between check and reset.
        if let Some(expected) = expected_gen {
            if this.worker_gen.load(Ordering::SeqCst) != expected {
                return false;
            }
        }
        // Re-check liveness under the claim: a `resume()` can win the
        // claim, spawn, and release `starting` inside the guard→claim
        // gap above, leaving a live worker this `start()` never saw.
        if !bypass_liveness && !this.worker_done() && this.worker_alive() {
            return false;
        }

        // `PrepareCollectionForPlayback` builds a FRESH
        // `MacroCommandsCollection` per play and its ctor news up an
        // empty `RepeatersStack` —
        // an abort mid-REPEAT leaves no stale entries for the next
        // play. Our `repeaters` lives on the long-lived `Shared`, so
        // `start()` must clear it outright (not just reset counters).
        //
        // The whole reset section runs under `lifecycle`: the
        // pause-teardown worker epilogue (`finish_if_current_gen`)
        // re-validates `worker_gen`/`is_stopped`/`finished` under the
        // same mutex before claiming `finished`, so its two loads can
        // never straddle this reset. The generation bump happens FIRST,
        // inside the section, so a stale worker that observes the
        // pre-reset `is_stopped==true` also sees the new generation.
        let worker_gen = {
            let _lc = this.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
            let gen = this.worker_gen.fetch_add(1, Ordering::SeqCst) + 1;
            // Promote the latest `load_*` snapshot now that a new
            // run is actually beginning — loading alone never swaps
            // the current run's commands or touches its repeaters
            // (see `pending_loaded`).
            if let Some(pending) = this
                .pending_loaded
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            {
                *this.loaded_lock() = Some(pending);
            }
            this.repeaters_lock().clear();
            this.curr_cmd_number.store(0, Ordering::SeqCst);
            this.count_playbacks.store(0, Ordering::SeqCst);
            this.first_screen_pause_done
                .store(false, Ordering::SeqCst);
            this.input_cleanup_done.store(false, Ordering::SeqCst);
            this.abandoned.store(false, Ordering::SeqCst);
            this.is_paused.store(false, Ordering::SeqCst);
            this.is_stopped.store(false, Ordering::SeqCst);
            this.finished.store(false, Ordering::SeqCst);
            // A start that reached the reset supersedes any restart
            // queued by a Finished handler still emitting on another
            // thread — executing it too would reset this new run.
            this.pending_restart.store(false, Ordering::SeqCst);
            this.last_cmd_played.store(0, Ordering::SeqCst);
            gen
        };

        // A previous run's input-block release may still be
        // pending (its cleanup unblock failed): retry it before
        // this run injects or re-blocks, like the held-input
        // drain below. No-op when nothing is held.
        this.retry_input_block_release();
        // Release anything a previous run still holds before this
        // one injects: normally the registry is empty here (finish
        // drained it), but a cleanup release that faulted, or a
        // paused run abandoned for a fresh start, leaves entries
        // whose keys/buttons are still physically down. Carrying
        // them into the new run would let its paste chord suspend
        // and re-press a stale modifier and keep the input held
        // for the whole run; releasing now is the fresh run's
        // clean slate. A release that faults again stays
        // registered for this run's finish cleanup.
        this.release_held_input();

        // _origMousePos = Host.GetCursorPos?.Invoke()
        let orig = this.host.get_cursor_pos();
        *this
            .orig_mouse_pos
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = orig;
        // WinApi.TimeBeginPeriod(2) for precise delays — once per
        // strip lifetime (see `timer_resolution_held`): C# begins in
        // the `PlaybackForm` ctor and ends only in `FormClosing`, so a
        // hotkey restart must not re-begin while the strip is open.
        this.begin_timer_resolution();
        // Keep the machine awake for the whole run (see
        // `keep_awake_held`): a long DELAY/WAIT injects nothing, so
        // without this the OS idle-sleeps or locks mid-macro.
        this.acquire_keep_awake();
        // Everything below can panic on a host fault (`run_on_ui_thread`,
        // `block_input`, `try_register_hotkey` inside
        // `register_playback_hotkeys`, an inline hotkey callback). Once
        // the timer-resolution request is held, unwinding `start()`
        // without the `finish()` tail would leak the run state —
        // `is_stopped` stays false and no worker ever publishes its
        // completion. Catch, run the same `finish()` the spawn-error
        // path uses, then resume the unwind: the specified propagates the
        // exception too. (`finish()` no longer ends the resolution for
        // a UI run — it stays held until the strip closes, exactly
        // like C# — so the panic path cannot strand it either.)
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            start_after_time_begin(this, worker_gen);
        }));
        if let Err(payload) = result {
            this.finish();
            // A panic before `spawn_worker_claimed` leaves no worker to
            // publish its completion — mark the latest generation here
            // like the spawn-error arm (a post-spawn panic can't reach
            // this: the only code after the spawn is flag stores and the
            // poll spawn, none of which panic; `worker_alive` re-checks
            // keep it truthful regardless, and a worker that DID spawn
            // publishes the same generation idempotently).
            if !this.worker_alive() {
                this.worker_completed
                    .fetch_max(this.worker_gen.load(Ordering::SeqCst), Ordering::SeqCst);
            }
            std::panic::resume_unwind(payload);
        }
        true
    }

    fn in_finished_emit(&self) -> bool {
        *self
            .finished_emit_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            == Some(std::thread::current().id())
    }

    /// Port of `PlaybackEngine.Stop`.
    fn stop(&self) {
        // A stop issued after a Finished handler queued a restart
        // cancels that restart.
        self.pending_restart.store(false, Ordering::SeqCst);
        if !self.has_started.load(Ordering::SeqCst) {
            // Never played — the specified engine has no worker/commands and
            // cross-platform design guards on `Commands != null`. Without this, stop()
            // would inject modifier KeyUps and emit a spurious
            // `Finished { last_cmd_played: 0 }`. A block taken by a
            // start that faulted before `has_started` is still
            // released, though, as is any held-input entry such a
            // start retained (the drain injects nothing when the
            // registry is empty, the normal never-played case).
            self.retry_input_block_release();
            self.release_held_input();
            self.is_stopped.store(true, Ordering::SeqCst);
            return;
        }
        if self.is_stopped.swap(true, Ordering::SeqCst) {
            // Repeated stop: the cleanup already ran, but if its
            // unblock or a held key/button release failed, the
            // abort press is the user's manual retry lever —
            // re-attempt the retained releases instead of dropping
            // the press entirely. This also covers input the
            // in-flight command injected after the first cleanup
            // pass: without it a modifier pressed past that pass
            // stayed down until the worker's finish, however many
            // times the user pressed abort. Block first, like the
            // cleanup pass, so the releases are not swallowed by
            // it; an empty registry injects nothing.
            self.retry_input_block_release();
            self.release_held_input();
            return;
        }
        self.is_paused.store(false, Ordering::SeqCst);

        // `StopPlayback`'s PauseOnMouse branch uninstalls the MOUSE
        // HOOK, never the hotkeys — hotkeys live until form close;
        // the mouse poll already stops on `is_stopped`, so nothing is
        // needed here and the hotkeys stay armed for hotkey-restart.
        self.cleanup_input_and_cursor();

        // If the worker already exited (e.g. paused when Stop was
        // called — including the pause-teardown window where
        // `is_finished()` hasn't flipped), nobody will run Finish() —
        // do it here so Finished still fires.
        if self.worker_done() || !self.worker_alive() {
            self.finish();
        }
    }

    /// Port of `PlaybackEngine.PauseResume` — the pause hotkey callback.
    /// After a finished run it RESTARTS playback, like the specified.
    fn pause_resume(this: &Arc<Self>) {
        if this.is_stopped.load(Ordering::SeqCst) {
            Self::start(this);
            return;
        }
        if this.is_paused.load(Ordering::SeqCst) {
            Self::resume(this);
        } else {
            this.pause();
        }
    }

    /// Port of `PlaybackEngine.Pause`. The worker notices `is_paused` at the
    /// next command boundary and RETURNS (the thread ends); `resume` spawns
    /// a fresh worker continuing at `curr_cmd_number`.
    fn pause(&self) {
        // `tbtnPlayPause.Enabled = false` during WAIT FOR USER
        // — the button can't be clicked, so a pause
        // request in this window is dropped. This matters for the
        // compiled-runner strip, whose button stays enabled; without the
        // guard a click mid-wait flips the status to "Paused..." where
        // the specified behaviour ignores it.
        // The waiting check and the `is_paused` set run under
        // `pause_gate`, serialized against the WAIT FOR USER claim:
        // a pause either lands before the claim (the claim then
        // fails and the command freezes before arming) or after it
        // (dropped here). Without the gate, a pause whose waiting
        // check ran just before the claim set `is_paused`
        // underneath the armed wait. The gate is dropped before
        // the host call / status emit below.
        {
            let _gate = self.pause_gate.lock().unwrap_or_else(|e| e.into_inner());
            if self.waiting_for_user.load(Ordering::SeqCst) {
                return;
            }
            // The engine handle was dropped (see `abandoned`):
            // parking this run would hold its input with nobody
            // left to resume or stop it.
            if self.abandoned.load(Ordering::SeqCst) {
                return;
            }
            // A stale pause landing after stop/finish (a queued
            // PauseOnMouse event racing the run's end, a late strip/host
            // callback) must not resurrect the run as "Paused.": the
            // status emit flips the finished strip back to paused/resume
            // and the unconditional `block_input(false)` below could
            // release a block a concurrent engine instance just took.
            // Duplicate pauses are dropped the same way — one Paused
            // status per pause, not one per stray mouse burst. The
            // swap-then-check order keeps the final flag truthful when
            // stop/finish interleaves: they clear `is_paused`, and a
            // pause that observes their `is_stopped`/`finished` rolls
            // its own set back instead of emitting.
            if self.is_paused.swap(true, Ordering::SeqCst) {
                return;
            }
            if self.is_stopped.load(Ordering::SeqCst) || self.finished.load(Ordering::SeqCst) {
                self.is_paused.store(false, Ordering::SeqCst);
                return;
            }
        }
        // Specified PausePlayback releases the input block while paused —
        // `BlockInput(false)` unconditionally, like `StopPlayback`.
        // Checked: a failed release leaves input blocked for the
        // whole pause, so it is retained (resume re-blocks, stop
        // retries the release) and warned about once.
        self.release_input_block();
        let status = self.pause_status();
        self.emit(PlaybackEvent::StatusChanged(status));
    }

    /// Port of `PlaybackEngine.Resume`.
    fn resume(this: &Arc<Self>) {
        // `ResumePlayback` is only reachable while paused mid-play;
        // a bare `resume()` on a never-started engine must not boot a
        // worker (no cursor save, no hotkeys, unpaired time_end_period).
        if !this.has_started.load(Ordering::SeqCst) {
            return;
        }
        // Only resume an actual pause — prevents a duplicate worker when
        // called while already running (C# would spawn a second thread).
        if !this.is_paused.load(Ordering::SeqCst) {
            return;
        }
        if this.is_stopped.load(Ordering::SeqCst) {
            return;
        }
        // Claim the start slot BEFORE mutating flags/block-input: the
        // claim used to happen inside `spawn_worker` at the END of this
        // function, so a concurrent `start()` could win `starting` and
        // reset run state while this resume was mid-`block_input`/flag
        // flip (transient status/block-input interleave). Claiming
        // first serializes the two — the loser returns before touching
        // anything, matching the specified's UI-thread serialization.
        if this.starting.swap(true, Ordering::SeqCst) {
            return;
        }
        let _starting_guard = StartingGuard {
            flag: &this.starting,
        };
        // Specified `ResumePlayback` order: `BlockInput` FIRST, then
        // `_bPause = false`, then the thread spawn — a still-dying
        // worker must not observe unpaused state while input is still
        // unblocked. Unconditional `BlockInput(Settings.BlockInputOnPlayback)`
        // like C# — `false` actively unblocks when the setting is off.
        let block_input = this.block_input_enabled();
        this.quiet(|| {
            this.apply_block_input(block_input);
        });
        // Claim the resume atomically after the re-block: a concurrent
        // resume that already cleared the flag must not double-spawn.
        if !this.is_paused.swap(false, Ordering::SeqCst) {
            // Lost the claim. If `stop()` cleared the flag it also ran
            // `block_input(false)` — but our `block_input(true)` may
            // have landed AFTER it (stop completed between our flag
            // checks and the claim). Undo our block or input stays
            // blocked forever.
            if this.is_stopped.load(Ordering::SeqCst) {
                // Keyed on the held flag, not the current setting:
                // the setting may have been toggled off after our
                // `block_input(true)` landed, and the block still
                // has to come off.
                this.retry_input_block_release();
            }
            return;
        }
        // The run is live again — a drop that raced this resume
        // (it saw `starting` claimed and left cleanup to us) must
        // not leave `abandoned` set to veto later pauses. Cleared
        // only after winning the paused swap: a drop landing after
        // this point sees a running, unpaused engine and its own
        // `abandoned` store is the one that sticks.
        this.abandoned.store(false, Ordering::SeqCst);
        // We won the claim, but `stop()` may have completed between the
        // flag checks and the swap — same undo needed before bailing.
        if this.is_stopped.load(Ordering::SeqCst) {
            this.retry_input_block_release();
            return;
        }
        let status = this.play_status();
        this.emit(PlaybackEvent::StatusChanged(status));
        // Normally the paused worker has already exited. If it is still
        // finishing (e.g. inside a long DELAY that doesn't check the pause
        // flag), it will observe is_paused == false at its next boundary and
        // continue — spawning a second worker would double-play.
        // `worker_done` covers the pause-exit teardown window where
        // `is_finished()` hasn't flipped yet but the loop already left.
        // `starting` is already claimed (held since before
        // `block_input`), so no `start()`/`resume()` can interleave
        // between this check and the spawn.
        if this.worker_done() || !this.worker_alive() {
            // Bump the generation for the successor worker — the pause
            // -exit worker already published its own completion, so
            // `worker_done()` stays false for the new generation until
            // it exits.
            let gen = this.worker_gen.fetch_add(1, Ordering::SeqCst) + 1;
            spawn_worker_claimed(this, gen);
        }
    }

    /// Port of `PlaybackEngine.RegisterPlaybackHotkeys` — public so the UI
    /// host can restore them after WAIT FOR USER unregisters them.
    /// Callbacks fire on the host's input thread.
    ///
    /// Returns `true` when this call actually armed at least one chord
    /// (first show, or a chord whose settings changed / was unregistered
    /// by WAIT FOR USER). `false` means every chord was already armed
    /// identically — the restart path, where C#'s `PlaybackForm_Shown`
    /// does NOT re-register (`_shownFirstTime` gates it to once per
    /// form), so there is no register→spawn gap whose chord presses
    /// `StartPlayback`'s flag reset would discard.
    fn register_playback_hotkeys(&self) -> bool {
        let _ops = self.hotkey_ops.lock();
        self.register_playback_hotkeys_locked()
    }

    /// `register_playback_hotkeys` body with `hotkey_ops` ALREADY held —
    /// `resume_play_wait_for_user_hotkeys` runs the WAIT FOR USER chord
    /// unregisters and this re-arm inside ONE critical section so a
    /// concurrent `register_playback_hotkeys`/`unregister_playback_hotkeys`
    /// can't interleave between them.
    fn register_playback_hotkeys_locked(&self) -> bool {
        // A modal suspend owns the chord slots until its last
        // resume (see `playback_hotkey_suspend`): arming here would
        // resurrect abort/pause under the dialog. Checked inside
        // `hotkey_ops` — every caller holds it — against the
        // suspend's increment-then-unregister, so a suspend racing
        // this re-arm either lands first (refused here) or
        // unregisters what this call armed. The modal resume
        // re-arms for a still-live run / stopped strip.
        if self.playback_hotkey_suspend.load(Ordering::SeqCst) > 0 {
            return false;
        }
        let (abort_vk, abort_mods, pause_vk, pause_mods) = {
            let s = self.settings_lock();
            (
                s.abort_play_key,
                s.abort_play_key_mod,
                s.pause_play_key,
                s.pause_play_key_mod,
            )
        };
        // `me` is the weak self-ref installed by `PlaybackEngine::new`.
        let weak: Weak<Shared> = self.me.lock().unwrap_or_else(|e| e.into_inner()).clone();
        // Idempotent re-arm: `finish()` deliberately leaves the chords
        // registered (specified keeps them for restart), and both real
        // backends FAIL `try_register_hotkey` on an already-held chord.
        // Clearing the tracked slots first would orphan live
        // registrations — later guarded unregisters would skip them and
        // WAIT FOR USER's own abort chord could never take the key.
        // Skip chords still tracked as armed; unregister only a stale
        // tracked chord that differs from the desired one. Both
        // unregisters run BEFORE either registration: a settings edit
        // that swaps abort<->pause (or moves one onto the other's old
        // chord while the other moves away) would otherwise register
        // against a chord the sibling slot still holds, fail on every
        // real backend, and leave that action silently dead.
        let abort_pending = self.prepare_playback_chord(
            &self.playback_abort_chord,
            &self.playback_abort_gen,
            abort_vk,
            abort_mods,
        );
        let pause_pending = self.prepare_playback_chord(
            &self.playback_pause_chord,
            &self.playback_pause_gen,
            pause_vk,
            pause_mods,
        );
        // Hand-edited settings / macro trailers can assign abort and
        // pause the same EFFECTIVE chord (alias VK spellings and
        // stray modifier bits included) even though the settings
        // dialog refuses to create that state. Arming both left the
        // outcome to whichever grab the OS happened to accept: on
        // some backends pause failed silently and was dead with no
        // diagnostic, on others both spellings armed and a press
        // could dispatch either action. Decide here instead: abort
        // wins deterministically (stopping is the safety action),
        // pause is not armed — including dropping a pause chord
        // armed earlier under an alias spelling — and the user gets
        // one warning per conflicting chord naming the winner.
        let chord_conflict = hotkey_chords_collide(abort_vk, abort_mods, pause_vk, pause_mods);
        let mut pause_dropped = false;
        if chord_conflict && pause_pending.is_none() {
            let tracked =
                self.take_playback_chord(&self.playback_pause_chord, &self.playback_pause_gen);
            if let Some((vk, mods)) = tracked {
                self.host.unregister_hotkey(vk, mods);
                pause_dropped = true;
            }
        }
        let abort_attempted = abort_pending.is_some();
        let pause_attempted = !chord_conflict && pause_pending.is_some();
        // Each callback captures its chord's arming generation:
        // a dispatch queued before a teardown/rebind (which bumps
        // the generation) is dropped instead of acting on a
        // closed strip or a successor session. The dispatch holds
        // `hotkey_ops` across the check AND the action — every
        // invalidation site takes the same lock, so a teardown
        // cannot land between the two and be overtaken by the
        // action (restarting the closed macro, aborting the
        // successor). It either invalidates first (the check
        // drops the press) or waits for the action and then tears
        // down whatever it did. The lock is reentrant because the
        // action re-enters it (restart re-registers, abort's
        // Finished handlers unregister/re-register).
        let abort_gen = self.playback_abort_gen.load(Ordering::SeqCst);
        let pause_gen = self.playback_pause_gen.load(Ordering::SeqCst);
        let abort_registered = abort_pending.is_some_and(|(vk, mods)| {
            let weak = weak.clone();
            self.register_prepared_playback_chord(&self.playback_abort_chord, vk, mods, {
                Box::new(move || {
                    if let Some(shared) = weak.upgrade() {
                        let _ops = shared.hotkey_ops.lock();
                        if shared.playback_chord_dispatch_live(
                            &shared.playback_abort_chord,
                            &shared.playback_abort_gen,
                            abort_gen,
                        ) {
                            shared.stop();
                        }
                    }
                })
            })
        });
        let pause_registered = !chord_conflict
            && pause_pending.is_some_and(|(vk, mods)| {
                self.register_prepared_playback_chord(
                    &self.playback_pause_chord,
                    vk,
                    mods,
                    Box::new(move || {
                        if let Some(shared) = weak.upgrade() {
                            let _ops = shared.hotkey_ops.lock();
                            if shared.playback_chord_dispatch_live(
                                &shared.playback_pause_chord,
                                &shared.playback_pause_gen,
                                pause_gen,
                            ) {
                                Shared::pause_resume(&shared);
                            }
                        }
                    }),
                )
            });
        // A chord that armed (or was already armed) re-arms its
        // unavailable warning, and distinct chords re-arm the
        // conflict warning: a later failed grab, or the same
        // conflict recreated after the chords were distinct, is
        // fresh information, not a repeat of the state an
        // earlier warning described. Consecutive failures still
        // warn once, and dialog caps are not refunded.
        if abort_registered || !abort_attempted {
            let (eff_vk, eff_mods) = effective_hotkey_chord(abort_vk, abort_mods);
            self.host.forget_backend_warning_key(&format!(
                "playback-abort-hotkey-unavailable:{eff_vk}:{}",
                eff_mods.0
            ));
        }
        if !chord_conflict && (pause_registered || !pause_attempted) {
            let (eff_vk, eff_mods) = effective_hotkey_chord(pause_vk, pause_mods);
            self.host.forget_backend_warning_key(&format!(
                "playback-pause-hotkey-unavailable:{eff_vk}:{}",
                eff_mods.0
            ));
        }
        if !chord_conflict {
            for (vk, mods) in [(abort_vk, abort_mods), (pause_vk, pause_mods)] {
                let (eff_vk, eff_mods) = effective_hotkey_chord(vk, mods);
                self.host.forget_backend_warning_key(&format!(
                    "playback-hotkey-chord-conflict:{eff_vk}:{}",
                    eff_mods.0
                ));
            }
        }
        // Report what actually armed, once per chord through the
        // host warning gate. The conflict warning used to be queued
        // before the abort registration was attempted, so when that
        // grab also failed (another app holds the chord, missing
        // permission) it claimed "only Abort playback is armed"
        // while BOTH actions were dead. A plain registration
        // failure outside a conflict was silent for the same
        // reason — the user pressed a dead chord mid-playback with
        // no diagnostic. `abort_attempted && !abort_registered`
        // is exactly the failed-grab case; an already-tracked
        // chord was not attempted and stays armed.
        if chord_conflict {
            let (eff_vk, eff_mods) = effective_hotkey_chord(abort_vk, abort_mods);
            let msg = if abort_attempted && !abort_registered {
                format!(
                    "Abort playback and Play/Pause are assigned the same \
                     hotkey ({}), so the Play/Pause hotkey was not armed — \
                     and the Abort playback hotkey could not be registered \
                     either (another app may already use that chord), so \
                     neither hotkey will respond. Use the playback strip \
                     stop button, and assign different hotkeys in Settings.",
                    hotkey_string(abort_vk, abort_mods)
                )
            } else {
                format!(
                    "Abort playback and Play/Pause are assigned the same \
                     hotkey ({}), so only Abort playback is armed — pressing \
                     it stops playback and the Play/Pause hotkey will not \
                     respond. Assign different hotkeys in Settings.",
                    hotkey_string(abort_vk, abort_mods)
                )
            };
            self.host.queue_backend_warning(
                &format!("playback-hotkey-chord-conflict:{eff_vk}:{}", eff_mods.0),
                msg,
            );
        } else {
            if abort_attempted && !abort_registered {
                let (eff_vk, eff_mods) = effective_hotkey_chord(abort_vk, abort_mods);
                self.host.queue_backend_warning(
                    &format!("playback-abort-hotkey-unavailable:{eff_vk}:{}", eff_mods.0),
                    format!(
                        "The Abort playback hotkey ({}) could not be \
                         registered (another app may already use that \
                         chord), so it will not stop playback. Use the \
                         playback strip stop button, or assign a different \
                         hotkey in Settings.",
                        hotkey_string(abort_vk, abort_mods)
                    ),
                );
            }
            if pause_attempted && !pause_registered {
                let (eff_vk, eff_mods) = effective_hotkey_chord(pause_vk, pause_mods);
                self.host.queue_backend_warning(
                    &format!("playback-pause-hotkey-unavailable:{eff_vk}:{}", eff_mods.0),
                    format!(
                        "The Play/Pause hotkey ({}) could not be \
                         registered (another app may already use that \
                         chord), so it will not pause or resume playback. \
                         Use the playback strip buttons, or assign a \
                         different hotkey in Settings.",
                        hotkey_string(pause_vk, pause_mods)
                    ),
                );
            }
        }
        abort_registered || pause_registered || pause_dropped
    }

    /// Phase 1 of one chord's re-arm: drop the tracked registration
    /// when it no longer matches the desired chord, and report the
    /// chord phase 2 must register (`None` = nothing to register).
    ///
    /// `vk == 0` is an explicit unbind (the capture control's
    /// Backspace/Delete clear): the live registration is dropped
    /// like any other settings edit this re-arm applies live,
    /// instead of leaving the old chord armed while the UI shows
    /// "None". LWin/RWin (91/92) get the same unbind treatment:
    /// the capture control renders them as "None" and the
    /// load/store sanitize drops them to unbound, so an in-memory
    /// snapshot carrying one must drop the tracked chord instead
    /// of arming the Win key (or leaving the old chord live under
    /// a "None" display). A corrupt vk (negative, or past the
    /// byte range — see `is_armable_hotkey_vk`) is foreign data,
    /// not an unbind:
    /// it leaves tracking untouched, since attempting it would
    /// unregister the tracked chord and then fail
    /// `try_register_hotkey`, leaving nothing armed (and on
    /// backends that accept any VK it would plant a dead tracked
    /// entry that swallows the slot until the next valid edit).
    fn prepare_playback_chord(
        &self,
        slot: &Mutex<Option<(i32, HotkeyModifiers)>>,
        gen: &AtomicU64,
        vk: i32,
        mods: HotkeyModifiers,
    ) -> Option<(i32, HotkeyModifiers)> {
        // 91/92 drop to unbound (see the doc comment); modifiers
        // in the snapshot are left untouched for a later rebind.
        let vk = if matches!(vk, 91 | 92) { 0 } else { vk };
        if vk != 0 && !is_armable_hotkey_vk(vk) {
            return None;
        }
        let current = *self.playback_lock_chord(slot);
        if vk > 0 && current == Some((vk, mods)) {
            return None;
        }
        if current.is_some() {
            // Rebind/unbind: invalidate the old arming so a press
            // queued on the old chord cannot dispatch into the new
            // binding's session.
            if let Some((ovk, omods)) = self.take_playback_chord(slot, gen) {
                self.host.unregister_hotkey(ovk, omods);
            }
        }
        (vk > 0).then_some((vk, mods))
    }

    /// Phase 2 of one chord's re-arm: register a chord
    /// [`prepare_playback_chord`](Self::prepare_playback_chord)
    /// cleared the way for. Returns `true` only when this call
    /// performed a registration, so callers can tell "chords just
    /// (re)armed" apart from "chords were already live".
    fn register_prepared_playback_chord(
        &self,
        slot: &Mutex<Option<(i32, HotkeyModifiers)>>,
        vk: i32,
        mods: HotkeyModifiers,
        callback: Box<dyn Fn() + Send>,
    ) -> bool {
        let ok = self.host.try_register_hotkey(vk, mods, callback);
        *self.playback_lock_chord(slot) = if ok { Some((vk, mods)) } else { None };
        ok
    }

    fn playback_lock_chord<'a>(
        &self,
        slot: &'a Mutex<Option<(i32, HotkeyModifiers)>>,
    ) -> MutexGuard<'a, Option<(i32, HotkeyModifiers)>> {
        slot.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Invalidate one playback chord: bump its arming generation
    /// FIRST — a press already queued in the backend must observe
    /// the stale generation even while the OS unregister below is
    /// still in flight — then take the tracked slot. Returns the
    /// chord to unregister with the host, if one was armed.
    /// Callers hold `hotkey_ops` (every invalidation site does).
    fn take_playback_chord(
        &self,
        slot: &Mutex<Option<(i32, HotkeyModifiers)>>,
        gen: &AtomicU64,
    ) -> Option<(i32, HotkeyModifiers)> {
        gen.fetch_add(1, Ordering::SeqCst);
        self.playback_lock_chord(slot).take()
    }

    /// Invalidate both playback chords (see
    /// [`Shared::take_playback_chord`]); returns the armed chords
    /// for the caller to unregister with the host.
    fn take_playback_chords(&self) -> Vec<(i32, HotkeyModifiers)> {
        [
            self.take_playback_chord(&self.playback_abort_chord, &self.playback_abort_gen),
            self.take_playback_chord(&self.playback_pause_chord, &self.playback_pause_gen),
        ]
        .into_iter()
        .flatten()
        .collect()
    }

    /// Whether a hotkey dispatch captured at generation `gen` is
    /// still the live arming of its chord.
    fn playback_chord_dispatch_live(
        &self,
        slot: &Mutex<Option<(i32, HotkeyModifiers)>>,
        gen_counter: &AtomicU64,
        gen: u64,
    ) -> bool {
        gen_counter.load(Ordering::SeqCst) == gen && self.playback_lock_chord(slot).is_some()
    }

    /// Dispatch callback for a WAIT FOR USER chord armed at
    /// generation `gen`. Holds `hotkey_ops` across the liveness
    /// check and the flag stores — every invalidation (modal
    /// suspend drop, wait tail drain) takes the same lock, so a
    /// press queued before a suspend cannot dispatch onto the
    /// resume's re-arm or into a successor wait.
    fn wait_user_chord_callback(&self, gen: u64, abort: bool) -> Box<dyn FnMut() + Send> {
        let weak: Weak<Shared> = self.me.lock().unwrap_or_else(|e| e.into_inner()).clone();
        Box::new(move || {
            if let Some(shared) = weak.upgrade() {
                let _ops = shared.hotkey_ops.lock();
                let flags = {
                    let guard = shared
                        .wait_user_chords
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    guard.as_ref().filter(|w| w.gen == gen).and_then(|w| {
                        let armed = if abort { w.abort } else { w.resume }
                            .is_some_and(|(_, _, armed)| armed);
                        armed.then(|| (Arc::clone(&w.return_flow), Arc::clone(&w.abort_macro)))
                    })
                };
                if let Some((return_flow, abort_macro)) = flags {
                    if abort {
                        abort_macro.store(true, Ordering::SeqCst);
                    }
                    return_flow.store(true, Ordering::SeqCst);
                }
            }
        })
    }

    /// Arm WAIT FOR USER's own chords, tracked in
    /// [`Shared::wait_user_chords`] so the modal suspend can drop
    /// them and the last resume re-arm them. Serialized under
    /// `hotkey_ops` against the suspend's increment-then-drop:
    /// either this arms first (and the suspend drops the pair) or
    /// the suspend depth is already up and the pair parks —
    /// reported armed, so the wait is not skipped, but no OS
    /// chord exists under the dialog. Resume registers before
    /// abort, matching the command's raw order.
    fn register_wait_user_chords(
        &self,
        resume: Option<(i32, HotkeyModifiers)>,
        abort: Option<(i32, HotkeyModifiers)>,
        return_flow: &Arc<AtomicBool>,
        abort_macro: &Arc<AtomicBool>,
    ) -> (bool, bool) {
        let _ops = self.hotkey_ops.lock();
        let gen = self.wait_user_gen.fetch_add(1, Ordering::SeqCst) + 1;
        if self.playback_hotkey_suspend.load(Ordering::SeqCst) > 0 {
            *self
                .wait_user_chords
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(WaitUserChords {
                resume: resume.map(|(vk, mods)| (vk, mods, false)),
                abort: abort.map(|(vk, mods)| (vk, mods, false)),
                return_flow: Arc::clone(return_flow),
                abort_macro: Arc::clone(abort_macro),
                gen,
            });
            return (resume.is_some(), abort.is_some());
        }
        // Track BEFORE registering (armed optimistically, corrected
        // below): a press dispatching the instant a chord lands
        // must find its generation live.
        *self
            .wait_user_chords
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(WaitUserChords {
            resume: resume.map(|(vk, mods)| (vk, mods, true)),
            abort: abort.map(|(vk, mods)| (vk, mods, true)),
            return_flow: Arc::clone(return_flow),
            abort_macro: Arc::clone(abort_macro),
            gen,
        });
        let resume_armed = resume.is_some_and(|(vk, mods)| {
            self.host
                .try_register_hotkey(vk, mods, self.wait_user_chord_callback(gen, false))
        });
        let abort_armed = abort.is_some_and(|(vk, mods)| {
            self.host
                .try_register_hotkey(vk, mods, self.wait_user_chord_callback(gen, true))
        });
        if let Some(wait) = self
            .wait_user_chords
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_mut()
            .filter(|w| w.gen == gen)
        {
            if let Some(chord) = wait.resume.as_mut() {
                chord.2 = resume_armed;
            }
            if let Some(chord) = wait.abort.as_mut() {
                chord.2 = abort_armed;
            }
        }
        (resume_armed, abort_armed)
    }

    /// Drop the wait's OS chords for a modal suspend, keeping the
    /// tracking parked for the last resume's re-arm.
    /// `hotkey_ops` ALREADY held by the caller.
    fn drop_wait_user_chords_locked(&self) {
        let chords: Vec<(i32, HotkeyModifiers)> = {
            let mut guard = self
                .wait_user_chords
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let Some(wait) = guard.as_mut() else {
                return;
            };
            // Invalidate queued presses from this arming.
            wait.gen = self.wait_user_gen.fetch_add(1, Ordering::SeqCst) + 1;
            [wait.resume.as_mut(), wait.abort.as_mut()]
                .into_iter()
                .flatten()
                .filter_map(|chord| {
                    std::mem::replace(&mut chord.2, false).then_some((chord.0, chord.1))
                })
                .collect()
        };
        for (vk, mods) in chords {
            self.host.unregister_hotkey(vk, mods);
        }
    }

    /// Re-arm parked wait chords when the last modal suspend
    /// resolves and the wait is still live. `hotkey_ops` ALREADY
    /// held; the depth is re-checked inside it so a fresh suspend
    /// racing this resume either lands first (parked stays) or
    /// drops what this armed. A failed re-arm warns once — the
    /// wait would otherwise sit with a dead chord and no signal.
    fn rearm_wait_user_chords_locked(&self) {
        if self.playback_hotkey_suspend.load(Ordering::SeqCst) > 0
            || !self.waiting_for_user.load(Ordering::SeqCst)
        {
            return;
        }
        // No generation bump here: the suspend's drop already
        // bumped it (queued pre-suspend presses carry the older
        // generation and drop), and bumping again would orphan a
        // sibling chord that stayed armed through a partial
        // re-arm.
        let (gen, parked): (u64, Vec<(bool, i32, HotkeyModifiers)>) = {
            let guard = self
                .wait_user_chords
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let Some(wait) = guard.as_ref() else {
                return;
            };
            (
                wait.gen,
                [(false, wait.resume), (true, wait.abort)]
                    .into_iter()
                    .filter_map(|(abort, chord)| {
                        chord
                            .filter(|(_, _, armed)| !armed)
                            .map(|(vk, mods, _)| (abort, vk, mods))
                    })
                    .collect(),
            )
        };
        if parked.is_empty() {
            return;
        }
        for (abort, vk, mods) in parked {
            let armed =
                self.host
                    .try_register_hotkey(vk, mods, self.wait_user_chord_callback(gen, abort));
            if let Some(wait) = self
                .wait_user_chords
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_mut()
                .filter(|w| w.gen == gen)
            {
                let slot = if abort {
                    wait.abort.as_mut()
                } else {
                    wait.resume.as_mut()
                };
                if let Some(chord) = slot {
                    chord.2 = armed;
                }
            }
            if !armed {
                if abort {
                    self.host.queue_backend_warning(
                        "wait-for-user-abort-chord-unavailable",
                        "WAIT FOR USER: the abort-playback hotkey could not \
                         be registered, so it will not stop this wait — \
                         use the playback strip stop button, or set a \
                         timeout on the command"
                            .to_string(),
                    );
                } else {
                    self.host.queue_backend_warning(
                        "wait-for-user-resume-chord-unavailable",
                        "WAIT FOR USER: the resume hotkey could not be \
                         re-registered after the dialog closed, so it \
                         will not end this wait — use the playback \
                         strip stop button, or set a timeout on the \
                         command"
                            .to_string(),
                    );
                }
            }
        }
    }

    /// WAIT FOR USER's deferred chord unregisters WITHOUT the
    /// playback-chord re-arm — `PlaybackProxy::resume_play_wait_for_user`
    /// drains them BEFORE the specified `PauseExecution(100)` tail so the wait
    /// chords are dead inside that window exactly like the specified behaviour.
    /// Serialized under `hotkey_ops` like the re-arm: a concurrent
    /// `register_playback_hotkeys`/`unregister_playback_hotkeys` can't
    /// interleave between the slot clears and the OS unregisters.
    fn drain_wait_user_unregisters(&self) {
        let pending = crate::command::take_wait_user_pending_unregisters();
        if pending.is_empty() {
            return;
        }
        let _ops = self.hotkey_ops.lock();
        self.unregister_wait_user_chords(pending);
    }

    /// The pending-unregister drain body — `hotkey_ops` ALREADY held.
    fn unregister_wait_user_chords(&self, pending: Vec<(i32, HotkeyModifiers)>) {
        // The tracked pair is authoritative for chords parked
        // under a modal suspend: they hold no OS registration, so
        // unregistering them could remove a foreign owner's chord
        // grabbed meanwhile. Pending entries matching a parked
        // tracked chord are skipped; everything else (armed
        // tracked chords, orphans with no tracking) unregisters
        // as before. Tracking clears either way — the wait is over.
        let parked: Vec<(i32, HotkeyModifiers)> = {
            let mut guard = self
                .wait_user_chords
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            match guard.take() {
                Some(wait) => [wait.resume, wait.abort]
                    .into_iter()
                    .flatten()
                    .filter(|(_, _, armed)| !armed)
                    .map(|(vk, mods, _)| (vk, mods))
                    .collect(),
                None => Vec::new(),
            }
        };
        for (vk, mods) in pending {
            if parked.contains(&(vk, mods)) {
                continue;
            }
            // If a tracked playback slot claims this chord, the
            // unregister below removes OUR registration as well — drop
            // the slot so the re-arm re-registers instead of skipping a
            // now-dead chord.
            for (slot, gen) in [
                (&self.playback_abort_chord, &self.playback_abort_gen),
                (&self.playback_pause_chord, &self.playback_pause_gen),
            ] {
                let mut guard = self.playback_lock_chord(slot);
                if *guard == Some((vk, mods)) {
                    *guard = None;
                    gen.fetch_add(1, Ordering::SeqCst);
                }
            }
            self.host.unregister_hotkey(vk, mods);
        }
    }

    /// Engine side of `ResumePlayWaitForUser`'s hotkey work, serialized
    /// under ONE `hotkey_ops` hold: first any WAIT FOR USER chord
    /// unregisters the command deferred (normally already drained by
    /// `drain_wait_user_unregisters` before the `PauseExecution(100)`
    /// tail — this covers leftovers, e.g. entries orphaned by a panic),
    /// then the playback-chord re-arm. Doing both inside the same
    /// critical section closes the race where the command's raw
    /// `unregister_hotkey` landed AFTER a concurrent
    /// `register_playback_hotkeys` re-armed the same chord (the WAIT FOR
    /// USER abort chord IS `Settings.AbortPlayKey`), leaving the OS
    /// binding removed while the tracked slot still claimed it armed.
    fn resume_play_wait_for_user_hotkeys(&self) {
        let _ops = self.hotkey_ops.lock();
        let pending = crate::command::take_wait_user_pending_unregisters();
        self.unregister_wait_user_chords(pending);
        self.register_playback_hotkeys_locked();
    }

    /// Restore the WAIT FOR USER bracket after a command panic
    /// unwound past it. The claim unregisters the playback chords,
    /// stops pause-on-mouse polling and raises the waiting shadow
    /// that makes `pause()` drop requests; only the resume tail
    /// undoes that. A panic in the bracket, the arming, the wait
    /// loop or the tail's host callback therefore stranded the
    /// rest of the run with dead abort/pause chords and every
    /// pause request silently dropped, even though the worker
    /// reports the error and continues the macro. Keyed on the
    /// shadow itself: it is only up while a wait bracket is
    /// claimed on this worker, so a completed tail (shadow
    /// cleared) never re-runs this. Mirrors the tail's restore
    /// half — drain the wait chords, re-arm, restart polling,
    /// clear the shadow, restore the status — minus the host
    /// resume callback (the fault may have come from it) and the
    /// tail sleep. A stop that already landed gets the tail's
    /// stopped treatment: drain and clear only, leaving
    /// chord/status fate to the `Finished` handlers. Each host
    /// step is contained so a second fault cannot strand the
    /// shadow again.
    fn recover_wait_for_user_bracket(this: &Arc<Self>) {
        if !this.waiting_for_user.load(Ordering::SeqCst) {
            return;
        }
        this.quiet(|| this.drain_wait_user_unregisters());
        let stopped = this.is_stopped.load(Ordering::SeqCst);
        if !stopped {
            this.quiet(|| this.resume_play_wait_for_user_hotkeys());
            if this.is_stopped.load(Ordering::SeqCst) {
                // A stop landed inside the re-arm: tear down what
                // it armed, like the resume tail's re-check.
                this.quiet(|| this.unregister_playback_chords());
            } else {
                this.quiet(|| Self::restart_mouse_pause_polling(this));
            }
        }
        this.waiting_for_user.store(false, Ordering::SeqCst);
        if !stopped && !this.is_stopped.load(Ordering::SeqCst) {
            let status = this.play_status();
            this.emit(PlaybackEvent::StatusChanged(status));
        }
    }

    /// `WinApi.TimeBeginPeriod(2)` — once per strip lifetime, not per
    /// run: a hotkey restart re-enters `start()` while the strip is
    /// still open, and C# never re-begins (the form ctor ran once).
    fn begin_timer_resolution(&self) {
        if !self.timer_resolution_held.swap(true, Ordering::SeqCst) {
            self.host.time_begin_period(2);
        }
    }

    /// Idempotent `WinApi.TimeEndPeriod(2)` — the
    /// `PlaybackForm_FormClosing` half of the pair. Safe to call from
    /// every strip-close site; a second call is a no-op.
    fn end_timer_resolution(&self) {
        if self.timer_resolution_held.swap(false, Ordering::SeqCst) {
            self.quiet(|| self.host.time_end_period(2));
        }
    }

    /// Acquire the keep-awake request for this run (see
    /// `keep_awake_held`). Best-effort inside the host; a panic there
    /// must not kill playback start, hence `quiet` — but the flag is
    /// set first so the paired release still runs.
    fn acquire_keep_awake(&self) {
        if !self.keep_awake_held.swap(true, Ordering::SeqCst) {
            self.quiet(|| self.host.set_keep_awake(true));
        }
    }

    /// Idempotent keep-awake release — `finish_tail` (before the
    /// `Finished` emit) and the interrupt cleanup path.
    fn release_keep_awake(&self) {
        if self.keep_awake_held.swap(false, Ordering::SeqCst) {
            self.quiet(|| self.host.set_keep_awake(false));
        }
    }

    /// Guarded unregister of the tracked playback chords WITHOUT
    /// ending the timer resolution — the chord-only half of
    /// [`Shared::unregister_playback_hotkeys`], for the modal
    /// suspend and the WAIT FOR USER tail teardown, where the strip
    /// (and its 2 ms resolution) outlives the chord drop. `None`
    /// slots are skipped, so a foreign hotkey squatting the
    /// settings chord is never touched.
    fn unregister_playback_chords(&self) {
        let _ops = self.hotkey_ops.lock();
        for (vk, mods) in self.take_playback_chords() {
            self.host.unregister_hotkey(vk, mods);
        }
    }

    /// Modal-dialog suspend of the playback chords — depth-counted
    /// (see `playback_hotkey_suspend`). The increment lands BEFORE
    /// the unregister so a re-arm racing the suspend either arms
    /// first (and is dropped by the unregister below) or observes
    /// the depth inside `hotkey_ops` and refuses.
    fn suspend_playback_hotkeys(&self) {
        self.playback_hotkey_suspend.fetch_add(1, Ordering::SeqCst);
        // WAIT FOR USER's own chords drop with the playback pair:
        // they are raw registrations outside the playback slots,
        // and pressing the chord a capture dialog is reading must
        // not end/abort the wait from behind it. Parked tracking
        // lets the last resume re-arm them for the live wait.
        let _ops = self.hotkey_ops.lock();
        self.unregister_playback_chords();
        self.drop_wait_user_chords_locked();
    }

    /// Modal-suspend counterpart: decrement the depth, returning
    /// `true` when the LAST suspend resolved. Does not re-arm the
    /// playback pair by itself — the caller knows whether a live
    /// run / stopped strip still wants the chords and calls
    /// [`Shared::register_playback_hotkeys`] then. Parked WAIT FOR
    /// USER chords DO re-arm here: only the engine knows the wait
    /// is still live, and every caller (main window, launcher,
    /// startup reset) would otherwise strand it. Safe no-op at
    /// depth 0.
    fn resume_playback_hotkeys_suspend(&self) -> bool {
        match self
            .playback_hotkey_suspend
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |depth| {
                depth.checked_sub(1)
            }) {
            Ok(prev) => {
                if prev == 1 {
                    let _ops = self.hotkey_ops.lock();
                    self.rearm_wait_user_chords_locked();
                }
                prev == 1
            }
            Err(_) => false,
        }
    }

    /// Guarded unregister of the tracked playback chords — the
    /// `PlaybackForm_FormClosing` `_hkAbort`/`_hkPause` `Registered`-flag
    /// cleanup. `None` slots (failed registration or already-unregistered
    /// WAIT FOR USER chords) are skipped, so a foreign hotkey squatting
    /// the settings chord is never touched.
    fn unregister_playback_hotkeys(&self) {
        self.unregister_playback_chords();
        // FormClosing also ends the 2 ms timer resolution — the only
        // place a UI run releases it (`finish()` is `StopPlayback`,
        // which keeps the resolution while the stopped strip stays
        // open). Idempotent: the several strip-close sites
        // (`finish_playback`, autoclose, PlayAllThenRecord) share this
        // call, and the launcher's own close path funnels here too.
        self.end_timer_resolution();
    }

    /// Port of `PlaybackEngine.PausePlayWaitForUser`'s engine side —
    /// the UI calls this (via its PlaybackHost impl) to stop mouse polling
    /// during WAIT FOR USER.
    fn stop_mouse_pause_polling(&self) {
        self.mouse_poll_stop.store(true, Ordering::SeqCst);
        self.drop_mouse_move_watch();
    }

    /// Drop the live mouse-move hook watch, if any. The drop joins the
    /// hook pump/dispatcher threads, so it must never run ON the
    /// dispatcher (the move callback only calls `pause()`, which does
    /// not drop the watch — C# likewise keeps its hook installed while
    /// paused and the callback skips moves then).
    fn drop_mouse_move_watch(&self) {
        let watch = self
            .mouse_move_watch
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        drop(watch);
    }

    /// Port of `PlaybackEngine.RestartMousePausePolling`.
    fn restart_mouse_pause_polling(this: &Arc<Self>) {
        if !this.settings_lock().pause_on_mouse || this.is_stopped.load(Ordering::SeqCst) {
            return;
        }
        this.mouse_poll_stop.store(false, Ordering::SeqCst);
        spawn_mouse_poll(this);
    }

    /// Port of `PlaybackEngine.NotifyMouseMove` — fed by the poll thread (or
    /// directly by a UI hook). >4 moves with <50ms gaps pauses playback.
    fn notify_mouse_move(&self) {
        let now = self.host.tick_count();
        self.notify_mouse_move_at(now);
    }

    fn notify_mouse_move_at(&self, now: i64) {
        // C# checks `Settings.PauseOnMouse` inside the mouse-event
        // handler for EVERY event. The poll thread's injected-move-stale
        // branch feeds this method directly (bypassing
        // `notify_mouse_move`), so the gate lives in this single funnel.
        if !self.settings_lock().pause_on_mouse {
            return;
        }
        // Same funnel, same reasoning: the poll loop and the host
        // watch both skip moves while paused/stopped (the specified
        // unhooks the mouse hook then), but a direct feed through
        // `notify_mouse_move` bypassed them — moves during pause
        // kept feeding the counter and re-emitting Paused, and a
        // burst after finish paused a dead run. Gate here so every
        // feed path agrees.
        if self.is_paused.load(Ordering::SeqCst)
            || self.is_stopped.load(Ordering::SeqCst)
            || self.finished.load(Ordering::SeqCst)
        {
            return;
        }
        let last = self.time_of_last_move.swap(now, Ordering::SeqCst);
        let gap = now.wrapping_sub(last);
        let counter = if gap < 50 {
            self.mouse_move_counter.fetch_add(1, Ordering::SeqCst) + 1
        } else {
            self.mouse_move_counter.swap(0, Ordering::SeqCst)
        };
        if counter > 4 {
            self.mouse_move_counter.store(0, Ordering::SeqCst);
            self.pause();
        }
    }

    /// Port of `PlaybackEngine.Finish` — idempotent.
    fn finish(&self) {
        if self.finished.swap(true, Ordering::SeqCst) {
            // Already finished: the tail ran, but retained
            // input-block / held-input releases still get their
            // retry here — `stop()` funnels into `finish()` when
            // the worker is done, and that press must not be
            // dropped while input may still be blocked or a
            // key/button still held. Block first, like the
            // cleanup pass; an empty registry injects nothing.
            self.retry_input_block_release();
            self.release_held_input();
            return;
        }
        // `StopPlayback` sets `IsStopped = true` BEFORE the cleanup
        // (cursor restore, BlockInput, modifier KeyUps) — setting it
        // here keeps a concurrent `stop()` from re-running that
        // cleanup (its `is_stopped.swap` early-return is the specified
        // `if (IsStopped) return` guard).
        self.is_stopped.store(true, Ordering::SeqCst);
        // `StopPlayback` also clears `_bPause`
        // — a pause landing on the LAST command (after the worker's
        // `is_paused` boundary check) used to leave the flag set on a
        // finished run, where `stop()`'s own clear never runs.
        self.is_paused.store(false, Ordering::SeqCst);
        // A run ending mid-WAIT FOR USER (abort/close while the wait
        // loop observes `is_stopped`) must not leave the pause guard
        // armed into the next play.
        self.waiting_for_user.store(false, Ordering::SeqCst);
        self.mouse_poll_stop.store(true, Ordering::SeqCst);
        self.drop_mouse_move_watch();
        self.finish_tail();
    }

    /// `finish()` for WORKER EPILOGUES only. The pause-teardown worker
    /// publishes `worker_completed` BEFORE returning, which lets
    /// `start()` begin a NEW run while this thread is still exiting —
    /// and `start()` resets `is_stopped`/`finished` for that run.
    /// Claiming `finished` here must therefore be atomic with respect
    /// to `start()`'s reset section: both sides take `lifecycle`, and
    /// `start()` bumps `worker_gen` FIRST inside it, so the epilogue's
    /// `worker_gen == gen` re-check under the lock observes a
    /// consistent pre- or post-reset state (the old two independent
    /// atomic loads could straddle the reset: `is_stopped==true` read
    /// before it, `finished==false` after it → `finish()` swapped
    /// `finished`/`is_stopped` back to true and killed the new
    /// worker).
    fn finish_if_current_gen(&self, gen: u64) {
        let proceed = {
            let _lc = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
            if self.worker_gen.load(Ordering::SeqCst) != gen
                || !self.is_stopped.load(Ordering::SeqCst)
            {
                false
            } else if self.finished.swap(true, Ordering::SeqCst) {
                // A concurrent unguarded `finish()` (stop(), worker
                // inner loop) already claimed — don't run the tail twice.
                false
            } else {
                self.is_stopped.store(true, Ordering::SeqCst);
                // Same `_bPause = false` as `finish()`/`stop()` — this
                // claim also ends the run, so a stale pause flag must
                // not survive it. Same for the WAIT FOR USER pause
                // guard.
                self.is_paused.store(false, Ordering::SeqCst);
                self.waiting_for_user.store(false, Ordering::SeqCst);
                self.mouse_poll_stop.store(true, Ordering::SeqCst);
                true
            }
        };
        if proceed {
            // Outside the lifecycle lock: dropping joins hook threads.
            self.drop_mouse_move_watch();
            self.finish_tail();
        }
    }

    /// The post-claim half of `finish()` — `finished` (and
    /// `is_stopped`/`mouse_poll_stop`) is already stored by the caller.
    fn finish_tail(&self) {
        // lastCmdPlayed = document rows played: the flat position
        // minus the PLAY MACRO rows inlined BEFORE it. Subtracting
        // the total imported count (the specified formula) also
        // subtracted children of PLAY MACRO rows after the stop
        // point, so aborting between two PLAY MACROs — or inside
        // the first child — reported 0/negative and the selection
        // restore (`startIdx + lastCmdPlayed - 1`) landed nowhere
        // instead of on the row playback stopped at (the PLAY
        // MACRO row itself when stopping inside its child).
        let curr = self.curr_cmd_number.load(Ordering::SeqCst);
        let imported_before = self
            .loaded_lock()
            .as_ref()
            .map(|l| {
                l.imported_rows[..curr.min(l.imported_rows.len())]
                    .iter()
                    .filter(|&&imported| imported)
                    .count()
            })
            .unwrap_or(0);
        let last_cmd_played = curr.saturating_sub(imported_before) as isize;
        self.last_cmd_played
            .store(last_cmd_played, Ordering::SeqCst);

        // `ProcessCommandChain` ends with `StopPlayback()` on NORMAL
        // completion too — cursor restore, modifier KeyUps and
        // BlockInput(false) are not abort-only. (On the abort path
        // `stop()` already ran them; the single-shot guard makes
        // this pass drain only held input injected since.)
        self.cleanup_input_and_cursor();
        // The run is over: let the machine idle-sleep/lock again.
        // Released BEFORE the `Finished` emit below so a restart
        // queued by a Finished handler re-acquires in its
        // `start_inner` — releasing after the restart block would
        // drop the request under the new run (its acquire is a
        // no-op while the flag is still set).
        self.release_keep_awake();
        // `PlaybackForm` unregisters _hkAbort/_hkPause only in
        // FormClosing — after a finished run they stay live so the pause
        // hotkey can restart playback (`PauseResumePlayback` ->
        // `StartPlayback`). Engine finish is NOT form close: the strip
        // close path (`playback_strip_close` -> `finish_playback` ->
        // `clear_armed_hotkeys`) performs the unregister, matching
        // FormClosing. Headless consumers exit with the process, which
        // releases host hotkey registrations the same way.
        // The compiled runner is the exception: its form auto-closes
        // on finish (no Play-again surface) and the process only
        // exits after the strip tick consumes `Finished`, so a
        // pause press queued before the finish dispatching in that
        // window would restart the completed/aborted macro.
        // Invalidate the chords BEFORE the emit; a Finished-handler
        // restart re-arms them in `start_inner` like any start.
        // Hosts that set `invalidate_chords_on_finish` get the same
        // treatment: their Finished handler decides the strip's
        // fate (autoclose/dispose vs stopped-open re-arm), and a
        // queued press dispatching between the finish and that
        // handler must not act on the completed run either way.
        if self.compiled_runner.load(Ordering::Relaxed)
            || self.invalidate_chords_on_finish.load(Ordering::Relaxed)
        {
            self.unregister_playback_chords();
        }
        let gen_at_finish = self.worker_gen.load(Ordering::SeqCst);
        *self
            .finished_emit_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(std::thread::current().id());
        self.emit(PlaybackEvent::Finished { last_cmd_played });
        *self
            .finished_emit_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        // Execute a restart queued by a Finished handler now that
        // every handler has seen this Finished (event order stays
        // Finished -> StatusChanged for strip state machines).
        // Bypassing liveness is safe here: every `finish()` caller
        // runs either on the worker itself (loop already exited) or
        // only once the worker is done/dead (`stop()`, spawn-error),
        // so no live loop can overlap the successor.
        if self.pending_restart.load(Ordering::SeqCst) {
            // Bind first so the `me` guard drops before `start_inner`
            // — an `if let` scrutinee guard would live through the
            // block and deadlock against `register_playback_hotkeys`
            // re-locking `me` on this same thread.
            let shared = self
                .me
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .upgrade();
            if let Some(shared) = shared {
                // `pending_restart` is cleared by the reset section
                // of whichever start actually begins, so a veto here
                // (the original `start()` still holds `starting`
                // when a fast macro finishes) leaves it set for the
                // retry below instead of losing the restart.
                if !Shared::start_inner(&shared, true, Some(gen_at_finish))
                    && self.pending_restart.load(Ordering::SeqCst)
                {
                    let spawned = std::thread::Builder::new()
                        .name("openrecorder-restart".into())
                        .spawn(move || {
                            let deadline =
                                std::time::Instant::now() + std::time::Duration::from_secs(5);
                            loop {
                                if !shared.pending_restart.load(Ordering::SeqCst)
                                    || shared.worker_gen.load(Ordering::SeqCst) != gen_at_finish
                                    || shared.loaded_lock().is_none()
                                {
                                    // Cancelled by stop(), superseded
                                    // by a manual start, or unloaded.
                                    return;
                                }
                                if Shared::start_inner(&shared, true, Some(gen_at_finish)) {
                                    return;
                                }
                                if std::time::Instant::now() >= deadline {
                                    shared.pending_restart.store(false, Ordering::SeqCst);
                                    crate::err_line!(
                                        "playback: queued restart abandoned (start stayed vetoed)"
                                    );
                                    return;
                                }
                                std::thread::sleep(std::time::Duration::from_millis(2));
                            }
                        });
                    if spawned.is_err() {
                        self.pending_restart.store(false, Ordering::SeqCst);
                        crate::err_line!(
                            "playback: queued restart abandoned (retry thread spawn failed)"
                        );
                    }
                }
            } else {
                self.pending_restart.store(false, Ordering::SeqCst);
            }
        }
        // `PlaybackForm` ends the 2 ms timer resolution only in
        // `FormClosing`, NOT in `StopPlayback` — the stopped form stays
        // open (status "Stopped.", pause hotkey armed for restart) and
        // keeps the resolution until the user closes it. The UI strip
        // close ends it via `unregister_playback_hotkeys`; only the
        // compiled runner ends it here, since it has no strip close
        // and its process exits right after `finish()`.
        // Skip when a queued restart already began a new run — its
        // timer resolution must stay held.
        if self.compiled_runner.load(Ordering::Relaxed)
            && self.worker_gen.load(Ordering::SeqCst) == gen_at_finish
        {
            self.end_timer_resolution();
        }
    }
}

/// The `Shared::start` tail after `time_begin_period` — everything that
/// can panic on a host fault, kept separate so `start()` can run the
/// `finish()` cleanup on unwind without duplicating the sequence.
fn start_after_time_begin(this: &Arc<Shared>, worker_gen: u64) {
    // Ui.RunOnUiThread(() => { }) — kept for compatibility; hosts may marshal.
    this.playback_lock().run_on_ui_thread(Box::new(|| {}));
    let status = this.play_status();
    this.emit(PlaybackEvent::StatusChanged(status));

    // `PlaybackForm_Load`: BlockInput BEFORE the worker thread
    // starts, so the first commands cannot inject in the gap. The
    // specified passes `Settings.BlockInputOnPlayback` UNCONDITIONALLY
    // — `BlockInput(false)` actively unblocks, clearing a stale block
    // left by a crashed/killed run when the setting is off.
    this.apply_block_input(this.block_input_enabled());
    // C# registers the playback hotkeys in `PlaybackForm_Shown`,
    // BEFORE `StartPlayback` spawns the worker — an instant
    // (degenerate) finish must not outrun the registration and
    // leave armed chords nothing will unregister.
    let chords_just_armed = this.register_playback_hotkeys();
    // `StartPlayback` resets `IsStopped`/`_bPause` AFTER the
    // Shown-time registration — a chord pressed in the
    // register→spawn gap is discarded by the reset, not honored.
    // That gap exists ONLY when this call armed chords (first
    // show, or a chord re-armed after WAIT FOR USER / a settings
    // change). On a restart the chords were already armed — C#'s
    // `PlaybackForm_Shown` runs once per form and never
    // re-registers, and its UI-thread hotkey filter cannot
    // interleave inside synchronous `StartPlayback` — so a press
    // landing mid-start must be honored, not erased: skipping
    // this reset keeps `pause()`'s `is_paused`/`block_input(false)`
    // and `stop()`→`finish()`'s `finished` side effects intact.
    if chords_just_armed {
        this.is_paused.store(false, Ordering::SeqCst);
        this.is_stopped.store(false, Ordering::SeqCst);
    }
    spawn_worker_claimed(this, worker_gen);
    this.has_started.store(true, Ordering::SeqCst);
    if this.settings_lock().pause_on_mouse {
        this.mouse_poll_stop.store(false, Ordering::SeqCst);
        spawn_mouse_poll(this);
    }
}

/// Spawn the worker with `starting` already claimed by the caller and
/// `gen` already bumped by the caller (`start()` bumps inside its
/// `lifecycle` reset section; `resume()` bumps right before calling —
/// see `worker_gen`).
fn spawn_worker_claimed(this: &Arc<Shared>, gen: u64) {
    // `worker_alive()` must report the worker as alive from the moment
    // the spawn is attempted — not only once the `JoinHandle` is
    // stored. `stop()` landing in that gap would otherwise see
    // `worker_done()==false && !worker_alive()` and run `finish()`
    // while the new worker is already live.
    this.worker_spawning.store(true, Ordering::SeqCst);
    // Drop guard covers a `thread::spawn` panic: without it
    // `worker_spawning` would wedge `worker_alive()` true forever.
    let _spawning_guard = SpawningGuard {
        flag: &this.worker_spawning,
    };
    let spawned = std::thread::Builder::new()
        .name("openrecorder-playback".into())
        .spawn({
            let this = this.clone();
            move || worker_main(this, gen)
        });
    match spawned {
        Ok(handle) => {
            *this.worker_lock() = Some(handle);
        }
        Err(_) => {
            // Couldn't spawn — don't leave the engine pretending to play.
            // Clear `worker_spawning` BEFORE `finish()`: a `Finished`
            // handler that restarts via `start()` must not be vetoed by
            // a phantom live worker.
            this.worker_spawning.store(false, Ordering::SeqCst);
            this.finish();
            // No worker with this generation exists to publish its
            // completion — mark it here or `worker_done()` stays
            // false forever (harmless for the liveness guards, which
            // also require `worker_alive`, but untruthful).
            this.worker_completed.fetch_max(gen, Ordering::SeqCst);
        }
    }
    // `starting` stays claimed until the CALLER releases it —
    // `Shared::start`/`resume` hold it across their whole sequences.
}

/// Releases `worker_spawning` on drop — including a panic inside
/// `thread::Builder::spawn`.
struct SpawningGuard<'a> {
    flag: &'a AtomicBool,
}

impl Drop for SpawningGuard<'_> {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::SeqCst);
    }
}

/// Releases the `starting` claim on drop — including panic paths, so a
/// fault mid-start (host call, event handler, hotkey registration)
/// can't wedge the engine with `starting == true` forever.
struct StartingGuard<'a> {
    flag: &'a AtomicBool,
}

impl Drop for StartingGuard<'_> {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::SeqCst);
    }
}

fn spawn_mouse_poll(this: &Arc<Shared>) {
    let gen = this.mouse_poll_gen.fetch_add(1, Ordering::SeqCst) + 1;
    // Prefer the host's event-driven mouse-move watch (Windows LL hook,
    // the specified `SystemHook` specified): per-event counting sees sub-15 ms
    // move bursts the cursor poll coalesces, and injected moves are
    // filtered by the backend instead of the poll's grace window. The
    // previous generation's watch drops FIRST — the Windows hook slot
    // is single-occupancy, so installing over a live watch would fail
    // and silently degrade to polling.
    this.drop_mouse_move_watch();
    let weak = Arc::downgrade(this);
    let watch = this.host.watch_mouse_moves(Box::new(move |tick_ms| {
        let Some(shared) = weak.upgrade() else {
            return;
        };
        // Stale generation / stopped / paused: C# uninstalls the hook
        // at those points, so moves then must not feed the counter.
        if shared.mouse_poll_gen.load(Ordering::SeqCst) != gen
            || shared.mouse_poll_stop.load(Ordering::SeqCst)
            || shared.is_stopped.load(Ordering::SeqCst)
            || shared.is_paused.load(Ordering::SeqCst)
        {
            return;
        }
        shared.notify_mouse_move_at(tick_ms);
    }));
    if let Some(watch) = watch {
        *this
            .mouse_move_watch
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(watch);
        // A stop/finish landing between install and store already ran
        // its drop against an empty slot — re-check and drop here so
        // the hook slot never stays occupied past the run.
        if this.mouse_poll_gen.load(Ordering::SeqCst) != gen
            || this.mouse_poll_stop.load(Ordering::SeqCst)
            || this.is_stopped.load(Ordering::SeqCst)
        {
            this.drop_mouse_move_watch();
        }
        return;
    }
    let _ = std::thread::Builder::new()
        .name("openrecorder-mouse-poll".into())
        .spawn({
            let this = this.clone();
            move || mouse_poll_main(this, gen)
        });
    // Poll-thread spawn failure is non-fatal: playback continues, the
    // pause-on-mouse feature is just absent (C# would throw on Thread.Start;
    // degrading silently is safer for a background feature).
}

/// Port of `PlaybackEngine.ProcessCommandChain` — runs on the worker thread.
fn worker_main(this: Arc<Shared>, gen: u64) {
    // A panic OUTSIDE the per-command `catch_unwind` (event handlers,
    // `emit`, `finish` internals, `pause_execution`) would kill the
    // worker with no `Finished` event and no message, wedging the
    // engine until `stop()`. Run `finish()` on any escape so cleanup
    // (hotkey release isn't needed — they persist; block-input/cursor
    // restore is) still happens. C# would crash the whole process here;
    // finishing is the never-crash-policy equivalent.
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        worker_main_inner(this.clone(), gen)
    }));
    // Every exit kind — normal finish, abort, pause-teardown, panic —
    // means the worker loop is done. `JoinHandle::is_finished()` only
    // flips at thread teardown; without this a `resume()`/`start()` in
    // the gap could misread a dead worker as alive (or vice versa).
    match result {
        Err(_) => {
            // Run finish() BEFORE marking the worker done: finish() does
            // cursor restore / block_input(false) / modifier KeyUps /
            // Finished emit and can take time — a restart in that window
            // must still observe a live worker or the liveness guard would
            // spawn a second worker that this finish() then kills.
            // (The pause-exit path stores `worker_done` itself inside
            // worker_main_inner before returning, so this store is only
            // reached by non-pause exits.)
            // `finish()` itself can panic on a host failure — a second
            // fault must not kill the worker before `Finished` is
            // emitted, or headless `rx.recv()` waits wedge forever.
            if let Err(e) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                this.finish();
            })) {
                crate::err_line!(
                    "playback worker: finish() panicked in recovery path: {:?}",
                    e
                );
            }
        }
        Ok(()) => {
            // Pause-exit that raced `stop()`: the worker saw `is_paused`,
            // stored `worker_done` and returned Ok, while `stop()` saw a
            // live worker and skipped `finish()` — without this the run
            // would end `is_stopped` with `Finished` never emitted (strip
            // stuck "Paused.", hotkeys never re-armed). A normal
            // completion already called `finish()` inside the loop, so
            // `finished` gates this to exactly the missed case.
            // `finish_if_current_gen` adds the generation guard: this
            // worker already published `worker_completed`, so a
            // `start()` may have begun a NEW run (resetting
            // `is_stopped`/`finished`) while this thread was still
            // exiting — an ungated `finish()` would then kill the
            // successor.
            if let Err(e) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                this.finish_if_current_gen(gen);
            })) {
                crate::err_line!(
                    "playback worker: finish() panicked in stop-race path: {:?}",
                    e
                );
            }
        }
    }
    mark_worker_done(&this, gen);
}

/// Publish this generation's completion. `fetch_max` is a single
/// atomic RMW — a stale worker's late epilogue can only raise
/// `worker_completed` to its OWN (older) generation, which
/// `worker_done()` still reads as "current worker alive" once a
/// successor has spawned. The earlier check-then-store (`load gen` →
/// `store done`) left a preemption window where the stale store
/// landed after the successor's spawn and wedged every liveness
/// guard.
fn mark_worker_done(this: &Shared, gen: u64) {
    this.worker_completed.fetch_max(gen, Ordering::SeqCst);
}

fn worker_main_inner(this: Arc<Shared>, gen: u64) {
    // Snapshot the loaded commands once per worker spawn. Resume spawns a
    // new worker which re-snapshots — identical data, `curr` persists via
    // the shared atomic.
    let loaded = match this.loaded_lock().clone() {
        Some(l) => l,
        None => {
            this.finish();
            return;
        }
    };
    let cmd_len = loaded.commands.len();
    // Persists across outer passes so `NumberOfPlaybacks == 0` over a
    // one-command macro is throttled the same as an in-macro GOTO loop.
    let mut spin_guard = SpinGuard::new();
    if cmd_len == 0 {
        // `ProcessCommandChain`'s OUTER playback-count loop is NOT
        // skipped for an empty command list: it emits one
        // `lblPlayCount` update per pass for finite X-times, then
        // `StopPlayback` → `PlaybackFinished(0)`. `NumberOfPlaybacks
        // == 0` (infinite) would spin forever emitting updates in C#
        // — this implementation keeps the instant finish there (documented
        // divergence; reproducing a hang is deliberately avoided).
        let num_playbacks = this.number_of_playbacks();
        if num_playbacks > 0 {
            let mut count = this.count_playbacks.load(Ordering::SeqCst);
            // `ProcessCommandChain` re-reads `Settings.NumberOfPlaybacks`
            // live in BOTH the outer `while` condition
            // and the pass-wrap `if` (:220); with an empty command list the
            // inner loop never runs, so each outer iteration is one
            // lblPlayCount emit + `_countPlaybacks++` gated on the live read.
            loop {
                let n = this.number_of_playbacks();
                if (count >= i64::from(n) && n != 0) || this.is_stopped.load(Ordering::SeqCst) {
                    break;
                }
                this.emit(PlaybackEvent::IterationChanged {
                    iteration: (count + 1) as usize,
                    total_playbacks: n,
                });
                count += 1;
                this.count_playbacks.store(count, Ordering::SeqCst);
                // A huge finite X-times over an empty list would
                // otherwise spin emitting IterationChanged.
                spin_guard.tick();
            }
        }
        this.finish();
        return;
    }

    let mut curr = this.curr_cmd_number.load(Ordering::SeqCst);
    let mut count = this.count_playbacks.load(Ordering::SeqCst);

    loop {
        // while ((_countPlaybacks < N || N == 0) && !IsStopped)
        // `PlaybackForm.ProcessCommandChain` reads the STATIC
        // `Settings.NumberOfPlaybacks` live at EVERY while-condition
        // check, inside the `lblPlayCount` Invoke
        // (:187-190), and AGAIN at the pass-wrap `if` (:220). This implementation
        // reads it live here for the loop bound / `IterationChanged`
        // payload (matching the Invoke's timing) and once more at the
        // wrap decision below — see
        // `number_of_playbacks_change_mid_pass_replays_commands`.
        let num_playbacks = this.number_of_playbacks();
        if (count >= i64::from(num_playbacks) && num_playbacks != 0)
            || this.is_stopped.load(Ordering::SeqCst)
        {
            break;
        }

        this.emit(PlaybackEvent::IterationChanged {
            iteration: (count + 1) as usize,
            total_playbacks: num_playbacks,
        });
        // Ui.RunOnUiThread(() => { }) per outer iteration (behaviour compatibility).
        this.playback_lock().run_on_ui_thread(Box::new(|| {}));

        while curr < cmd_len {
            if this.is_stopped.load(Ordering::SeqCst) {
                this.finish();
                return;
            }
            // _bPause -> the thread EXITS; Resume() spawns a new one.
            if this.is_paused.load(Ordering::SeqCst) {
                // Mark the loop done BEFORE returning: `is_finished()`
                // only flips at thread teardown, and `resume()` must not
                // mistake that window for a live worker.
                mark_worker_done(&this, gen);
                // Resume race: this worker loaded `is_paused == true`
                // and was preempted before marking done, while
                // `resume()` ran its whole sequence, saw a live
                // not-done worker, and spawned nothing. The run
                // would stall forever (not paused, not stopped, no
                // worker, no Finished). If resume already cleared
                // the flag, spawn the successor here — unless resume
                // is still mid-sequence (it holds `starting`, and its
                // own check will see this worker done and spawn) or
                // it already spawned one (generation moved on).
                if this.worker_gen.load(Ordering::SeqCst) == gen
                    && !this.is_paused.load(Ordering::SeqCst)
                    && !this.is_stopped.load(Ordering::SeqCst)
                    && !this.finished.load(Ordering::SeqCst)
                    && !this.starting.swap(true, Ordering::SeqCst)
                {
                    let _starting_guard = StartingGuard {
                        flag: &this.starting,
                    };
                    if this.worker_gen.load(Ordering::SeqCst) == gen
                        && !this.is_paused.load(Ordering::SeqCst)
                        && !this.is_stopped.load(Ordering::SeqCst)
                    {
                        let successor = this.worker_gen.fetch_add(1, Ordering::SeqCst) + 1;
                        spawn_worker_claimed(&this, successor);
                    }
                }
                return;
            }

            // FIRST screen command of the whole playback is preceded by
            // PauseExecution(300) — C# passes no playback host, so the
            // specified delay itself does NOT check the stop flag.
            if !this.first_screen_pause_done.load(Ordering::SeqCst) {
                // C# checks concrete command types here — `screen_search()`
                // is the trait-level equivalent (the IF screen commands all
                // report kind()==If for flow bookkeeping).
                let is_screen = loaded
                    .commands
                    .get(curr)
                    .map(|c| c.lock().unwrap_or_else(|e| e.into_inner()).screen_search())
                    .unwrap_or(false);
                if is_screen {
                    this.first_screen_pause_done
                        .store(true, Ordering::SeqCst);
                    // Sleep in <=50 ms slices observing stop/pause:
                    // this delay sits AFTER the boundary checks above,
                    // so an uninterruptible 300 ms made an abort
                    // landing inside it wait out the whole delay, and
                    // a pause landing inside it let the screen command
                    // execute behind the "Paused" status before the
                    // next boundary parked (the same hole the WAIT
                    // entry freezes close). Breaking early on pause
                    // forfeits the rest of the settle delay — the
                    // pause itself gives the screen longer to settle,
                    // and `first_screen_pause_done` keeps resume from
                    // re-paying it.
                    let deadline = std::time::Instant::now() + Duration::from_millis(300);
                    while !this.is_stopped.load(Ordering::SeqCst)
                        && !this.is_paused.load(Ordering::SeqCst)
                    {
                        let remaining =
                            deadline.saturating_duration_since(std::time::Instant::now());
                        if remaining.is_zero() {
                            break;
                        }
                        std::thread::sleep(remaining.min(Duration::from_millis(50)));
                    }
                    // `ProcessCommand(evt)` re-checks `!IsStopped`
                    // after `Application.DoEvents()` immediately before
                    // `evt.ProcessCommand()` — an abort landing inside
                    // the 300 ms delay skips the screen command, but
                    // `_currCmdNumber++` and the IsStopped→StopPlayback
                    // return still run (count_playbacks NOT incremented).
                    if this.is_stopped.load(Ordering::SeqCst) {
                        curr += 1;
                        this.curr_cmd_number.store(curr, Ordering::SeqCst);
                        this.finish();
                        return;
                    }
                    if this.is_paused.load(Ordering::SeqCst) {
                        // Park before the screen command: `curr` (and
                        // `curr_cmd_number`) still point at it, so the
                        // boundary check at the loop top exits this
                        // worker and resume re-runs from here.
                        continue;
                    }
                }
            }

            // DIVERGENCE (documented): the reference C#
            // `PlaybackForm.ProcessCommand` has NO try/catch, but the
            // verified reference implementation wraps ProcessCommand in try/catch,
            // shows "Error executing command" and CONTINUES. Rust
            // catches panics/errors and does the same — matching the
            // reference, strictly more robust than the specified behaviour.
            // Settings is cloned per command rather than locked for the whole
            // process() call: DELAY/WAIT commands sleep inside process() and
            // holding the mutex would stall pause()/pause_status() on the UI
            // thread for the sleep's duration. A per-command snapshot is
            // close enough to the specified's live static Settings.
            let settings = this.settings_lock().clone();
            // `Err` carries the message plus, for a panicking IF/ELSE,
            // the structural skip target (see the catch below).
            let outcome: Result<Option<usize>, (String, Option<usize>)> = {
                // The PlatformHost needs no proxy or guard: commands get
                // `&dyn PlatformHost` straight from the shared `Arc`, and
                // every method takes `&self` — DELAY/WAIT sleeps inside
                // `process()` can't starve the mouse-poll thread.
                // `repeaters` stays a real guard: it must be `&mut Vec` for
                // the whole call and is only ever touched by this worker.
                let mut playback = PlaybackProxy {
                    inner: &this.playback,
                    engine_stopped: &this.is_stopped,
                    platform: &*this.host,
                    shared: &this,
                };
                let mut repeaters = this.repeaters_lock();
                let mut cmd = loaded
                    .commands
                    .get(curr)
                    .map(|c| c.lock().unwrap_or_else(|e| e.into_inner()));
                match cmd.as_mut() {
                    Some(cmd) => {
                        let cmd_name = cmd.command_name();
                        let own_kind = cmd.kind();
                        let own_mouse_event_code = cmd.mouse_event_code();
                        let mut ctx = CommandContext {
                            index: curr,
                            commands: loaded.commands.as_slice(),
                            label_commands: &loaded.label_commands,
                            repeaters: &mut repeaters,
                            host: &*this.host,
                            playback: &mut playback,
                            settings: &settings,
                            own_kind,
                            own_mouse_event_code,
                            compiled_runner: this.compiled_runner.load(Ordering::Relaxed),
                            structure: Some(&loaded.structure),
                        };
                        match catch_unwind(AssertUnwindSafe(|| cmd.process(&mut ctx))) {
                            Ok(jump) => Ok(jump),
                            Err(payload) => {
                                // A panicking IF condition was never
                                // evaluated, so falling through to
                                // `curr + 1` would run the gated body
                                // as if it were true. Report the error
                                // and take the ELSE branch instead —
                                // the rule the individually-hardened IF
                                // commands apply to their known error
                                // conditions, extended to host faults
                                // (e.g. a window-enumeration throw
                                // behind IF WINDOW EXISTS). A panicking
                                // ELSE likewise skips to its ENDIF
                                // rather than entering the else body.
                                let error_jump = match own_kind {
                                    CommandKind::If => Some(skip_to_else_or_endif(&mut ctx)),
                                    CommandKind::Else => Some(skip_to_endif(&mut ctx)),
                                    _ => None,
                                };
                                Err((
                                    format!(
                                        "Error executing command '{}':\n{}",
                                        cmd_name,
                                        panic_message(&payload)
                                    ),
                                    error_jump,
                                ))
                            }
                        }
                    }
                    // Index out of range can't happen (curr < cmd_len), but
                    // stay total like the specified's catch-all.
                    None => Err((
                        format!("Error executing command '{}':\nindex out of range", curr),
                        None,
                    )),
                }
            };

            match outcome {
                // `ProcessCommand` evaluates `!IsStopped` BEFORE
                // `evt.ProcessCommand()` — an abort landing mid-command
                // still applies the returned jump (`_currCmdNumber =
                // num.Value` is inside the already-passed check), then
                // `_currCmdNumber++` runs. The boundary check above
                // already gated entry, so apply unconditionally.
                Ok(Some(jump)) => {
                    curr = jump;
                }
                Ok(None) => {}
                Err((message, error_jump)) => {
                    // A panic that unwound past a claimed WAIT FOR
                    // USER bracket left its teardown standing
                    // (dead playback chords, pause requests
                    // dropped); restore it before the error dialog
                    // so abort/pause work while it is up and for
                    // the rest of the run.
                    Shared::recover_wait_for_user_bracket(&this);
                    this.playback_lock().show_message(&message);
                    if let Some(jump) = error_jump {
                        curr = jump;
                    }
                }
            }
            curr += 1;
            this.curr_cmd_number.store(curr, Ordering::SeqCst);
            // C# calls `SetProgeressBar()` unconditionally after
            // `_currCmdNumber++`, but the method early-returns on
            // `IsStopped` — on the abort path the progress update is
            // suppressed, so only emit when still running.
            if !this.is_stopped.load(Ordering::SeqCst) {
                this.emit(PlaybackEvent::ProgressChanged {
                    current: curr,
                    total: cmd_len,
                });
            }
            if this.is_stopped.load(Ordering::SeqCst) {
                this.finish();
                return;
            }
            spin_guard.tick();
        }

        count += 1;
        this.count_playbacks.store(count, Ordering::SeqCst);
        // C# re-reads `Settings.NumberOfPlaybacks` live HERE too
        // (the specification `_countPlaybacks < Settings.NumberOfPlaybacks
        // || Settings.NumberOfPlaybacks == 0` decides `_currCmdNumber = 0`).
        // Re-reading at the wrap — not reusing the pass-top snapshot — is
        // what makes a mid-pass settings change take effect on THIS wrap:
        // raising 1 -> 2 during pass 1 resets `curr` immediately so pass 2
        // replays the commands (no phantom empty pass), matching the specified.
        let wrap_num_playbacks = this.number_of_playbacks();
        if count < i64::from(wrap_num_playbacks) || wrap_num_playbacks == 0 {
            curr = 0;
            this.curr_cmd_number.store(0, Ordering::SeqCst);
            // A fresh pass starts with a fresh repeater stack, like
            // `start()`: a well-formed macro ends the pass with an
            // empty stack, and entries left by crossing/unterminated
            // REPEAT structure must not leak into the next pass
            // (observable via IF ITERATION, accumulating a sibling
            // entry per pass when NumberOfPlaybacks is 0/infinite).
            this.repeaters_lock().clear();
        }
    }

    this.finish();
}

/// Port of `PlaybackEngine.MousePollLoop` — 15ms cursor polling feeding
/// `notify_mouse_move`. Moves are ignored while paused (the specified unhooks the
/// mouse hook during pause) and within [`INJECTED_MOVE_GRACE_MS`] of input
/// the playback injected itself.
fn mouse_poll_main(this: Arc<Shared>, gen: u64) {
    // A panicking host call would silently kill pause-on-mouse while
    // playback continues — contain it like the worker's outer catch.
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| mouse_poll_loop(&this, gen)));
}

fn mouse_poll_loop(this: &Shared, gen: u64) {
    let host = &*this.host;
    let mut last = host.get_cursor_pos();
    while !this.mouse_poll_stop.load(Ordering::SeqCst)
        && !this.is_stopped.load(Ordering::SeqCst)
        && this.mouse_poll_gen.load(Ordering::SeqCst) == gen
    {
        std::thread::sleep(Duration::from_millis(15));
        let cur = host.get_cursor_pos();
        let (Some(cur), Some(last_pos)) = (cur, last) else {
            last = cur;
            continue;
        };
        // Specified unhooks the mouse hook while paused: moves during pause
        // must not feed the pause-on-mouse counter.
        if this.is_paused.load(Ordering::SeqCst) {
            last = Some(cur);
            continue;
        }
        if cur != last_pos {
            last = Some(cur);
            // Ignore moves caused by our own injected input.
            let injected = host.last_injected_input_ms();
            if injected != 0 {
                let now = host.tick_count();
                if now.wrapping_sub(injected) < INJECTED_MOVE_GRACE_MS {
                    continue;
                }
                this.notify_mouse_move_at(now);
            } else {
                this.notify_mouse_move();
            }
        }
    }
}

/// Extract a printable message from a `catch_unwind` payload (String or
/// &str panic payloads; anything else reports "unknown panic").
fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic".to_string()
    }
}

/// Subscriber callback for [`PlaybackEvent`]s.
type PlaybackEventHandler = Arc<dyn Fn(PlaybackEvent) + Send + Sync>;

/// Port of `PlaybackEngine` — see module docs for the threading model.
///
/// Cheap to clone semantically: all state lives in `Arc<Shared>`, so the
/// engine handle can be moved between UI threads freely (`Send + Sync`).
pub struct PlaybackEngine {
    shared: Arc<Shared>,
}

impl Drop for PlaybackEngine {
    /// Dropping the handle abandons the run. A paused run keeps
    /// held input for a resume that can now never come, and a
    /// stopped/finished run may still hold entries whose cleanup
    /// release failed — run the stop cleanup (held-input release
    /// included) instead of leaving keys/buttons physically down.
    /// No `Finished` is emitted: handlers must not re-enter (and
    /// possibly restart) during teardown; the worker, if one is
    /// still finishing a command, observes `is_stopped` at its
    /// next boundary and its finish drain releases anything it
    /// injected after this pass, exactly like `stop()`.
    ///
    /// A run still playing normally is left alone — the worker
    /// owns cleanup at finish, and releasing its held input here
    /// would yank a chord/drag out from under the macro. A
    /// `start`/`resume` in flight on another thread likewise owns
    /// the state (it releases leftovers / continues the chord).
    /// `abandoned` is set either way so a later hotkey `pause()`
    /// cannot park the ownerless run with input held.
    fn drop(&mut self) {
        let shared = &self.shared;
        // Snapshot under `pause_gate`: `pause()` checks
        // `abandoned` and sets `is_paused` under the same gate, so
        // a pause racing this drop either lands first (seen here
        // as paused, cleaned up) or sees `abandoned` and drops
        // its request.
        let cleanup = {
            let _gate = shared.pause_gate.lock().unwrap_or_else(|e| e.into_inner());
            shared.abandoned.store(true, Ordering::SeqCst);
            !shared.starting.load(Ordering::SeqCst)
                && (shared.is_paused.load(Ordering::SeqCst)
                    || shared.is_stopped.load(Ordering::SeqCst)
                    || shared.finished.load(Ordering::SeqCst)
                    // A first start that faulted before
                    // `has_started` (and possibly before its
                    // finish cleanup) can retain a failed
                    // release / pending input-block release
                    // with none of the flags above set; with
                    // no start in flight there is no live
                    // worker to own it, so the drop is the
                    // last retry, like `stop()`'s never-played
                    // arm. A never-started engine with nothing
                    // retained still injects nothing (the
                    // held/block check below).
                    || !shared.has_started.load(Ordering::SeqCst))
                && (!shared
                    .held_input
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_empty()
                    // A pending input-block release (cleanup
                    // unblock failed) is held state too: dropping
                    // the handle must retry it even when no
                    // key/button is held.
                    || shared.input_block_held.load(Ordering::SeqCst))
        };
        if !cleanup {
            return;
        }
        shared.pending_restart.store(false, Ordering::SeqCst);
        shared.is_stopped.store(true, Ordering::SeqCst);
        shared.is_paused.store(false, Ordering::SeqCst);
        // Host calls inside are panic-contained per call
        // (`quiet`/`release_held_input`), so this cannot unwind
        // out of drop; the held-input lock is never held across
        // them, so no deadlock against the worker noting input.
        shared.cleanup_input_and_cursor();
    }
}

impl PlaybackEngine {
    pub fn new(
        host: Box<dyn PlatformHost>,
        playback: Box<dyn PlaybackHost>,
        settings: Settings,
    ) -> Self {
        Self::build(Arc::from(host), playback, settings)
    }

    /// [`PlaybackEngine::new`] variant taking an already-shared host — the
    /// hotkey macro launcher registers its hotkeys through the same
    /// backend instance the engine plays through (the macOS backend keeps
    /// per-instance hotkey dispatch state, so two `MacosHost`s would not
    /// share registrations).
    pub fn new_shared(
        host: Arc<dyn PlatformHost>,
        playback: Box<dyn PlaybackHost>,
        settings: Settings,
    ) -> Self {
        Self::build(host, playback, settings)
    }

    fn build(
        host: Arc<dyn PlatformHost>,
        playback: Box<dyn PlaybackHost>,
        settings: Settings,
    ) -> Self {
        let shared = Arc::new(Shared {
            host,
            playback: Mutex::new(playback),
            held_input: Mutex::new(HeldInput::default()),
            interrupt_cleanup: Mutex::new(None),
            settings: Mutex::new(settings),
            loaded: Mutex::new(None),
            pending_loaded: Mutex::new(None),
            is_stopped: AtomicBool::new(false),
            is_paused: AtomicBool::new(false),
            abandoned: AtomicBool::new(false),
            waiting_for_user: AtomicBool::new(false),
            pause_gate: Mutex::new(()),
            finished: AtomicBool::new(false),
            finished_emit_thread: Mutex::new(None),
            pending_restart: AtomicBool::new(false),
            has_started: AtomicBool::new(false),
            curr_cmd_number: AtomicUsize::new(0),
            count_playbacks: AtomicI64::new(0),
            first_screen_pause_done: AtomicBool::new(false),
            input_cleanup_done: AtomicBool::new(false),
            input_block_held: AtomicBool::new(false),
            last_cmd_played: AtomicIsize::new(0),
            dont_restore_mouse_position: AtomicBool::new(false),
            orig_mouse_pos: Mutex::new(None),
            compiled_runner: AtomicBool::new(false),
            invalidate_chords_on_finish: AtomicBool::new(false),
            timer_resolution_held: AtomicBool::new(false),
            keep_awake_held: AtomicBool::new(false),
            repeaters: Mutex::new(Vec::new()),
            playback_abort_chord: Mutex::new(None),
            playback_pause_chord: Mutex::new(None),
            playback_abort_gen: AtomicU64::new(0),
            playback_pause_gen: AtomicU64::new(0),
            hotkey_ops: ReentrantMutex::new(),
            playback_hotkey_suspend: AtomicU64::new(0),
            wait_user_chords: Mutex::new(None),
            wait_user_gen: AtomicU64::new(0),
            lifecycle: Mutex::new(()),
            worker_spawning: AtomicBool::new(false),
            worker: Mutex::new(None),
            worker_gen: AtomicU64::new(0),
            worker_completed: AtomicU64::new(0),
            starting: AtomicBool::new(false),
            mouse_poll_stop: AtomicBool::new(true),
            mouse_poll_gen: AtomicU64::new(0),
            mouse_move_watch: Mutex::new(None),
            mouse_move_counter: AtomicI64::new(0),
            time_of_last_move: AtomicI64::new(0),
            event_handlers: Mutex::new(Vec::new()),
            me: Mutex::new(Weak::new()),
        });
        // Install the self weak-ref used by hotkey callbacks.
        *shared.me.lock().unwrap_or_else(|e| e.into_inner()) = Arc::downgrade(&shared);
        // Register interrupt cleanup (held input / input block must
        // not survive a SIGINT/SIGTERM/console-close; see
        // `interrupt`). The closure holds only a Weak so it never
        // keeps the engine alive.
        let weak = Arc::downgrade(&shared);
        let cleanup: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            if let Some(shared) = weak.upgrade() {
                shared.interrupt_cleanup();
            }
        });
        crate::interrupt::register_cleanup(Arc::clone(&cleanup));
        *shared
            .interrupt_cleanup
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(cleanup);
        Self { shared }
    }

    // ---------- command source ----------

    /// Port of setting `PlaybackEngine.Commands` from a
    /// `MacroCommandsCollection`: snapshots the command list, the LABEL map
    /// and the imported-row flags (used for `last_cmd_played`).
    ///
    /// The snapshot takes effect at the next `start()`: loading
    /// while a run is live or paused neither blocks on nor
    /// disturbs that run (its commands, position and REPEAT
    /// counters stay intact for resume), and the new source
    /// starts with an empty repeater stack because `start()`
    /// clears it — see `pending_loaded`.
    pub fn load_collection(&self, collection: &MacroCommandsCollection) {
        let commands = collection.commands().to_vec();
        let structure = Arc::new(StructureIndex::build(&commands));
        *self
            .shared
            .pending_loaded
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(LoadedCommands {
            commands,
            structure,
            label_commands: collection.label_commands().clone(),
            imported_rows: collection.imported_rows().to_vec(),
        });
    }

    /// Load a raw command slice (selection / from-cursor / to-cursor play).
    /// The LABEL map is rebuilt from the commands' `label_name()`s with
    /// first-wins semantics, matching `MacroCommandsCollection.Add`.
    /// Like [`Self::load_collection`], the snapshot takes effect
    /// at the next `start()`.
    pub fn load_commands(&self, commands: Vec<SharedCommand>) {
        let mut label_commands = HashMap::new();
        for (index, command) in commands.iter().enumerate() {
            let name = command
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .label_name()
                .map(str::to_string);
            if let Some(name) = name {
                label_commands.entry(name).or_insert(index);
            }
        }
        let structure = Arc::new(StructureIndex::build(&commands));
        let imported_rows = vec![false; commands.len()];
        *self
            .shared
            .pending_loaded
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(LoadedCommands {
            commands,
            structure,
            label_commands,
            imported_rows,
        });
    }

    /// Mark this engine as playing a compiled exe's payload — the
    /// `extp.etl` template build, whose command semantics differ from
    /// the recorder app in a few places (currently `TYPE ENVIRONMENT`
    /// treats the env var's value as a date-format string).
    pub fn set_compiled_runner(&self, on: bool) {
        self.shared.compiled_runner.store(on, Ordering::Relaxed);
    }

    /// Invalidate the playback abort/pause chords at finish,
    /// before the `Finished` emit, instead of leaving them armed
    /// across it. For hosts whose Finished handler decides the
    /// strip's fate: an autoclose/dispose handler then has no
    /// window where a pause press queued during the run can
    /// dispatch and restart the completed macro, and a
    /// stopped-strip handler re-arms the chords itself
    /// ([`PlaybackEngine::register_playback_hotkeys`]) so a fresh
    /// press keeps the Play-again restart while the queued one
    /// is dropped.
    pub fn set_invalidate_playback_chords_on_finish(&self, on: bool) {
        self.shared
            .invalidate_chords_on_finish
            .store(on, Ordering::Relaxed);
    }

    // ---------- transport ----------

    /// Port of `PlaybackEngine.Start`.
    pub fn start(&self) {
        Shared::start(&self.shared);
    }
    /// Port of `PlaybackEngine.Stop`.
    pub fn stop(&self) {
        self.shared.stop();
    }
    /// Port of `PlaybackEngine.Pause`.
    pub fn pause(&self) {
        self.shared.pause();
    }
    /// Port of `PlaybackEngine.Resume`.
    pub fn resume(&self) {
        Shared::resume(&self.shared);
    }
    /// Port of `PlaybackEngine.PauseResume` (the pause hotkey action).
    pub fn pause_resume(&self) {
        Shared::pause_resume(&self.shared);
    }
    /// Port of `PlaybackEngine.RegisterPlaybackHotkeys`.
    pub fn register_playback_hotkeys(&self) {
        self.shared.register_playback_hotkeys();
    }
    /// Guarded unregister of the tracked playback chords — the
    /// `PlaybackForm_FormClosing` cleanup the launcher needs since it
    /// has no strip-close path of its own. Also releases the 2 ms
    /// timer resolution held since `start()` (C# ends it only in
    /// `FormClosing`, never in `StopPlayback`); the compiled runner
    /// ends it in `finish()` instead, so this is a no-op there.
    pub fn unregister_playback_hotkeys(&self) {
        self.shared.unregister_playback_hotkeys();
    }
    /// Modal-dialog suspend of the playback abort/pause chords —
    /// depth-counted; while suspended every
    /// [`PlaybackEngine::register_playback_hotkeys`] (WAIT FOR USER
    /// resume tail, playback start, stopped-strip restore) refuses
    /// to arm, so the chords cannot resurrect under the dialog.
    /// Pair each call with
    /// [`PlaybackEngine::resume_playback_hotkeys_suspend`].
    pub fn suspend_playback_hotkeys(&self) {
        self.shared.suspend_playback_hotkeys();
    }
    /// Decrement the modal suspend depth; `true` when the last
    /// suspend resolved. Does not re-arm by itself — call
    /// [`PlaybackEngine::register_playback_hotkeys`] after a `true`
    /// when a live run / stopped strip still wants the chords.
    pub fn resume_playback_hotkeys_suspend(&self) -> bool {
        self.shared.resume_playback_hotkeys_suspend()
    }
    /// `true` while a modal suspend holds the playback chords down.
    pub fn playback_hotkeys_suspended(&self) -> bool {
        self.shared.playback_hotkey_suspend.load(Ordering::SeqCst) > 0
    }
    /// Port of `PlaybackEngine.StopMousePausePolling` — the UI calls this
    /// from its `PlaybackHost::pause_play_wait_for_user` implementation.
    pub fn stop_mouse_pause_polling(&self) {
        self.shared.stop_mouse_pause_polling();
    }
    /// Port of `PlaybackEngine.RestartMousePausePolling`.
    pub fn restart_mouse_pause_polling(&self) {
        Shared::restart_mouse_pause_polling(&self.shared);
    }
    /// Port of `PlaybackEngine.NotifyMouseMove`.
    pub fn notify_mouse_move(&self) {
        self.shared.notify_mouse_move();
    }

    // ---------- state ----------

    /// `IsStopped`.
    pub fn is_stopped(&self) -> bool {
        self.shared.is_stopped.load(Ordering::SeqCst)
    }
    /// `IsPaused`.
    pub fn is_paused(&self) -> bool {
        self.shared.is_paused.load(Ordering::SeqCst)
    }
    /// `PlaybackForm.PausePlayWaitForUser` disables `tbtnPlayPause`
    /// for the whole wait — the compiled-runner
    /// strip reads this to mirror the enable through its
    /// `PlaybackEvent`s (its button stays clickable; the engine-side
    /// `pause()` guard already drops clicks, this is the visible state).
    /// Set before the `"Waiting for user..."` `StatusChanged` emit and
    /// cleared before the resume emit, so a strip draining events in
    /// order sees the matching flag for each status.
    pub fn waiting_for_user(&self) -> bool {
        self.shared.waiting_for_user.load(Ordering::SeqCst)
    }
    /// The live wait's resume chord, while a wait is claimed —
    /// armed, or parked under a modal suspend. Hosts owning
    /// other hotkeys park a claimant on this chord instead of
    /// attempting a duplicate registration that would fail and
    /// lose the claim; the wait tail drains the tracking
    /// before the host resume callback, so this reads `None`
    /// there and the claimant may re-arm.
    pub fn wait_user_resume_chord(&self) -> Option<(i32, HotkeyModifiers)> {
        if !self.shared.waiting_for_user.load(Ordering::SeqCst) {
            return None;
        }
        self.shared
            .wait_user_chords
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .and_then(|wait| wait.resume.map(|(vk, mods, _)| (vk, mods)))
    }
    /// Whether the playback worker thread is currently alive.
    pub fn worker_alive(&self) -> bool {
        self.shared.worker_alive()
    }
    /// A restart was queued from inside a `Finished` handler and
    /// will execute as soon as the emit completes (see
    /// `pending_restart`). Callers checking whether `start()` was
    /// vetoed must treat this as a successful start.
    pub fn restart_pending(&self) -> bool {
        self.shared.pending_restart.load(Ordering::SeqCst)
    }

    /// Whether `finish()` has run for the current generation — set at the
    /// top of `finish()` and reset by `start()`. Unlike `worker_alive()`
    /// (JoinHandle teardown lag) this flips the moment the run's tail
    /// work begins, so a stopped-but-still-tearing-down worker reads as
    /// finished.
    pub fn finished(&self) -> bool {
        self.shared.finished.load(Ordering::SeqCst)
    }
    /// `CurrentCommandIndex`.
    pub fn current_command_index(&self) -> usize {
        self.shared.curr_cmd_number.load(Ordering::SeqCst)
    }
    /// `PlaybackCount`.
    pub fn playback_count(&self) -> i64 {
        self.shared.count_playbacks.load(Ordering::SeqCst)
    }
    /// `LastCmdPlayed` — valid after `Finished` fires.
    pub fn last_cmd_played(&self) -> isize {
        self.shared.last_cmd_played.load(Ordering::SeqCst)
    }
    /// `PlayStatus`.
    pub fn play_status(&self) -> String {
        self.shared.play_status()
    }
    /// `PauseStatus`.
    pub fn pause_status(&self) -> String {
        self.shared.pause_status()
    }

    /// `DontRestoreMousePosition` — per-run override (e.g. play-at-cursor
    /// step-by-step mode). OR'd with `Settings::dont_restore_mouse_position_after_playback`.
    pub fn dont_restore_mouse_position(&self) -> bool {
        self.shared
            .dont_restore_mouse_position
            .load(Ordering::SeqCst)
    }
    pub fn set_dont_restore_mouse_position(&self, value: bool) {
        self.shared
            .dont_restore_mouse_position
            .store(value, Ordering::SeqCst);
    }

    /// Current settings snapshot (commands read the live value through the
    /// mutex; this is for UI display).
    pub fn settings(&self) -> Settings {
        self.shared.settings_lock().clone()
    }
    pub fn set_settings(&self, settings: Settings) {
        *self.shared.settings_lock() = settings;
    }

    // ---------- events ----------

    /// Register an event consumer (PlaybackForm UI). Handlers fire on the
    /// worker/poll thread — marshal to the UI thread inside the handler if
    /// needed. Multiple handlers allowed; `clear_event_handlers` removes all.
    pub fn add_event_handler(&self, handler: impl Fn(PlaybackEvent) + Send + Sync + 'static) {
        self.shared
            .event_handlers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(Arc::new(handler));
    }
    pub fn clear_event_handlers(&self) {
        self.shared
            .event_handlers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::MacroCommand;
    use crate::commands::flow::{
        BreakpointCommand, ElseCommand, EndIfCommand, EndRepeatCommand, GotoCommand, LabelCommand,
        PausePlaybackCommand,
    };
    use crate::commands::input::{DelayCommand, KeyboardCommand, MouseCommand};
    use crate::commands::misc::FindImageCommand;
    use crate::commands_if::IfClipboardCommand;
    use crate::commands_wait::{RepeatCommand, WaitForUserCommand};
    use crate::primitives::{ClipboardCompareType, HotkeyModifiers, Rect};
    use std::sync::atomic::{AtomicU64, AtomicUsize};

    // ---------- test host ----------

    type HotkeyHandlers = Arc<Mutex<Vec<(i32, HotkeyModifiers, Box<dyn FnMut() + Send>)>>>;
    type WatchHandlers = Arc<Mutex<Vec<Box<dyn FnMut() + Send>>>>;
    type MouseWatchHandlers = Arc<Mutex<Vec<(Box<dyn FnMut(i64) + Send>, Arc<AtomicBool>)>>>;

    /// Both `PlatformHost` and `PlaybackHost` on one clone-shared state bag,
    /// so `PlaybackEngine::new` gets two trait objects seeing the same log.
    #[derive(Clone)]
    struct TestHost {
        log: Arc<Mutex<Vec<String>>>,
        cursor: Arc<Mutex<Option<(i32, i32)>>>,
        clipboard: Arc<Mutex<Option<String>>>,
        stopped: Arc<AtomicBool>,
        tick: Arc<AtomicI64>,
        injected: Arc<AtomicI64>,
        hotkey_ok: Arc<AtomicBool>,
        /// When set, `try_register_hotkey` panics — exercises the
        /// `start()` post-`time_begin_period` unwind path.
        panic_on_hotkey_register: Arc<AtomicBool>,
        confirm: Arc<AtomicBool>,
        /// When set, `pause_playback_handled` reports the pause
        /// satisfied by the host (terminal Enter prompt analogue).
        pause_handled: Arc<AtomicBool>,
        hotkeys: HotkeyHandlers,
        hotkey_epoch: Arc<AtomicU64>,
        watches: WatchHandlers,
        mouse_watch_ok: Arc<AtomicBool>,
        mouse_watches: MouseWatchHandlers,
        messages: Arc<Mutex<Vec<String>>>,
        /// One-shot hook run at the end of the next `run_on_ui_thread`
        /// call — lets a test land a hotkey press inside `start()`'s
        /// register→spawn window deterministically.
        ui_hook: Arc<Mutex<Option<Box<dyn FnMut() + Send>>>>,
        /// One-shot hook run at the end of the next `unregister_hotkey`
        /// call — lets a test land a pause inside WAIT FOR USER's
        /// arming bracket deterministically.
        unregister_hook: Arc<Mutex<Option<Box<dyn FnMut() + Send>>>>,
        /// One-shot hook run inside the next `resume_play_wait_for_user`
        /// host callback — lets a test land a stop between the resume
        /// tail's stop gate and its chord re-arm deterministically.
        resume_hook: Arc<Mutex<Option<Box<dyn FnMut() + Send>>>>,
        /// One-shot hook run inside the next `tick_count` call — the
        /// WAIT FOR USER deadline anchor is the first tick of a run
        /// whose first command is the wait, so this lands a pause
        /// between the entry freeze check and the wait claim.
        tick_hook: Arc<Mutex<Option<Box<dyn FnMut() + Send>>>>,
        /// One-shot hook run just BEFORE the next key/button Down is
        /// recorded — lets a test land a `stop()` in the window
        /// between the held-input registry note and the injection.
        inject_hook: Arc<Mutex<Option<Box<dyn FnMut() + Send>>>>,
        /// Result `block_input(true)` reports; clear to simulate a
        /// host that cannot block physical input (macOS,
        /// Wayland-native).
        block_input_ok: Arc<AtomicBool>,
        /// Result `block_input(false)` reports; clear to simulate
        /// a host that took the block but refuses the release.
        block_input_release_ok: Arc<AtomicBool>,
        /// Next `block_input(false)` panics (one-shot) — a backend
        /// fault during the cleanup release.
        panic_next_block_input_release: Arc<AtomicBool>,
        /// VK whose next KeyUp injection panics (one-shot) — a
        /// backend fault during the stop/finish release.
        fail_next_key_up: Arc<Mutex<Option<i32>>>,
        /// VKs whose upcoming checked KeyUps report failure without
        /// landing, one failure per queued entry — a backend
        /// release error that does not panic.
        fail_next_key_up_checked: Arc<Mutex<Vec<i32>>>,
        /// Next checked button-up reports failure without landing
        /// (one-shot).
        fail_next_button_up_checked: Arc<AtomicBool>,
        backend_warnings: Arc<Mutex<Vec<String>>>,
        warning_gate: Arc<Mutex<crate::host::WarningGate>>,
    }

    impl TestHost {
        fn new() -> Self {
            Self {
                log: Arc::new(Mutex::new(Vec::new())),
                cursor: Arc::new(Mutex::new(None)),
                clipboard: Arc::new(Mutex::new(None)),
                stopped: Arc::new(AtomicBool::new(false)),
                tick: Arc::new(AtomicI64::new(0)),
                injected: Arc::new(AtomicI64::new(0)),
                hotkey_ok: Arc::new(AtomicBool::new(true)),
                panic_on_hotkey_register: Arc::new(AtomicBool::new(false)),
                confirm: Arc::new(AtomicBool::new(false)),
                pause_handled: Arc::new(AtomicBool::new(false)),
                hotkeys: Arc::new(Mutex::new(Vec::new())),
                hotkey_epoch: Arc::new(AtomicU64::new(0)),
                watches: Arc::new(Mutex::new(Vec::new())),
                mouse_watch_ok: Arc::new(AtomicBool::new(false)),
                mouse_watches: Arc::new(Mutex::new(Vec::new())),
                messages: Arc::new(Mutex::new(Vec::new())),
                ui_hook: Arc::new(Mutex::new(None)),
                unregister_hook: Arc::new(Mutex::new(None)),
                resume_hook: Arc::new(Mutex::new(None)),
                tick_hook: Arc::new(Mutex::new(None)),
                inject_hook: Arc::new(Mutex::new(None)),
                block_input_ok: Arc::new(AtomicBool::new(true)),
                block_input_release_ok: Arc::new(AtomicBool::new(true)),
                panic_next_block_input_release: Arc::new(AtomicBool::new(false)),
                fail_next_key_up: Arc::new(Mutex::new(None)),
                fail_next_key_up_checked: Arc::new(Mutex::new(Vec::new())),
                fail_next_button_up_checked: Arc::new(AtomicBool::new(false)),
                backend_warnings: Arc::new(Mutex::new(Vec::new())),
                warning_gate: Arc::new(Mutex::new(crate::host::WarningGate::default())),
            }
        }

        fn rec(&self, entry: String) {
            self.log.lock().unwrap().push(entry);
        }
        /// Log entries starting with `prefix`, in order.
        fn calls(&self, prefix: &str) -> Vec<String> {
            self.log
                .lock()
                .unwrap()
                .iter()
                .filter(|e| e.starts_with(prefix))
                .cloned()
                .collect()
        }
        fn has_call(&self, prefix: &str) -> bool {
            !self.calls(prefix).is_empty()
        }
        fn set_cursor(&self, pos: (i32, i32)) {
            *self.cursor.lock().unwrap() = Some(pos);
        }
        fn set_clipboard(&self, text: &str) {
            *self.clipboard.lock().unwrap() = Some(text.to_string());
        }
        /// Fire the `on_press` of the most recent hotkey registered for `vk`.
        /// Hotkeys are level-triggered like the OS: the registration survives
        /// the press and is only removed by `unregister_hotkey(s)` — unless the
        /// callback itself unregisters (e.g. abort -> Stop -> unregister), in
        /// which case the `hotkey_epoch` bump drops the reinserted entry.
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
        /// Dequeue the callback registered for `vk` WITHOUT firing it —
        /// a press the OS/backend already accepted whose dispatch is
        /// still queued (WM_HOTKEY in the pump queue, a portal signal
        /// in flight) while teardown unregisters the chord. Firing
        /// the returned callback afterwards is that late dispatch.
        fn take_queued_hotkey(&self, vk: i32) -> Option<Box<dyn FnMut() + Send>> {
            let mut hotkeys = self.hotkeys.lock().unwrap();
            let pos = hotkeys.iter().rposition(|(k, _, _)| *k == vk)?;
            Some(hotkeys.remove(pos).2)
        }
        /// Fire the most recent `watch_any_input` callback (user input).
        /// Fire live `watch_mouse_moves` callbacks with event tick
        /// `tick_ms`; dropped watches are discarded. Returns whether
        /// any watch was live.
        fn fire_mouse_move(&self, tick_ms: i64) -> bool {
            let mut watches = self.mouse_watches.lock().unwrap();
            watches.retain(|(_, armed)| armed.load(Ordering::SeqCst));
            for (cb, _) in watches.iter_mut() {
                cb(tick_ms);
            }
            !watches.is_empty()
        }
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

    impl PlatformHost for TestHost {
        fn get_cursor_pos(&self) -> Option<(i32, i32)> {
            self.rec("get_cursor_pos".into());
            *self.cursor.lock().unwrap()
        }
        fn set_cursor_pos(&self, x: i32, y: i32) {
            self.rec(format!("set_cursor_pos:{x}:{y}"));
            *self.cursor.lock().unwrap() = Some((x, y));
        }
        fn send_key(&self, vk: i32, event: KeyboardEventType) {
            if event == KeyboardEventType::KeyUp {
                let fail = {
                    let mut slot = self.fail_next_key_up.lock().unwrap();
                    if *slot == Some(vk) {
                        slot.take();
                        true
                    } else {
                        false
                    }
                };
                if fail {
                    panic!("key up boom");
                }
            }
            if event == KeyboardEventType::KeyDown {
                let hook = self.inject_hook.lock().unwrap().take();
                if let Some(mut hook) = hook {
                    hook();
                }
            }
            self.rec(format!("send_key:{vk}:{event:?}"));
        }
        fn send_mouse_button(&self, code: crate::primitives::MouseEventCodes, delta: i32) {
            use crate::primitives::MouseEventCodes;
            if matches!(
                code,
                MouseEventCodes::LeftButtonDown
                    | MouseEventCodes::RightButtonDown
                    | MouseEventCodes::MiddleButtonDown
            ) {
                let hook = self.inject_hook.lock().unwrap().take();
                if let Some(mut hook) = hook {
                    hook();
                }
            }
            self.rec(format!("send_mouse_button:{code:?}:{delta}"));
        }
        fn send_key_checked(&self, vk: i32, event: KeyboardEventType) -> bool {
            if event == KeyboardEventType::KeyUp {
                let mut slot = self.fail_next_key_up_checked.lock().unwrap();
                if let Some(pos) = slot.iter().position(|&v| v == vk) {
                    slot.remove(pos);
                    return false;
                }
            }
            self.send_key(vk, event);
            true
        }
        fn send_mouse_button_checked(
            &self,
            code: crate::primitives::MouseEventCodes,
            delta: i32,
        ) -> bool {
            use crate::primitives::MouseEventCodes;
            if matches!(
                code,
                MouseEventCodes::LeftButtonUp
                    | MouseEventCodes::RightButtonUp
                    | MouseEventCodes::MiddleButtonUp
            ) && self
                .fail_next_button_up_checked
                .swap(false, Ordering::SeqCst)
            {
                return false;
            }
            self.send_mouse_button(code, delta);
            true
        }
        fn try_register_hotkey(
            &self,
            vk: i32,
            mods: HotkeyModifiers,
            on_press: Box<dyn FnMut() + Send>,
        ) -> bool {
            self.rec(format!("try_register_hotkey:{vk}:{mods:?}"));
            if self.panic_on_hotkey_register.load(Ordering::SeqCst) {
                panic!("hotkey register boom");
            }
            // Real backends fail on an already-held chord
            // (ERROR_HOTKEY_ALREADY_REGISTERED and equivalents);
            // mirror that or rebind-order bugs stay invisible here.
            let mut hotkeys = self.hotkeys.lock().unwrap();
            if self.hotkey_ok.load(Ordering::SeqCst)
                && !hotkeys.iter().any(|(k, m, _)| *k == vk && *m == mods)
            {
                hotkeys.push((vk, mods, on_press));
                true
            } else {
                false
            }
        }
        fn unregister_hotkey(&self, vk: i32, mods: HotkeyModifiers) {
            self.hotkey_epoch.fetch_add(1, Ordering::SeqCst);
            self.rec(format!("unregister_hotkey:{vk}:{mods:?}"));
            self.hotkeys
                .lock()
                .unwrap()
                .retain(|(k, m, _)| !(*k == vk && *m == mods));
            let hook = self.unregister_hook.lock().unwrap().take();
            if let Some(mut hook) = hook {
                hook();
            }
        }
        fn unregister_hotkeys(&self) {
            self.hotkey_epoch.fetch_add(1, Ordering::SeqCst);
            self.rec("unregister_hotkeys".into());
            self.hotkeys.lock().unwrap().clear();
        }
        fn watch_any_input(
            &self,
            on_input: Box<dyn FnMut() + Send>,
        ) -> Option<Box<dyn crate::host::InputWatch>> {
            self.rec("watch_any_input".into());
            self.watches.lock().unwrap().push(on_input);
            Some(Box::new(()))
        }
        fn watch_mouse_moves(
            &self,
            on_move: Box<dyn FnMut(i64) + Send>,
        ) -> Option<Box<dyn crate::host::InputWatch>> {
            self.rec("watch_mouse_moves".into());
            if !self.mouse_watch_ok.load(Ordering::SeqCst) {
                return None;
            }
            struct Guard(Arc<AtomicBool>);
            impl Drop for Guard {
                fn drop(&mut self) {
                    self.0.store(false, Ordering::SeqCst);
                }
            }
            let armed = Arc::new(AtomicBool::new(true));
            self.mouse_watches
                .lock()
                .unwrap()
                .push((on_move, armed.clone()));
            Some(Box::new(Guard(armed)))
        }
        fn clipboard_get_text(&self) -> Option<String> {
            self.clipboard.lock().unwrap().clone()
        }
        fn clipboard_set_text(&self, text: &str) {
            self.rec(format!("clipboard_set_text:{text:?}"));
            *self.clipboard.lock().unwrap() = Some(text.to_string());
        }
        fn tick_count(&self) -> i64 {
            let hook = self.tick_hook.lock().unwrap().take();
            if let Some(mut hook) = hook {
                hook();
            }
            self.tick.load(Ordering::SeqCst)
        }
        fn time_begin_period(&self, ms: u32) {
            self.rec(format!("time_begin_period:{ms}"));
        }
        fn time_end_period(&self, ms: u32) {
            self.rec(format!("time_end_period:{ms}"));
        }
        fn set_keep_awake(&self, awake: bool) {
            self.rec(format!("set_keep_awake:{awake}"));
        }
        fn block_input(&self, block: bool) -> bool {
            self.rec(format!("block_input:{block}"));
            if block {
                self.block_input_ok.load(Ordering::SeqCst)
            } else {
                if self
                    .panic_next_block_input_release
                    .swap(false, Ordering::SeqCst)
                {
                    panic!("block_input release fault");
                }
                self.block_input_release_ok.load(Ordering::SeqCst)
            }
        }
        fn queue_backend_warning(&self, key: &str, msg: String) {
            // Dedup by kind+subject and cap dialogs for the
            // host's lifetime, like the real backends — draining
            // must not resurrect the warning.
            match self.warning_gate.lock().unwrap().claim(key, &msg) {
                crate::host::WarningClaim::Show { .. } => {
                    self.backend_warnings
                        .lock()
                        .unwrap()
                        .push(format!("{key}: {msg}"));
                }
                crate::host::WarningClaim::Duplicate => {}
                crate::host::WarningClaim::Capped { summary, .. } => {
                    if let Some(summary) = summary {
                        self.backend_warnings
                            .lock()
                            .unwrap()
                            .push(format!("{key}: {summary}"));
                    }
                }
            }
        }
        fn forget_backend_warning_key(&self, key: &str) {
            self.warning_gate.lock().unwrap().forget_key(key);
        }
        fn take_backend_warnings(&self) -> Vec<String> {
            std::mem::take(&mut *self.backend_warnings.lock().unwrap())
        }
        fn last_injected_input_ms(&self) -> i64 {
            self.injected.load(Ordering::SeqCst)
        }
    }

    impl PlaybackHost for TestHost {
        fn is_stopped(&self) -> bool {
            self.stopped.load(Ordering::SeqCst)
        }
        fn pause_playback(&mut self) {
            self.rec("pb:pause_playback".into());
        }
        fn pause_playback_handled(&mut self) -> bool {
            self.rec("pb:pause_playback_handled".into());
            self.pause_handled.load(Ordering::SeqCst)
        }
        fn resume_playback(&mut self) {
            self.rec("pb:resume_playback".into());
        }
        fn stop_playback(&mut self) {
            self.rec("pb:stop_playback".into());
            self.stopped.store(true, Ordering::SeqCst);
        }
        fn pause_play_wait_for_user(&mut self) {
            self.rec("pb:pause_play_wait_for_user".into());
        }
        fn resume_play_wait_for_user(&mut self) {
            self.rec("pb:resume_play_wait_for_user".into());
            let hook = self.resume_hook.lock().unwrap().take();
            if let Some(mut hook) = hook {
                hook();
            }
        }
        fn show_message(&self, text: &str) {
            self.rec(format!("show_message:{text:?}"));
            self.messages.lock().unwrap().push(text.to_string());
        }
        fn confirm_yes_no(&self, text: &str) -> bool {
            self.rec(format!("confirm_yes_no:{text:?}"));
            self.confirm.load(Ordering::SeqCst)
        }
        fn run_on_ui_thread(&self, action: Box<dyn FnOnce() + Send>) {
            self.rec("run_on_ui_thread".into());
            action();
            let hook = self.ui_hook.lock().unwrap().take();
            if let Some(mut hook) = hook {
                hook();
            }
        }
    }

    // ---------- helpers ----------

    fn kb(vk: i32) -> SharedCommand {
        Arc::new(Mutex::new(KeyboardCommand {
            key_code: vk,
            key_event_type: KeyboardEventType::KeyDown,
        }))
    }

    fn mouse(code: crate::primitives::MouseEventCodes) -> SharedCommand {
        Arc::new(Mutex::new(MouseCommand {
            mouse_event_code: code,
            use_current_position_ignore_xy: true,
            ..MouseCommand::default()
        }))
    }

    /// Box a concrete command into a `SharedCommand` slot.
    fn sc(cmd: impl MacroCommand + 'static) -> SharedCommand {
        Arc::new(Mutex::new(cmd))
    }

    fn delay(ms: i32) -> SharedCommand {
        Arc::new(Mutex::new(DelayCommand {
            pause_in_milliseconds: ms,
            randomize: false,
            randomize_milliseconds: 0,
        }))
    }

    struct Fixture {
        engine: PlaybackEngine,
        host: TestHost,
        events: Arc<Mutex<Vec<PlaybackEvent>>>,
    }

    fn fixture(settings: Settings, commands: Vec<SharedCommand>) -> Fixture {
        let host = TestHost::new();
        let engine = PlaybackEngine::new(Box::new(host.clone()), Box::new(host.clone()), settings);
        engine.load_commands(commands);
        let events = Arc::new(Mutex::new(Vec::new()));
        let events2 = events.clone();
        engine.add_event_handler(move |e| events2.lock().unwrap().push(e));
        Fixture {
            engine,
            host,
            events,
        }
    }

    fn settings() -> Settings {
        Settings::default()
    }

    fn wait_for(mut cond: impl FnMut() -> bool, timeout_ms: u64) -> bool {
        let deadline = std::time::Instant::now() + Duration::from_millis(timeout_ms);
        while std::time::Instant::now() < deadline {
            if cond() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        cond()
    }

    /// An empty `LABEL`/`GOTO` cycle must not pin a core: before the
    /// spin guard it ran ~355k commands in 500 ms (100% CPU, flooding
    /// progress handlers). The guard caps sustained throughput at
    /// 1024 commands / 16 ms (~64k/s), so 500 ms stays well under
    /// 100k, and `stop()` still lands promptly.
    #[test]
    fn empty_goto_loop_is_throttled_and_stoppable() {
        let mut s = settings();
        s.number_of_playbacks = 1;
        let host = TestHost::new();
        let engine = PlaybackEngine::new(Box::new(host.clone()), Box::new(host.clone()), s);
        engine.load_commands(vec![
            sc(LabelCommand {
                label_name: "x".to_string(),
            }),
            sc(GotoCommand {
                label_name: "x".to_string(),
            }),
        ]);
        let progress = Arc::new(AtomicUsize::new(0));
        let progress2 = progress.clone();
        engine.add_event_handler(move |e| {
            if matches!(e, PlaybackEvent::ProgressChanged { .. }) {
                progress2.fetch_add(1, Ordering::SeqCst);
            }
        });
        engine.start();
        std::thread::sleep(Duration::from_millis(500));
        let n = progress.load(Ordering::SeqCst);
        engine.stop();
        assert!(wait_for(|| !engine.worker_alive(), 3000));
        assert!(n < 100_000, "empty loop spun {n} commands in 500ms");
        assert!(n > 1_000, "empty loop barely ran ({n} in 500ms)");
    }

    /// The spin guard must not pathologically slow a finite fast macro:
    /// 20k empty REPEAT iterations complete in well under 3 s (the
    /// guard's sustained cap alone allows ~64k commands/s).
    #[test]
    fn finite_empty_repeat_still_completes_quickly() {
        let mut s = settings();
        s.number_of_playbacks = 1;
        let mut repeat = RepeatCommand::new();
        repeat.repeat_count = 20_000;
        let f = fixture(s, vec![sc(repeat), sc(EndRepeatCommand)]);
        f.engine.start();
        assert!(
            wait_for(|| !finished_events(&f.events).is_empty(), 3000),
            "20k empty REPEAT did not finish within 3s"
        );
    }

    fn send_keys(host: &TestHost) -> Vec<String> {
        host.calls("send_key:")
    }

    fn finished_events(events: &Arc<Mutex<Vec<PlaybackEvent>>>) -> Vec<PlaybackEvent> {
        events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| matches!(e, PlaybackEvent::Finished { .. }))
            .cloned()
            .collect()
    }

    // ---------- tests ----------

    #[test]
    fn finished_handler_can_restart_playback() {
        // The launcher drains queued ghost replays from inside its
        // Finished handler (playback_finished -> replay -> start).
        // Finished is emitted by the worker before it marks itself
        // done, so start()'s liveness guard must not veto a restart
        // issued from that handler — otherwise every queued replay
        // is silently dropped.
        let mut s = settings();
        s.number_of_playbacks = 1;
        let host = TestHost::new();
        let engine = Arc::new(PlaybackEngine::new(
            Box::new(host.clone()),
            Box::new(host.clone()),
            s,
        ));
        engine.load_commands(vec![kb(65)]);
        let finished = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let restarted = Arc::new(AtomicBool::new(false));
        let weak = Arc::downgrade(&engine);
        let finished2 = finished.clone();
        engine.add_event_handler(move |e| {
            if matches!(e, PlaybackEvent::Finished { .. }) {
                finished2.fetch_add(1, Ordering::SeqCst);
                if !restarted.swap(true, Ordering::SeqCst) {
                    if let Some(engine) = weak.upgrade() {
                        engine.start();
                    }
                }
            }
        });
        engine.start();
        assert!(
            wait_for(|| finished.load(Ordering::SeqCst) >= 2, 3000),
            "restart from Finished handler was vetoed (finished={})",
            finished.load(Ordering::SeqCst)
        );
        assert!(wait_for(|| !engine.worker_alive(), 3000));
    }

    #[test]
    fn runs_commands_in_order_and_finishes() {
        let mut s = settings();
        s.number_of_playbacks = 1;
        let f = fixture(s, vec![kb(65), kb(66), kb(67)]);
        f.engine.start();
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            3000
        ));

        assert_eq!(
            send_keys(&f.host),
            vec![
                "send_key:65:KeyDown",
                "send_key:66:KeyDown",
                "send_key:67:KeyDown",
                "send_key:162:KeyUp",
                "send_key:161:KeyUp",
                "send_key:164:KeyUp",
                "send_key:67:KeyUp",
                "send_key:66:KeyUp",
                "send_key:65:KeyUp",
            ]
        );
        assert_eq!(f.engine.playback_count(), 1);
        assert_eq!(f.engine.last_cmd_played(), 3);
        assert_eq!(finished_events(&f.events).len(), 1);
        // Hotkeys registered at start and KEPT after finish — C#
        // unregisters only in PlaybackForm.FormClosing, so the pause
        // hotkey can restart playback on the stopped strip.
        assert!(f.host.has_call("try_register_hotkey:81:"));
        assert!(f.host.has_call("try_register_hotkey:80:"));
        assert!(!f.host.has_call("unregister_hotkeys"));
        assert!(f.host.has_call("time_begin_period:2"));
        // C# keeps the 2 ms resolution until FormClosing — finish
        // (= StopPlayback) must NOT end it while the strip stays open
        // for a hotkey restart.
        assert!(!f.host.has_call("time_end_period:2"));
        // Strip close (FormClosing) ends it, exactly once.
        f.engine.unregister_playback_hotkeys();
        assert!(f.host.has_call("time_end_period:2"));
        assert_eq!(f.host.calls("time_end_period:").len(), 1);
        f.engine.unregister_playback_hotkeys();
        assert_eq!(f.host.calls("time_end_period:").len(), 1);
    }

    #[test]
    fn playback_hotkey_rebind_swap_and_unbind() {
        // Settings can change while the playback chords stay armed
        // (launcher Settings mid-run, strip restart after an edit).
        // Swapping abort<->pause must re-arm BOTH: registering the
        // new abort chord before unregistering the old pause chord
        // fails on every real backend (chord already held), leaving
        // abort silently dead for the rest of the run. Clearing a
        // chord (vk == 0, the capture control's unbind) must likewise
        // drop the live registration instead of leaving the old,
        // now-undocumented chord armed.
        let f = fixture(settings(), vec![kb(65)]);
        let armed = |host: &TestHost| {
            let mut chords: Vec<(i32, HotkeyModifiers)> = host
                .hotkeys
                .lock()
                .unwrap()
                .iter()
                .map(|(vk, mods, _)| (*vk, *mods))
                .collect();
            chords.sort_by_key(|(vk, _)| *vk);
            chords
        };
        f.engine.register_playback_hotkeys();
        assert_eq!(
            armed(&f.host),
            vec![
                (0x50, HotkeyModifiers::CONTROL), // pause P
                (0x51, HotkeyModifiers::CONTROL), // abort Q
            ]
        );

        let mut swapped = settings();
        swapped.abort_play_key = 0x50;
        swapped.pause_play_key = 0x51;
        f.engine.set_settings(swapped.clone());
        f.engine.register_playback_hotkeys();
        assert_eq!(
            armed(&f.host),
            vec![
                (0x50, HotkeyModifiers::CONTROL),
                (0x51, HotkeyModifiers::CONTROL),
            ],
            "swapped abort/pause chords must both stay armed"
        );

        swapped.abort_play_key = 0;
        f.engine.set_settings(swapped);
        f.engine.register_playback_hotkeys();
        assert_eq!(
            armed(&f.host),
            vec![(0x51, HotkeyModifiers::CONTROL)],
            "unbinding abort must unregister its old chord, pause stays"
        );
    }

    #[test]
    fn compiled_trailer_pause_key_arms_playback_hotkey() {
        // The Settings dialog refuses the Pause key (VK 19) for
        // Play/Pause because the settings-store load migration
        // resets a stored `PausePlayKey == 19` to Ctrl+P. The
        // compiled runner never persists through that store: it
        // zeroes the hotkey fields, applies the trailer onto
        // in-memory settings, and hands those to the engine, so
        // `pausekey=19` must survive apply verbatim and arm as
        // the Play/Pause chord — not be migrated, dropped, or
        // filtered at registration.
        let mut s = settings();
        s.abort_play_key = 0;
        s.pause_play_key = 0;
        s.abort_play_key_mod = HotkeyModifiers(0);
        s.pause_play_key_mod = HotkeyModifiers(0);
        crate::mcr_write::apply_compiled_exe_trailer(
            &mut s,
            "abortkey=81;abortkeymod=2;pausekey=19;pausekeymod=0;\
             hideplaybox=0;blockinput=0",
        );
        assert_eq!(s.pause_play_key, 0x13);
        assert_eq!(s.pause_play_key_mod, HotkeyModifiers::NONE);

        let f = fixture(s, vec![kb(65)]);
        f.engine.register_playback_hotkeys();
        let mut armed: Vec<(i32, HotkeyModifiers)> = f
            .host
            .hotkeys
            .lock()
            .unwrap()
            .iter()
            .map(|(vk, mods, _)| (*vk, *mods))
            .collect();
        armed.sort_by_key(|(vk, _)| *vk);
        assert_eq!(
            armed,
            vec![
                (0x13, HotkeyModifiers::NONE),    // pause: Pause key
                (0x51, HotkeyModifiers::CONTROL), // abort Q
            ]
        );
        assert!(f.host.take_backend_warnings().is_empty());
    }

    #[test]
    fn playback_win_key_vks_never_arm_and_drop_tracked_chords() {
        // An in-memory settings snapshot pushed without the
        // load/store sanitize can still carry LWin/RWin (91/92)
        // as the abort/pause VK. The capture control renders
        // those as "None", so registration must treat them as
        // unbound — never arm the Win key itself, never warn —
        // while Apps (93) / Pause (19) still arm. Editing a live
        // chord onto 91/92 drops the tracked registration, like
        // an explicit unbind, instead of leaving it live under
        // the "None" display.
        let mut s = settings();
        s.abort_play_key = 91;
        s.abort_play_key_mod = HotkeyModifiers::CONTROL;
        s.pause_play_key = 92;
        s.pause_play_key_mod = HotkeyModifiers::ALT;
        let f = fixture(s, vec![kb(65)]);
        f.engine.register_playback_hotkeys();
        assert!(
            !f.host.has_call("try_register_hotkey:91:")
                && !f.host.has_call("try_register_hotkey:92:"),
            "Win-key VKs must not reach the OS grab"
        );
        assert!(f.host.hotkeys.lock().unwrap().is_empty());
        assert!(f.host.take_backend_warnings().is_empty());

        // Apps/Pause neighbours arm normally...
        let mut valid = settings();
        valid.abort_play_key = 93;
        valid.abort_play_key_mod = HotkeyModifiers::CONTROL;
        valid.pause_play_key = 19;
        valid.pause_play_key_mod = HotkeyModifiers::NONE;
        f.engine.set_settings(valid);
        f.engine.register_playback_hotkeys();
        let mut armed: Vec<i32> = f
            .host
            .hotkeys
            .lock()
            .unwrap()
            .iter()
            .map(|(vk, _, _)| *vk)
            .collect();
        armed.sort_unstable();
        assert_eq!(armed, vec![19, 93]);

        // ...and editing back onto 91/92 unbinds both live chords.
        let mut win = settings();
        win.abort_play_key = 92;
        win.abort_play_key_mod = HotkeyModifiers::CONTROL;
        win.pause_play_key = 91;
        win.pause_play_key_mod = HotkeyModifiers::NONE;
        f.engine.set_settings(win);
        f.engine.register_playback_hotkeys();
        assert!(
            f.host.hotkeys.lock().unwrap().is_empty(),
            "tracked chords must drop on a 91/92 edit"
        );
        assert!(f.host.has_call("unregister_hotkey:93:"));
        assert!(f.host.has_call("unregister_hotkey:19:"));
        assert!(f.host.take_backend_warnings().is_empty());
    }

    #[test]
    fn playback_hotkey_effective_duplicate_abort_wins_and_warns_once() {
        // Hand-edited settings can spell abort and pause as alias
        // VKs with stray modifier bits: one effective chord. The
        // outcome must not depend on which grab the OS accepts —
        // abort is armed, pause is not attempted, and one warning
        // per conflicting chord names the winner (repeat re-arms
        // stay silent through the host warning gate).
        let mut s = settings();
        s.abort_play_key = 0x10; // generic Shift
        s.abort_play_key_mod = HotkeyModifiers(0x4000 | 2);
        s.pause_play_key = 0xA0; // left Shift, same physical key
        s.pause_play_key_mod = HotkeyModifiers::CONTROL;
        let f = fixture(s, vec![kb(65)]);
        f.engine.register_playback_hotkeys();
        f.engine.register_playback_hotkeys();
        let armed: Vec<(i32, HotkeyModifiers)> = f
            .host
            .hotkeys
            .lock()
            .unwrap()
            .iter()
            .map(|(vk, mods, _)| (*vk, *mods))
            .collect();
        assert_eq!(armed, vec![(0x10, HotkeyModifiers(0x4000 | 2))]);
        assert!(
            !f.host.has_call("try_register_hotkey:160:"),
            "pause alias spelling must not reach the OS grab"
        );
        let warnings = f.host.take_backend_warnings();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("only Abort playback is armed"),
            "{warnings:?}"
        );
        assert!(
            warnings[0].contains("Play/Pause hotkey will not"),
            "{warnings:?}"
        );

        // A pause chord armed while the settings were distinct is
        // dropped when abort is edited onto its effective chord,
        // instead of squatting the grab abort needs.
        let mut distinct = settings();
        distinct.pause_play_key = 0x2C; // Snapshot
        distinct.pause_play_key_mod = HotkeyModifiers::CONTROL;
        let f = fixture(distinct, vec![kb(65)]);
        f.engine.register_playback_hotkeys();
        let mut edited = settings();
        edited.abort_play_key = 0x2A; // Print, same physical key
        edited.abort_play_key_mod = HotkeyModifiers(0x4000 | 2);
        edited.pause_play_key = 0x2C;
        edited.pause_play_key_mod = HotkeyModifiers::CONTROL;
        f.engine.set_settings(edited);
        f.engine.register_playback_hotkeys();
        let armed: Vec<i32> = f
            .host
            .hotkeys
            .lock()
            .unwrap()
            .iter()
            .map(|(vk, _, _)| *vk)
            .collect();
        assert_eq!(armed, vec![0x2A], "abort spelling only");
        assert_eq!(f.host.take_backend_warnings().len(), 1);
    }

    #[test]
    fn playback_hotkey_registration_failure_warns_once_per_chord() {
        // A failed grab (another app holds the chord) used to be
        // silent outside WAIT FOR USER: the chord was simply dead
        // for the run. Each failed chord now warns once; repeats
        // re-attempt (so a freed chord recovers) without re-warning.
        let f = fixture(settings(), vec![kb(65)]);
        f.host.hotkey_ok.store(false, Ordering::SeqCst);
        f.engine.register_playback_hotkeys();
        f.engine.register_playback_hotkeys();
        let warnings = f.host.take_backend_warnings();
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("Abort playback hotkey")
                    && w.contains("could not be registered")),
            "{warnings:?}"
        );
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("Play/Pause hotkey") && w.contains("could not be registered")),
            "{warnings:?}"
        );
        // The chord frees up: the next re-arm registers both.
        f.host.hotkey_ok.store(true, Ordering::SeqCst);
        f.engine.register_playback_hotkeys();
        assert_eq!(f.host.hotkeys.lock().unwrap().len(), 2);
        assert!(f.host.take_backend_warnings().is_empty());
    }

    #[test]
    fn playback_hotkey_warnings_rearm_after_success() {
        // Fail -> succeed -> fail again in one session: the
        // second failure is fresh information and must warn
        // again, not stay latched for the host's lifetime.
        // Consecutive failures still warn once.
        let f = fixture(settings(), vec![kb(65)]);
        f.host.hotkey_ok.store(false, Ordering::SeqCst);
        f.engine.register_playback_hotkeys();
        f.engine.register_playback_hotkeys();
        assert_eq!(f.host.take_backend_warnings().len(), 2);
        f.host.hotkey_ok.store(true, Ordering::SeqCst);
        f.engine.register_playback_hotkeys();
        assert_eq!(f.host.hotkeys.lock().unwrap().len(), 2);
        assert!(f.host.take_backend_warnings().is_empty());
        f.engine.unregister_playback_hotkeys();
        f.host.hotkey_ok.store(false, Ordering::SeqCst);
        f.engine.register_playback_hotkeys();
        f.engine.register_playback_hotkeys();
        let warnings = f.host.take_backend_warnings();
        assert_eq!(warnings.len(), 2, "{warnings:?}");

        // Conflict -> distinct chords -> same conflict again:
        // the recreated conflict warns again.
        let mut s = settings();
        s.abort_play_key = 0x10;
        s.abort_play_key_mod = HotkeyModifiers::CONTROL;
        s.pause_play_key = 0xA0;
        s.pause_play_key_mod = HotkeyModifiers::CONTROL;
        let f = fixture(s.clone(), vec![kb(65)]);
        f.engine.register_playback_hotkeys();
        assert_eq!(f.host.take_backend_warnings().len(), 1);
        let mut distinct = s.clone();
        distinct.pause_play_key = 0x2C;
        f.engine.set_settings(distinct);
        f.engine.register_playback_hotkeys();
        assert!(f.host.take_backend_warnings().is_empty());
        f.engine.set_settings(s);
        f.engine.register_playback_hotkeys();
        f.engine.register_playback_hotkeys();
        let warnings = f.host.take_backend_warnings();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("only Abort playback is armed"));
    }

    #[test]
    fn playback_hotkey_conflict_with_failed_abort_grab_warns_both_dead() {
        // Conflict + the winning abort grab itself fails: the
        // warning must not claim "only Abort playback is armed"
        // when neither action has a live chord.
        let mut s = settings();
        s.abort_play_key = 0x10; // generic Shift
        s.abort_play_key_mod = HotkeyModifiers::CONTROL;
        s.pause_play_key = 0xA0; // left Shift, same effective chord
        s.pause_play_key_mod = HotkeyModifiers::CONTROL;
        let f = fixture(s, vec![kb(65)]);
        f.host.hotkey_ok.store(false, Ordering::SeqCst);
        f.engine.register_playback_hotkeys();
        f.engine.register_playback_hotkeys();
        assert!(f.host.hotkeys.lock().unwrap().is_empty());
        let warnings = f.host.take_backend_warnings();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("neither hotkey will respond"),
            "{warnings:?}"
        );
        assert!(
            !warnings[0].contains("only Abort playback is armed"),
            "{warnings:?}"
        );
        // Once the grab succeeds, abort arms and the (different)
        // conflict warning states the new reality once.
        f.host.hotkey_ok.store(true, Ordering::SeqCst);
        f.engine.register_playback_hotkeys();
        assert_eq!(f.host.hotkeys.lock().unwrap().len(), 1);
        let warnings = f.host.take_backend_warnings();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("only Abort playback is armed"),
            "{warnings:?}"
        );
    }

    #[test]
    fn compiled_runner_ends_timer_resolution_at_finish() {
        // No strip close exists on the compiled-runner path, so
        // finish() itself ends the resolution — exactly once, and a
        // later strip-close-style unregister is a no-op.
        let f = fixture(settings(), vec![kb(65)]);
        f.engine.set_compiled_runner(true);
        f.engine.start();
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            3000
        ));
        assert_eq!(f.host.calls("time_end_period:").len(), 1);
        f.engine.unregister_playback_hotkeys();
        assert_eq!(f.host.calls("time_end_period:").len(), 1);
    }

    #[test]
    fn hotkey_restart_does_not_rebegin_timer_resolution() {
        // C# begins the 2 ms resolution once per form ctor: a pause
        // hotkey restart while the strip is still open must neither
        // re-begin nor end it.
        let f = fixture(settings(), vec![kb(65)]);
        f.engine.start();
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            3000
        ));
        assert_eq!(f.host.calls("time_begin_period:").len(), 1);
        assert_eq!(f.host.calls("time_end_period:").len(), 0);
        f.engine.start();
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            3000
        ));
        assert_eq!(f.host.calls("time_begin_period:").len(), 1);
        assert_eq!(f.host.calls("time_end_period:").len(), 0);
        f.engine.unregister_playback_hotkeys();
        assert_eq!(f.host.calls("time_end_period:").len(), 1);
    }

    #[test]
    fn keep_awake_held_for_run_and_released_at_finish() {
        // A long DELAY/WAIT injects nothing, so without a keep-awake
        // request the OS idle-sleeps or locks mid-macro. Unlike the
        // timer resolution (per-strip), keep-awake is per-RUN:
        // acquired at every start, released at every finish — a
        // finished macro must not keep the machine awake forever
        // while the strip stays open, and a restart re-acquires.
        let f = fixture(settings(), vec![kb(65)]);
        f.engine.start();
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            3000
        ));
        assert_eq!(f.host.calls("set_keep_awake:true").len(), 1);
        assert_eq!(f.host.calls("set_keep_awake:false").len(), 1);
        // Strip close must not double-release.
        f.engine.unregister_playback_hotkeys();
        assert_eq!(f.host.calls("set_keep_awake:false").len(), 1);
        // Restart pairs up again.
        f.engine.start();
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            3000
        ));
        assert_eq!(f.host.calls("set_keep_awake:true").len(), 2);
        assert_eq!(f.host.calls("set_keep_awake:false").len(), 2);
    }

    #[test]
    fn goto_jumps_to_label() {
        let f = fixture(
            settings(),
            vec![
                kb(65),
                sc(GotoCommand {
                    label_name: "end".into(),
                }),
                kb(66),
                sc(LabelCommand {
                    label_name: "end".into(),
                }),
                kb(67),
            ],
        );
        f.engine.start();
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            3000
        ));
        assert_eq!(
            send_keys(&f.host),
            vec![
                "send_key:65:KeyDown",
                "send_key:67:KeyDown",
                "send_key:162:KeyUp",
                "send_key:161:KeyUp",
                "send_key:164:KeyUp",
                "send_key:67:KeyUp",
                "send_key:65:KeyUp",
            ]
        );
    }

    #[test]
    fn repeat_runs_body_n_times() {
        let mut repeat = RepeatCommand::new();
        repeat.repeat_count = 3;
        let f = fixture(settings(), vec![sc(repeat), kb(65), sc(EndRepeatCommand)]);
        f.engine.start();
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            3000
        ));
        assert_eq!(
            send_keys(&f.host),
            vec![
                "send_key:65:KeyDown",
                "send_key:65:KeyDown",
                "send_key:65:KeyDown",
                "send_key:162:KeyUp",
                "send_key:161:KeyUp",
                "send_key:164:KeyUp",
                "send_key:65:KeyUp",
            ]
        );
    }

    #[test]
    fn load_while_paused_inside_repeat_does_not_block_or_disturb_resume() {
        // Loading the next macro while paused inside a REPEAT
        // used to hang forever: the worker holds the repeaters
        // lock for the whole DELAY `process()` call, the delay
        // freezes while paused, and `load_commands` clearing the
        // repeater stack blocked on that lock — resume was never
        // reached. The load must return promptly, resume must
        // finish the OLD macro with its loop counter intact, and
        // the loaded macro runs at the next start.
        let mut s = settings();
        s.number_of_playbacks = 1;
        let mut repeat = RepeatCommand::new();
        repeat.repeat_count = 3;
        let f = fixture(
            s,
            vec![sc(repeat), delay(400), kb(65), sc(EndRepeatCommand), kb(66)],
        );
        f.engine.start();
        std::thread::sleep(Duration::from_millis(100));
        f.engine.pause();
        assert!(wait_for(|| f.engine.is_paused(), 3000));
        f.engine.load_commands(vec![kb(90)]);
        f.engine.resume();
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            5000
        ));
        let keys = send_keys(&f.host);
        assert_eq!(
            keys.iter()
                .filter(|k| k.as_str() == "send_key:65:KeyDown")
                .count(),
            3,
            "paused REPEAT lost iterations across load+resume: {keys:?}"
        );
        assert!(keys.contains(&"send_key:66:KeyDown".to_string()));
        assert!(!f.host.has_call("send_key:90:"));
        // The loaded macro takes effect at the next start.
        f.engine.start();
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            3000
        ));
        assert!(f.host.has_call("send_key:90:KeyDown"));
    }

    #[test]
    fn load_while_running_inside_repeat_keeps_loop_and_applies_next_start() {
        // Same disturbance without the pause: loading mid-REPEAT
        // cleared the live repeater stack, so ENDREPEAT became a
        // no-op and the body ran once instead of three times.
        let mut s = settings();
        s.number_of_playbacks = 1;
        let mut repeat = RepeatCommand::new();
        repeat.repeat_count = 3;
        let f = fixture(
            s,
            vec![sc(repeat), delay(300), kb(65), sc(EndRepeatCommand), kb(66)],
        );
        f.engine.start();
        std::thread::sleep(Duration::from_millis(100));
        f.engine.load_commands(vec![kb(90)]);
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            5000
        ));
        let keys = send_keys(&f.host);
        assert_eq!(
            keys.iter()
                .filter(|k| k.as_str() == "send_key:65:KeyDown")
                .count(),
            3,
            "running REPEAT truncated by load: {keys:?}"
        );
        assert!(!f.host.has_call("send_key:90:"));
        f.engine.start();
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            3000
        ));
        assert!(f.host.has_call("send_key:90:KeyDown"));
    }

    #[test]
    fn pause_playback_command_pauses_even_when_host_is_noop() {
        // The compiled runner / `--play` host's `pause_playback` is a
        // no-op (HeadlessHost): PAUSE PLAYBACK must still pause the
        // engine itself — like BREAKPOINT's engine-side stop — or the
        // macro silently runs straight through the pause (and the
        // runner strip never pops back on pause). TestHost's
        // `pause_playback` only records, mirroring the headless host.
        let mut s = settings();
        s.number_of_playbacks = 1;
        let f = fixture(s, vec![kb(65), sc(PausePlaybackCommand), kb(66)]);
        f.engine.start();
        assert!(
            wait_for(|| f.engine.is_paused(), 3000),
            "PAUSE PLAYBACK never paused the engine; keys: {:?}",
            send_keys(&f.host)
        );
        // Worker exits at the pause boundary; the next command has
        // not run and no Finished fired yet.
        assert!(wait_for(|| !f.engine.worker_alive(), 3000));
        assert!(!f.host.has_call("send_key:66:"));
        assert_eq!(finished_events(&f.events).len(), 0);
        f.engine.resume();
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            3000
        ));
        assert!(f.host.has_call("send_key:66:KeyDown"));
        assert_eq!(finished_events(&f.events).len(), 1);
    }

    #[test]
    fn pause_playback_handled_by_host_does_not_park_engine() {
        // Terminal `--play`: the host blocks on Enter inside
        // `pause_playback_handled` and reports the pause satisfied.
        // The engine must then continue to the next command instead of
        // also parking paused — there is no strip to resume it, so
        // parking hung the run silently forever.
        let mut s = settings();
        s.number_of_playbacks = 1;
        let f = fixture(s, vec![kb(65), sc(PausePlaybackCommand), kb(66)]);
        f.host.pause_handled.store(true, Ordering::SeqCst);
        f.engine.start();
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            3000
        ));
        assert!(!f.engine.is_paused());
        assert!(f.host.has_call("pb:pause_playback_handled"));
        assert!(f.host.has_call("send_key:66:KeyDown"));
        assert_eq!(finished_events(&f.events).len(), 1);
    }

    #[test]
    fn if_clipboard_false_takes_else_branch() {
        let f = fixture(
            settings(),
            vec![
                sc(IfClipboardCommand {
                    compared_text: "x".into(),
                    contains: false,
                    not_equals: false,
                    compare_type: ClipboardCompareType::Equals,
                }),
                kb(65),
                sc(ElseCommand),
                kb(66),
                sc(EndIfCommand),
                kb(67),
            ],
        );
        f.engine.start();
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            3000
        ));
        // Clipboard empty != "x" -> ELSE branch (66) then after ENDIF (67).
        assert_eq!(
            send_keys(&f.host),
            vec![
                "send_key:66:KeyDown",
                "send_key:67:KeyDown",
                "send_key:162:KeyUp",
                "send_key:161:KeyUp",
                "send_key:164:KeyUp",
                "send_key:67:KeyUp",
                "send_key:66:KeyUp",
            ]
        );
    }

    #[test]
    fn if_clipboard_true_skips_else_branch() {
        let f = fixture(
            settings(),
            vec![
                sc(IfClipboardCommand {
                    compared_text: "x".into(),
                    contains: false,
                    not_equals: false,
                    compare_type: ClipboardCompareType::Equals,
                }),
                kb(65),
                sc(ElseCommand),
                kb(66),
                sc(EndIfCommand),
                kb(67),
            ],
        );
        f.host.set_clipboard("x");
        f.engine.start();
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            3000
        ));
        assert_eq!(
            send_keys(&f.host),
            vec![
                "send_key:65:KeyDown",
                "send_key:67:KeyDown",
                "send_key:162:KeyUp",
                "send_key:161:KeyUp",
                "send_key:164:KeyUp",
                "send_key:67:KeyUp",
                "send_key:65:KeyUp",
            ]
        );
    }

    #[test]
    fn panicking_if_takes_else_branch_not_body() {
        // A condition that cannot be evaluated (host fault panicking
        // out of `process`, e.g. the Windows window-enumeration throw
        // behind IF WINDOW EXISTS) must never run the gated body:
        // the error is reported and playback takes the ELSE branch,
        // depth-counting nested IF/ELSE/ENDIF on the way — the same
        // rule the individually-hardened IF commands apply to their
        // known error conditions.
        struct PanicIf;
        impl MacroCommand for PanicIf {
            fn process(&mut self, _ctx: &mut CommandContext) -> Option<usize> {
                panic!("condition boom");
            }
            fn command_name(&self) -> &'static str {
                "IF PANIC"
            }
            fn to_line(&self) -> String {
                "IF PANIC".into()
            }
            fn kind(&self) -> crate::command::CommandKind {
                crate::command::CommandKind::If
            }
        }
        let inner_if = || {
            sc(IfClipboardCommand {
                compared_text: "x".into(),
                contains: false,
                not_equals: false,
                compare_type: ClipboardCompareType::Equals,
            })
        };
        let f = fixture(
            settings(),
            vec![
                sc(PanicIf),
                inner_if(),
                kb(65),
                sc(ElseCommand),
                kb(66),
                sc(EndIfCommand),
                sc(ElseCommand),
                kb(67),
                sc(EndIfCommand),
                kb(68),
            ],
        );
        f.engine.start();
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            3000
        ));
        let messages = f.host.messages.lock().unwrap();
        assert!(messages
            .iter()
            .any(|m| m.contains("Error executing command 'IF PANIC'")));
        drop(messages);
        // Outer ELSE branch (67) then after the outer ENDIF (68);
        // neither the inner body (65) nor the inner ELSE (66) runs.
        assert_eq!(
            send_keys(&f.host),
            vec![
                "send_key:67:KeyDown",
                "send_key:68:KeyDown",
                "send_key:162:KeyUp",
                "send_key:161:KeyUp",
                "send_key:164:KeyUp",
                "send_key:68:KeyUp",
                "send_key:67:KeyUp",
            ]
        );
    }

    #[test]
    fn pause_releases_block_input_and_resume_continues_at_curr() {
        let mut s = settings();
        s.block_input_on_playback = true;
        s.number_of_playbacks = 1;
        let f = fixture(s, vec![delay(2000), kb(65), kb(66)]);
        f.engine.start();
        assert!(f.host.has_call("block_input:true"));

        // Pause while the DELAY is still sleeping.
        std::thread::sleep(Duration::from_millis(120));
        f.engine.pause();
        // The DELAY deadline freezes while paused (only unpaused
        // time counts), so the worker stays alive inside it instead
        // of the delay expiring behind the "Paused" status.
        std::thread::sleep(Duration::from_millis(200));
        assert!(f.engine.worker_alive());
        assert!(f.engine.is_paused());
        // Pause released the input block.
        let blocks = f.host.calls("block_input:");
        assert!(blocks.contains(&"block_input:false".to_string()));

        f.engine.resume();
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            3000
        ));
        assert_eq!(
            send_keys(&f.host),
            vec![
                "send_key:65:KeyDown",
                "send_key:66:KeyDown",
                "send_key:162:KeyUp",
                "send_key:161:KeyUp",
                "send_key:164:KeyUp",
                "send_key:66:KeyUp",
                "send_key:65:KeyUp",
            ]
        );

        // Progress continued at curr=1 after resume — no restart at 0.
        let currents: Vec<usize> = f
            .events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                PlaybackEvent::ProgressChanged { current, .. } => Some(*current),
                _ => None,
            })
            .collect();
        assert_eq!(currents, vec![1, 2, 3]);
        // Pause released then resume re-acquired the input block.
        let blocks = f.host.calls("block_input:");
        assert_eq!(
            blocks.iter().filter(|b| *b == "block_input:false").count(),
            2 // pause + finish
        );
        assert!(f.host.has_call("block_input:true"));
    }

    #[test]
    fn block_input_failure_warns_once_instead_of_silent_noop() {
        // "Block keyboard/mouse input during playback" on a host
        // that cannot block (macOS has no equivalent, Wayland-native
        // /headless Linux, a refused Windows BlockInput): the bool
        // result used to be discarded at start and resume, so the
        // user believed physical input was blocked while it was
        // free to interfere with the macro. It must queue one
        // backend warning (GUI dialog + stderr), not fail silently
        // and not repeat on resume.
        let mut s = settings();
        s.block_input_on_playback = true;
        s.number_of_playbacks = 1;
        let f = fixture(s, vec![delay(2000), kb(65)]);
        f.host.block_input_ok.store(false, Ordering::SeqCst);
        f.engine.start();
        let warnings = f.host.take_backend_warnings();
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        assert!(
            warnings[0].contains("Block keyboard/mouse"),
            "warnings: {warnings:?}"
        );
        // Pause + resume re-attempts the block; still one warning.
        std::thread::sleep(Duration::from_millis(120));
        f.engine.pause();
        f.engine.resume();
        assert!(f.host.take_backend_warnings().is_empty());
        f.engine.stop();
        assert!(wait_for(|| !f.engine.worker_alive(), 3000));

        // A host that CAN block queues nothing.
        let mut s = settings();
        s.block_input_on_playback = true;
        s.number_of_playbacks = 1;
        let f = fixture(s, vec![kb(65)]);
        f.engine.start();
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            3000
        ));
        assert!(f.host.take_backend_warnings().is_empty());
    }

    #[test]
    fn failed_block_release_is_retained_warned_and_retried() {
        // The host took the block but refuses the release at
        // stop: the result used to be discarded, so physical
        // input stayed blocked with nothing left to retry and no
        // explanation. The failure must warn once, the finish
        // tail's second cleanup pass must retry, and a repeated
        // stop must retry again until the release lands — after
        // which further stops make no spurious host call.
        let mut s = settings();
        s.block_input_on_playback = true;
        s.number_of_playbacks = 1;
        let f = fixture(s, vec![delay(60000), kb(65)]);
        f.engine.start();
        assert!(f.host.has_call("block_input:true"));
        f.host.block_input_release_ok.store(false, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(120));
        f.engine.stop();
        assert!(wait_for(|| !f.engine.worker_alive(), 5000));
        assert_eq!(finished_events(&f.events).len(), 1);
        // Stop's cleanup + finish tail's second pass both tried.
        assert_eq!(
            f.host
                .calls("block_input:")
                .iter()
                .filter(|b| *b == "block_input:false")
                .count(),
            2,
            "calls: {:?}",
            f.host.calls("block_input:")
        );
        let warnings = f.host.take_backend_warnings();
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        assert!(
            warnings[0].contains("block-input-release-failed"),
            "warnings: {warnings:?}"
        );
        // Repeated stop is the manual retry lever.
        f.host.block_input_release_ok.store(true, Ordering::SeqCst);
        f.engine.stop();
        assert_eq!(
            f.host
                .calls("block_input:")
                .iter()
                .filter(|b| *b == "block_input:false")
                .count(),
            3
        );
        f.engine.stop();
        assert_eq!(
            f.host
                .calls("block_input:")
                .iter()
                .filter(|b| *b == "block_input:false")
                .count(),
            3,
            "confirmed release must not be re-attempted"
        );
    }

    #[test]
    fn failed_pause_block_release_warns_and_resume_reblocks() {
        // Pause must unblock; when that release fails the user
        // sits paused with input still blocked. Warn once,
        // retain the block, and let resume re-block (idempotent)
        // and the finish cleanup release it.
        let mut s = settings();
        s.block_input_on_playback = true;
        s.number_of_playbacks = 1;
        let f = fixture(s, vec![delay(2000), kb(65)]);
        f.engine.start();
        std::thread::sleep(Duration::from_millis(120));
        f.host.block_input_release_ok.store(false, Ordering::SeqCst);
        f.engine.pause();
        assert!(f.engine.is_paused());
        let warnings = f.host.take_backend_warnings();
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        assert!(warnings[0].contains("block-input-release-failed"));
        f.host.block_input_release_ok.store(true, Ordering::SeqCst);
        f.engine.resume();
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            5000
        ));
        // start block, pause release (failed), resume re-block,
        // finish release (landed).
        assert_eq!(
            f.host.calls("block_input:"),
            vec![
                "block_input:true",
                "block_input:false",
                "block_input:true",
                "block_input:false",
            ]
        );
        assert!(f.host.take_backend_warnings().is_empty());

        // The landed finish release re-armed the warning: a
        // later run whose release fails warns again instead of
        // staying latched for the host's lifetime.
        f.host.block_input_release_ok.store(false, Ordering::SeqCst);
        f.engine.start();
        std::thread::sleep(Duration::from_millis(120));
        f.engine.stop();
        assert!(wait_for(|| !f.engine.worker_alive(), 5000));
        let warnings = f.host.take_backend_warnings();
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        assert!(warnings[0].contains("block-input-release-failed"));
        f.host.block_input_release_ok.store(true, Ordering::SeqCst);
        f.engine.stop();
    }

    #[test]
    fn panicking_block_release_is_contained_and_retried_at_finish() {
        // A backend panic in the stop cleanup's unblock must not
        // skip the modifier releases, and the retained block is
        // retried by the finish tail's second pass.
        let mut s = settings();
        s.block_input_on_playback = true;
        s.number_of_playbacks = 1;
        let f = fixture(s, vec![delay(60000), kb(65)]);
        f.engine.start();
        std::thread::sleep(Duration::from_millis(120));
        f.host
            .panic_next_block_input_release
            .store(true, Ordering::SeqCst);
        f.engine.stop();
        assert!(wait_for(|| !f.engine.worker_alive(), 5000));
        assert_eq!(finished_events(&f.events).len(), 1);
        for vk in [162, 161, 164] {
            assert!(
                f.host.has_call(&format!("send_key:{vk}:KeyUp")),
                "modifier {vk} release skipped after unblock panic"
            );
        }
        // Panicking attempt at stop + successful retry at finish.
        assert_eq!(
            f.host
                .calls("block_input:")
                .iter()
                .filter(|b| *b == "block_input:false")
                .count(),
            2
        );
        let warnings = f.host.take_backend_warnings();
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        assert!(warnings[0].contains("block-input-release-failed"));
    }

    #[test]
    fn dropping_paused_engine_retries_pending_block_release() {
        // Pause's unblock failed and no key/button is held:
        // dropping the handle abandons the run, so the drop
        // itself must retry the retained release instead of
        // leaving input blocked with nobody left to release it.
        let mut s = settings();
        s.block_input_on_playback = true;
        s.number_of_playbacks = 1;
        let f = fixture(s, vec![delay(60000), kb(65)]);
        f.engine.start();
        std::thread::sleep(Duration::from_millis(120));
        f.host.block_input_release_ok.store(false, Ordering::SeqCst);
        f.engine.pause();
        assert!(f.engine.is_paused());
        let before = f
            .host
            .calls("block_input:")
            .iter()
            .filter(|b| *b == "block_input:false")
            .count();
        f.host.block_input_release_ok.store(true, Ordering::SeqCst);
        let Fixture { engine, host, .. } = f;
        drop(engine);
        let after = host
            .calls("block_input:")
            .iter()
            .filter(|b| *b == "block_input:false")
            .count();
        assert_eq!(after, before + 1, "drop did not retry the release");
    }

    #[test]
    fn pause_status_and_play_status_embed_hotkeys() {
        let f = fixture(settings(), vec![kb(65)]);
        assert!(f.engine.play_status().contains("Ctrl+Q"));
        assert!(f.engine.play_status().contains("Ctrl+P"));
        assert!(f.engine.pause_status().contains("Ctrl+P"));
        assert!(f.engine.pause_status().contains("Ctrl+Q"));
    }

    #[test]
    fn stop_releases_modifiers_cursor_block_keeps_hotkeys() {
        let mut s = settings();
        s.block_input_on_playback = true;
        s.pause_on_mouse = true;
        let f = fixture(s, vec![delay(60000), kb(65)]);
        f.host.set_cursor((100, 200));
        f.engine.start();
        std::thread::sleep(Duration::from_millis(120));
        f.engine.stop();
        assert!(wait_for(|| !f.engine.worker_alive(), 5000));
        assert!(f.engine.is_stopped());
        assert_eq!(finished_events(&f.events).len(), 1);

        // Cursor restored to the saved position.
        assert!(f.host.has_call("set_cursor_pos:100:200"));
        // Stuck modifiers released: LCtrl 0xA2=162, RShift 0xA1=161
        // (KeyboardCommand injects shift as 161), LAlt 0xA4=164.
        for vk in [162, 161, 164] {
            assert!(
                f.host.has_call(&format!("send_key:{vk}:KeyUp")),
                "missing key-up for vk {vk}"
            );
        }
        // Input block released; kb(65) never ran.
        assert!(f.host.has_call("block_input:false"));
        assert!(!f.host.has_call("send_key:65:KeyDown"));
        // `StopPlayback`'s PauseOnMouse branch uninstalls the MOUSE
        // HOOK, never the hotkeys — they stay armed until the strip's
        // FormClosing so the pause hotkey can restart playback (H2).
        assert!(!f.host.has_call("unregister_hotkeys"));
        // C# keeps the 2 ms resolution until FormClosing — stop
        // (= StopPlayback) must NOT end it while the strip stays open.
        assert!(!f.host.has_call("time_end_period:2"));
        // Strip close (FormClosing) ends it, exactly once.
        f.engine.unregister_playback_hotkeys();
        assert!(f.host.has_call("time_end_period:2"));
        assert_eq!(f.host.calls("time_end_period:").len(), 1);
    }

    #[test]
    fn held_keys_reports_press_order_without_buttons() {
        // The paste chord reads this to suspend macro-held
        // modifiers: press order, released keys gone, mouse
        // buttons excluded, re-press moves to the end.
        use crate::primitives::MouseEventCodes;
        let mut held = HeldInput::default();
        held.note_key(161, KeyboardEventType::KeyDown);
        held.note_button(MouseEventCodes::LeftButtonDown);
        held.note_key(164, KeyboardEventType::KeyDown);
        held.note_key(161, KeyboardEventType::KeyUp);
        assert_eq!(held.held_keys(), vec![164]);
        held.note_key(161, KeyboardEventType::KeyDown);
        assert_eq!(held.held_keys(), vec![164, 161]);
    }

    #[test]
    fn finish_releases_held_keys_and_buttons() {
        // A macro that ends (or is aborted) between a recorded
        // KeyDown/ButtonDown and its matching Up must not leave the
        // key/button physically held: only LCONTROL/RSHIFT/LMENU were
        // released, so RCONTROL, ordinary keys and a mid-drag mouse
        // button stayed stuck after playback.
        use crate::primitives::MouseEventCodes;
        let f = fixture(
            settings(),
            vec![
                mouse(MouseEventCodes::LeftButtonDown),
                kb(163), // RCONTROL KeyDown
                kb(65),  // 'A' KeyDown
            ],
        );
        f.engine.start();
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            3000
        ));
        assert!(
            f.host.has_call("send_mouse_button:LeftButtonUp:0"),
            "held mouse button not released: {:?}",
            f.host.calls("send_mouse_button:")
        );
        for vk in [163, 65] {
            assert!(
                f.host.has_call(&format!("send_key:{vk}:KeyUp")),
                "held key {vk} not released: {:?}",
                send_keys(&f.host)
            );
        }
    }

    #[test]
    fn stop_mid_drag_releases_mouse_button() {
        use crate::primitives::MouseEventCodes;
        let f = fixture(
            settings(),
            vec![mouse(MouseEventCodes::LeftButtonDown), delay(60000)],
        );
        f.engine.start();
        assert!(wait_for(
            || f.host.has_call("send_mouse_button:LeftButtonDown:0"),
            3000
        ));
        f.engine.stop();
        assert!(wait_for(|| !f.engine.worker_alive(), 5000));
        assert!(
            f.host.has_call("send_mouse_button:LeftButtonUp:0"),
            "stop mid-drag left the button held: {:?}",
            f.host.calls("send_mouse_button:")
        );
    }

    #[test]
    fn stop_between_registry_note_and_down_injection_still_releases() {
        // The registry note goes out BEFORE a Down injection (so a
        // panicking backend cannot leave it untracked), but a stop
        // landing in that window drains the registry and sends the
        // release BEFORE the Down physically lands — the Down then
        // arrives after the cleanup, nothing tracks it, and the
        // finish-tail drain finds an empty registry: the key/button
        // stays stuck on the desktop. The Down must be re-noted
        // after injection so the finish drain releases it.
        use crate::primitives::MouseEventCodes;
        for (commands, down, up) in [
            (vec![kb(65)], "send_key:65:KeyDown", "send_key:65:KeyUp"),
            (
                vec![mouse(MouseEventCodes::LeftButtonDown)],
                "send_mouse_button:LeftButtonDown:0",
                "send_mouse_button:LeftButtonUp:0",
            ),
        ] {
            let host = TestHost::new();
            let engine = Arc::new(PlaybackEngine::new(
                Box::new(host.clone()),
                Box::new(host.clone()),
                settings(),
            ));
            engine.load_commands(commands);
            let weak = Arc::downgrade(&engine);
            *host.inject_hook.lock().unwrap() = Some(Box::new(move || {
                if let Some(engine) = weak.upgrade() {
                    engine.stop();
                }
            }));
            engine.start();
            assert!(
                wait_for(|| engine.is_stopped() && !engine.worker_alive(), 3000),
                "worker did not finish after in-injection stop"
            );
            let log = host.calls("");
            let down_pos = log
                .iter()
                .position(|e| e == down)
                .unwrap_or_else(|| panic!("down never injected: {log:?}"));
            assert!(
                log[down_pos + 1..].iter().any(|e| e == up),
                "no release after the down that landed past stop cleanup: {log:?}"
            );
        }
    }

    #[test]
    fn stop_mid_drag_releases_button_before_cursor_restore() {
        // Aborting mid-drag must drop the button where the drag
        // currently is, not after warping the cursor back to the
        // pre-playback position (which would drop/select at the
        // restore point).
        use crate::primitives::MouseEventCodes;
        let f = fixture(
            settings(),
            vec![
                mouse(MouseEventCodes::LeftButtonDown),
                sc(MouseCommand {
                    mouse_x: 500,
                    mouse_y: 400,
                    mouse_event_code: MouseEventCodes::Move,
                    ..MouseCommand::default()
                }),
                delay(60000),
            ],
        );
        f.host.set_cursor((50, 60));
        f.engine.start();
        assert!(wait_for(|| f.host.has_call("set_cursor_pos:500:400"), 3000));
        f.engine.stop();
        assert!(wait_for(|| !f.engine.worker_alive(), 5000));
        let log = f.host.calls("");
        let up = log
            .iter()
            .position(|e| e == "send_mouse_button:LeftButtonUp:0")
            .expect("held button released");
        let restore = log
            .iter()
            .position(|e| e == "set_cursor_pos:50:60")
            .expect("cursor restored");
        assert!(
            up < restore,
            "button released after cursor restore: {log:?}"
        );
    }

    #[test]
    fn balanced_input_adds_no_extra_releases() {
        // Click/KeyPress pairs are balanced — finish must not emit
        // releases beyond the three fixed modifier KeyUps.
        use crate::primitives::MouseEventCodes;
        let f = fixture(
            settings(),
            vec![
                mouse(MouseEventCodes::Click),
                sc(KeyboardCommand {
                    key_code: 65,
                    key_event_type: KeyboardEventType::KeyPress,
                }),
            ],
        );
        f.engine.start();
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            3000
        ));
        assert_eq!(
            f.host.calls("send_mouse_button:"),
            vec![
                "send_mouse_button:LeftButtonDown:0",
                "send_mouse_button:LeftButtonUp:0"
            ]
        );
        assert_eq!(
            send_keys(&f.host),
            vec![
                "send_key:65:KeyDown",
                "send_key:65:KeyUp",
                "send_key:162:KeyUp",
                "send_key:161:KeyUp",
                "send_key:164:KeyUp"
            ]
        );
    }

    #[test]
    fn held_release_fault_is_retained_and_retried_on_restart() {
        // The finish cleanup drains the held-input registry, then
        // injects the releases: if a release itself faults (host
        // panic), the entry must not be lost with the drain — the
        // key may still be physically down and nothing would ever
        // retry it. The retained entry is released when the next
        // run starts, before that run injects anything.
        let f = fixture(settings(), vec![kb(65)]);
        *f.host.fail_next_key_up.lock().unwrap() = Some(65);
        f.engine.start();
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            3000
        ));
        assert_eq!(
            send_keys(&f.host),
            vec![
                "send_key:65:KeyDown",
                "send_key:162:KeyUp",
                "send_key:161:KeyUp",
                "send_key:164:KeyUp",
                // The held 65 release faulted and was not recorded.
            ]
        );
        f.engine.start();
        assert!(wait_for(
            || finished_events(&f.events).len() == 2 && !f.engine.worker_alive(),
            3000
        ));
        assert_eq!(
            send_keys(&f.host),
            vec![
                "send_key:65:KeyDown",
                "send_key:162:KeyUp",
                "send_key:161:KeyUp",
                "send_key:164:KeyUp",
                // Leftover from the faulted cleanup, released at
                // restart before the new run's own KeyDown.
                "send_key:65:KeyUp",
                "send_key:65:KeyDown",
                "send_key:162:KeyUp",
                "send_key:161:KeyUp",
                "send_key:164:KeyUp",
                "send_key:65:KeyUp",
            ]
        );
    }

    #[test]
    fn held_release_checked_failure_is_retained_and_retried_on_restart() {
        // A backend release that fails WITHOUT panicking (the
        // checked injection reports the event never landed) must
        // keep the registry entry, exactly like a faulting one:
        // otherwise the key/button stays physically held while
        // every later cleanup pass believes it was released.
        use crate::primitives::MouseEventCodes;
        let f = fixture(
            settings(),
            vec![kb(65), mouse(MouseEventCodes::LeftButtonDown)],
        );
        *f.host.fail_next_key_up_checked.lock().unwrap() = vec![65];
        f.host
            .fail_next_button_up_checked
            .store(true, Ordering::SeqCst);
        f.engine.start();
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            3000
        ));
        // Neither failed release landed.
        assert!(!f.host.has_call("send_key:65:KeyUp"));
        assert!(!f.host.has_call("send_mouse_button:LeftButtonUp:0"));
        // Restart retries the leftovers before the new run injects.
        f.engine.start();
        assert!(wait_for(
            || finished_events(&f.events).len() == 2 && !f.engine.worker_alive(),
            3000
        ));
        let log = f.host.calls("");
        let retry_key = log
            .iter()
            .position(|e| e == "send_key:65:KeyUp")
            .expect("retained key release retried");
        let retry_button = log
            .iter()
            .position(|e| e == "send_mouse_button:LeftButtonUp:0")
            .expect("retained button release retried");
        let second_down = log
            .iter()
            .rposition(|e| e == "send_key:65:KeyDown")
            .expect("second run pressed the key");
        assert!(
            retry_key < second_down && retry_button < second_down,
            "leftovers not released before the restart injected: {log:?}"
        );
        // The second run's own held input released at its finish:
        // exactly two landed releases of each.
        assert_eq!(log.iter().filter(|e| *e == "send_key:65:KeyUp").count(), 2);
        assert_eq!(
            log.iter()
                .filter(|e| *e == "send_mouse_button:LeftButtonUp:0")
                .count(),
            2
        );
    }

    #[test]
    fn repeated_stop_retries_retained_held_release() {
        // A held key/button whose finish-cleanup release failed
        // stays registered for a later retry — but the only
        // retries were restart, engine drop and interrupt. The
        // abort press itself (strip stop button / abort hotkey,
        // both funnel into `stop()`) dropped on the repeated-stop
        // early return, which retried only the input block, so a
        // stuck modifier stayed down however often the user
        // pressed abort. A repeated stop must drain the retained
        // registry too, without re-running the single-shot
        // cleanup (no second fixed-modifier KeyUps, no second
        // Finished).
        use crate::primitives::MouseEventCodes;
        let f = fixture(
            settings(),
            vec![kb(65), mouse(MouseEventCodes::LeftButtonDown)],
        );
        *f.host.fail_next_key_up_checked.lock().unwrap() = vec![65];
        f.host
            .fail_next_button_up_checked
            .store(true, Ordering::SeqCst);
        f.engine.start();
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            3000
        ));
        // Both finish-cleanup releases failed and landed nothing.
        assert!(!f.host.has_call("send_key:65:KeyUp"));
        assert!(!f.host.has_call("send_mouse_button:LeftButtonUp:0"));
        // The repeated abort press retries the retained releases.
        f.engine.stop();
        assert!(
            f.host.has_call("send_key:65:KeyUp"),
            "repeated stop did not retry the retained key release: {:?}",
            send_keys(&f.host)
        );
        assert!(f.host.has_call("send_mouse_button:LeftButtonUp:0"));
        // Single-shot cleanup did not re-run: each fixed modifier
        // released exactly once, Finished emitted exactly once.
        for vk in [162, 161, 164] {
            assert_eq!(
                send_keys(&f.host)
                    .iter()
                    .filter(|e| *e == &format!("send_key:{vk}:KeyUp"))
                    .count(),
                1,
                "fixed modifier {vk} re-released on repeated stop"
            );
        }
        assert_eq!(finished_events(&f.events).len(), 1);
        // A further stop with an empty registry injects nothing.
        let before = f.host.calls("").len();
        f.engine.stop();
        assert_eq!(f.host.calls("").len(), before);
    }

    #[test]
    fn macro_key_up_checked_failure_keeps_entry_for_finish_cleanup() {
        // The macro's own KeyUp failing without panicking must not
        // clear the registry: the key is still physically down and
        // the finish cleanup is the retry.
        let up = sc(KeyboardCommand {
            key_code: 65,
            key_event_type: KeyboardEventType::KeyUp,
        });
        let f = fixture(settings(), vec![kb(65), up]);
        *f.host.fail_next_key_up_checked.lock().unwrap() = vec![65];
        f.engine.start();
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            3000
        ));
        assert_eq!(
            send_keys(&f.host),
            vec![
                "send_key:65:KeyDown",
                // The authored KeyUp failed checked and landed
                // nothing; the finish cleanup retries it after the
                // fixed modifiers.
                "send_key:162:KeyUp",
                "send_key:161:KeyUp",
                "send_key:164:KeyUp",
                "send_key:65:KeyUp",
            ]
        );
    }

    #[test]
    fn fixed_modifier_checked_failure_is_retained_and_retried() {
        // The fixed-modifier KeyUps are unconditional and
        // single-shot per run: a checked failure (backend reports
        // the release never landed) used to be forgotten, so a
        // modifier stuck without a registry entry stayed down
        // with nothing left to retry it. The failed modifier must
        // be retained like a macro-held key: the drain in the
        // same cleanup retries it, and if that fails too the
        // entry survives to the restart.
        let f = fixture(settings(), vec![kb(65)]);
        // LCONTROL fails the fixed release AND the same-cleanup
        // drain retry.
        *f.host.fail_next_key_up_checked.lock().unwrap() = vec![162, 162];
        f.engine.start();
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            3000
        ));
        assert_eq!(
            send_keys(&f.host),
            vec![
                "send_key:65:KeyDown",
                // No 162 KeyUp landed; 161/164 released as usual
                // and the macro's held 65 drained after them.
                "send_key:161:KeyUp",
                "send_key:164:KeyUp",
                "send_key:65:KeyUp",
            ]
        );
        // Restart retries the retained modifier before the new
        // run injects anything.
        f.engine.start();
        assert!(wait_for(
            || finished_events(&f.events).len() == 2 && !f.engine.worker_alive(),
            3000
        ));
        assert_eq!(
            send_keys(&f.host),
            vec![
                "send_key:65:KeyDown",
                "send_key:161:KeyUp",
                "send_key:164:KeyUp",
                "send_key:65:KeyUp",
                // Retained fixed modifier, released at restart.
                "send_key:162:KeyUp",
                "send_key:65:KeyDown",
                "send_key:162:KeyUp",
                "send_key:161:KeyUp",
                "send_key:164:KeyUp",
                "send_key:65:KeyUp",
            ]
        );
    }

    #[test]
    fn fixed_modifier_release_fault_is_retried_in_same_cleanup() {
        // Same retention for a fixed-modifier release that
        // faults (host panic) instead of reporting failure: the
        // drain right after retries it in the same cleanup pass.
        let f = fixture(settings(), vec![kb(65)]);
        *f.host.fail_next_key_up.lock().unwrap() = Some(164);
        f.engine.start();
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            3000
        ));
        assert_eq!(
            send_keys(&f.host),
            vec![
                "send_key:65:KeyDown",
                "send_key:162:KeyUp",
                "send_key:161:KeyUp",
                // The fixed 164 release faulted; the held drain
                // retries it (ahead of 65: retained last, drained
                // first) instead of forgetting it.
                "send_key:164:KeyUp",
                "send_key:65:KeyUp",
            ]
        );
    }

    #[test]
    fn dropping_or_interrupting_faulted_first_start_retries_retained_release() {
        // A first start that faults before the worker spawns
        // (here hotkey registration) runs the finish cleanup with
        // `has_started` still false. When that cleanup's fixed
        // LCONTROL release also fails, the modifier is retained
        // in the held registry — but the drop and interrupt
        // cleanups both early-returned on `!has_started`, so
        // abandoning the engine (or quitting / a signal) lost
        // the only retry and left the modifier possibly stuck,
        // unlike `stop()`, whose never-played arm already
        // retries retained state from exactly this fault.
        for interrupt in [false, true] {
            let f = fixture(settings(), vec![kb(65)]);
            f.host
                .panic_on_hotkey_register
                .store(true, Ordering::SeqCst);
            // LCONTROL fails the fixed release AND the
            // same-cleanup drain retry, so it stays retained.
            *f.host.fail_next_key_up_checked.lock().unwrap() = vec![162, 162];
            let result =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f.engine.start()));
            assert!(result.is_err());
            assert!(
                !f.host.has_call("send_key:162:KeyUp"),
                "retained modifier unexpectedly released: {:?}",
                send_keys(&f.host)
            );
            if interrupt {
                f.engine.shared.interrupt_cleanup();
                assert!(
                    f.host.has_call("send_key:162:KeyUp"),
                    "interrupt after faulted first start did not retry \
                     the retained release: {:?}",
                    send_keys(&f.host)
                );
            } else {
                let Fixture { engine, host, .. } = f;
                drop(engine);
                assert!(
                    host.has_call("send_key:162:KeyUp"),
                    "dropping after faulted first start did not retry \
                     the retained release: {:?}",
                    send_keys(&host)
                );
            }
        }
    }

    #[test]
    fn dropping_paused_engine_releases_held_key() {
        // A paused run keeps held input for resume, but dropping
        // the engine abandons the run: nothing will ever resume or
        // stop it, so the drop itself must let the key go.
        let f = fixture(settings(), vec![kb(65), delay(300), kb(66)]);
        f.engine.start();
        assert!(wait_for(|| f.host.has_call("send_key:65:KeyDown"), 3000));
        f.engine.pause();
        assert!(wait_for(|| f.engine.is_paused(), 3000));
        std::thread::sleep(Duration::from_millis(150));
        assert!(!f.host.has_call("send_key:65:KeyUp"));
        let Fixture { engine, host, .. } = f;
        drop(engine);
        assert!(
            host.has_call("send_key:65:KeyUp"),
            "dropping a paused engine left the key held: {:?}",
            send_keys(&host)
        );
        // The abandoned run must not continue into the next command.
        std::thread::sleep(Duration::from_millis(600));
        assert!(!host.has_call("send_key:66:KeyDown"));
    }

    #[test]
    fn dropping_running_engine_does_not_release_held_key_early() {
        // Dropping the handle mid-run must not yank held input out
        // from under the worker: the run continues and its finish
        // cleanup releases as usual.
        let f = fixture(settings(), vec![kb(65), delay(1500)]);
        f.engine.start();
        assert!(wait_for(|| f.host.has_call("send_key:65:KeyDown"), 3000));
        let Fixture { engine, host, .. } = f;
        drop(engine);
        std::thread::sleep(Duration::from_millis(200));
        assert!(
            !host.has_call("send_key:65:KeyUp"),
            "drop released a running macro's held key: {:?}",
            send_keys(&host)
        );
        assert!(
            wait_for(|| host.has_call("send_key:65:KeyUp"), 3000),
            "finish after drop never released the held key: {:?}",
            send_keys(&host)
        );
    }

    #[test]
    fn pause_keeps_held_key_and_stop_while_paused_releases_it() {
        // Pause must not release held input (resume continues the
        // same chord/drag), but stop from the paused state must:
        // the worker has already exited, so stop's own cleanup is
        // the only release path.
        let f = fixture(settings(), vec![kb(65), delay(60000), kb(66)]);
        f.engine.start();
        assert!(wait_for(|| f.host.has_call("send_key:65:KeyDown"), 3000));
        f.engine.pause();
        assert!(wait_for(|| f.engine.is_paused(), 3000));
        std::thread::sleep(Duration::from_millis(150));
        assert!(
            !f.host.has_call("send_key:65:KeyUp"),
            "pause released the held key: {:?}",
            send_keys(&f.host)
        );
        f.engine.stop();
        assert!(wait_for(|| !f.engine.worker_alive(), 5000));
        assert!(
            f.host.has_call("send_key:65:KeyUp"),
            "stop while paused left the key held: {:?}",
            send_keys(&f.host)
        );
        assert!(!f.host.has_call("send_key:66:KeyDown"));
    }

    #[test]
    fn double_down_single_up_and_stray_up_add_no_cleanup_releases() {
        // A repeated KeyDown for one key is one held entry: the
        // macro's single KeyUp releases it, and finish must not
        // emit a second release for it. A KeyUp for a key that was
        // never pressed is injected as authored, once, and likewise
        // leaves nothing for the cleanup.
        let up = |vk: i32| {
            sc(KeyboardCommand {
                key_code: vk,
                key_event_type: KeyboardEventType::KeyUp,
            })
        };
        let f = fixture(settings(), vec![kb(65), kb(65), up(65), up(66)]);
        f.engine.start();
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            3000
        ));
        assert_eq!(
            send_keys(&f.host),
            vec![
                "send_key:65:KeyDown",
                "send_key:65:KeyDown",
                "send_key:65:KeyUp",
                "send_key:66:KeyUp",
                "send_key:162:KeyUp",
                "send_key:161:KeyUp",
                "send_key:164:KeyUp",
            ]
        );
    }

    #[test]
    fn command_fault_between_down_and_up_keeps_held_state() {
        // A command faulting while a key is held is reported and
        // playback continues; the held state must survive it so
        // the macro's later KeyUp is the release that lands, with
        // no extra cleanup release at finish.
        struct PanicCommand;
        impl MacroCommand for PanicCommand {
            fn process(&mut self, _ctx: &mut CommandContext) -> Option<usize> {
                panic!("boom");
            }
            fn command_name(&self) -> &'static str {
                "PANIC"
            }
            fn to_line(&self) -> String {
                "PANIC".into()
            }
        }
        let f = fixture(
            settings(),
            vec![
                kb(65),
                sc(PanicCommand),
                sc(KeyboardCommand {
                    key_code: 65,
                    key_event_type: KeyboardEventType::KeyUp,
                }),
            ],
        );
        f.engine.start();
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            3000
        ));
        assert_eq!(
            send_keys(&f.host),
            vec![
                "send_key:65:KeyDown",
                "send_key:65:KeyUp",
                "send_key:162:KeyUp",
                "send_key:161:KeyUp",
                "send_key:164:KeyUp",
            ]
        );
    }

    #[test]
    fn pause_mid_drag_keeps_button_and_resume_completes_it() {
        // Mouse analogue of the held-key pause pin: pausing between
        // a button-down and its up must not release the button
        // (resume continues the same drag), and the resumed run's
        // own button-up is the only release — finish adds none.
        use crate::primitives::MouseEventCodes;
        let f = fixture(
            settings(),
            vec![
                mouse(MouseEventCodes::LeftButtonDown),
                delay(500),
                mouse(MouseEventCodes::LeftButtonUp),
            ],
        );
        f.engine.start();
        assert!(wait_for(
            || f.host.has_call("send_mouse_button:LeftButtonDown:0"),
            3000
        ));
        f.engine.pause();
        assert!(wait_for(|| f.engine.is_paused(), 3000));
        std::thread::sleep(Duration::from_millis(200));
        assert!(
            !f.host.has_call("send_mouse_button:LeftButtonUp:0"),
            "pause released the held button: {:?}",
            f.host.calls("send_mouse_button:")
        );
        f.engine.resume();
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            3000
        ));
        assert_eq!(
            f.host.calls("send_mouse_button:"),
            vec![
                "send_mouse_button:LeftButtonDown:0",
                "send_mouse_button:LeftButtonUp:0",
            ]
        );
    }

    #[test]
    fn double_down_stray_up_and_unmatched_middle_button() {
        // A repeated button-down is one held entry: the macro's
        // single up releases it and finish emits no second release.
        // A stray up (no recorded press) is injected as authored,
        // once. An unmatched middle-button down at finish is
        // released as MiddleButtonUp — the right/middle arms of the
        // held registry, not just the left button the stop/finish
        // pins exercise.
        use crate::primitives::MouseEventCodes;
        let f = fixture(
            settings(),
            vec![
                mouse(MouseEventCodes::RightButtonDown),
                mouse(MouseEventCodes::RightButtonDown),
                mouse(MouseEventCodes::RightButtonUp),
                mouse(MouseEventCodes::MiddleButtonUp),
                mouse(MouseEventCodes::MiddleButtonDown),
            ],
        );
        f.engine.start();
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            3000
        ));
        assert_eq!(
            f.host.calls("send_mouse_button:"),
            vec![
                "send_mouse_button:RightButtonDown:0",
                "send_mouse_button:RightButtonDown:0",
                "send_mouse_button:RightButtonUp:0",
                "send_mouse_button:MiddleButtonUp:0",
                "send_mouse_button:MiddleButtonDown:0",
                "send_mouse_button:MiddleButtonUp:0",
            ]
        );
    }

    #[test]
    fn command_fault_between_button_down_and_up_keeps_held_state() {
        // A command faulting mid-drag is reported and playback
        // continues; the held button must survive it so the macro's
        // later button-up is the release that lands, with no extra
        // cleanup release at finish.
        use crate::primitives::MouseEventCodes;
        struct PanicCommand;
        impl MacroCommand for PanicCommand {
            fn process(&mut self, _ctx: &mut CommandContext) -> Option<usize> {
                panic!("boom");
            }
            fn command_name(&self) -> &'static str {
                "PANIC"
            }
            fn to_line(&self) -> String {
                "PANIC".into()
            }
        }
        let f = fixture(
            settings(),
            vec![
                mouse(MouseEventCodes::LeftButtonDown),
                sc(PanicCommand),
                mouse(MouseEventCodes::LeftButtonUp),
            ],
        );
        f.engine.start();
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            3000
        ));
        assert_eq!(
            f.host.calls("send_mouse_button:"),
            vec![
                "send_mouse_button:LeftButtonDown:0",
                "send_mouse_button:LeftButtonUp:0",
            ]
        );
    }

    #[test]
    fn double_stop_and_finish_cleanup_input_once() {
        // Abort runs the StopPlayback cleanup immediately, then the
        // worker's `finish_tail` ran it AGAIN: a second cursor
        // restore (yanking the cursor back after the user had
        // already taken control during a long in-flight command),
        // a second round of fixed modifier KeyUps (releasing
        // modifiers the user was physically holding by then) and a
        // second `block_input(false)`. A repeated `stop()` was
        // already dropped by the `is_stopped` swap; the
        // stop→finish pair must be single-shot too.
        let mut s = settings();
        s.block_input_on_playback = true;
        let f = fixture(s, vec![delay(60000), kb(65)]);
        f.host.set_cursor((100, 200));
        f.engine.start();
        std::thread::sleep(Duration::from_millis(120));
        f.engine.stop();
        f.engine.stop();
        assert!(wait_for(|| !f.engine.worker_alive(), 5000));
        assert_eq!(finished_events(&f.events).len(), 1);
        assert_eq!(
            f.host
                .calls("")
                .iter()
                .filter(|c| *c == "set_cursor_pos:100:200")
                .count(),
            1,
            "cursor restored more than once: {:?}",
            f.host.calls("set_cursor_pos:")
        );
        for vk in [162, 161, 164] {
            assert_eq!(
                f.host
                    .calls("")
                    .iter()
                    .filter(|c| *c == &format!("send_key:{vk}:KeyUp"))
                    .count(),
                1,
                "modifier {vk} released more than once: {:?}",
                send_keys(&f.host)
            );
        }
        assert_eq!(
            f.host
                .calls("")
                .iter()
                .filter(|c| *c == "block_input:false")
                .count(),
            1,
            "input block released more than once: {:?}",
            f.host.calls("block_input:")
        );
    }

    #[test]
    fn dont_restore_mouse_position_skips_cursor_restore() {
        let mut s = settings();
        s.pause_on_mouse = false;
        let f = fixture(s, vec![delay(60000), kb(65)]);
        f.host.set_cursor((50, 60));
        f.engine.set_dont_restore_mouse_position(true);
        f.engine.start();
        std::thread::sleep(Duration::from_millis(80));
        f.engine.stop();
        assert!(wait_for(|| !f.engine.worker_alive(), 5000));
        assert!(!f.host.has_call("set_cursor_pos:50:60"));
    }

    #[test]
    fn first_screen_command_pauses_300ms() {
        let f = fixture(settings(), vec![sc(FindImageCommand::default()), kb(65)]);
        let start = std::time::Instant::now();
        f.engine.start();
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            3000
        ));
        assert!(start.elapsed() >= Duration::from_millis(280));
        assert_eq!(
            send_keys(&f.host),
            vec![
                "send_key:65:KeyDown",
                "send_key:162:KeyUp",
                "send_key:161:KeyUp",
                "send_key:164:KeyUp",
                "send_key:65:KeyUp",
            ]
        );
    }

    #[test]
    fn second_screen_command_does_not_pause() {
        // A non-screen first command means first_screen_cmd stays armed
        // until the FIRST screen-kind command — which here is second.
        let f = fixture(
            settings(),
            vec![kb(64), sc(FindImageCommand::default()), kb(65)],
        );
        let start = std::time::Instant::now();
        f.engine.start();
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            3000
        ));
        // Still 300ms — the delay applies to the first screen command
        // wherever it appears, not just at index 0.
        assert!(start.elapsed() >= Duration::from_millis(280));
        assert_eq!(
            send_keys(&f.host),
            vec![
                "send_key:64:KeyDown",
                "send_key:65:KeyDown",
                "send_key:162:KeyUp",
                "send_key:161:KeyUp",
                "send_key:164:KeyUp",
                "send_key:65:KeyUp",
                "send_key:64:KeyUp",
            ]
        );
    }

    #[test]
    fn resume_does_not_repause_before_next_screen_command() {
        // The 300 ms pre-screen-command pause belongs to the FIRST
        // screen command of the whole playback. Pause/resume spawns a
        // fresh worker for the SAME playback (curr/repeaters/count all
        // persist), so the screen command after the resume must not
        // pay the 300 ms again.
        let f = fixture(
            settings(),
            vec![
                sc(FindImageCommand::default()),
                sc(PausePlaybackCommand),
                sc(FindImageCommand::default()),
                kb(65),
            ],
        );
        f.engine.start();
        assert!(wait_for(
            || f.engine.is_paused() && !f.engine.worker_alive(),
            3000
        ));
        let resumed = std::time::Instant::now();
        f.engine.resume();
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            3000
        ));
        assert!(
            resumed.elapsed() < Duration::from_millis(280),
            "resume re-paid the first-screen-command pause: {:?}",
            resumed.elapsed()
        );
    }

    #[test]
    fn pause_during_first_screen_delay_parks_before_screen_command() {
        // The 300 ms pre-screen delay sits AFTER the command-boundary
        // pause check, so a pause landing inside it used to let the
        // screen command itself execute behind the "Paused" status
        // (cursor yank / capture) before the next boundary parked.
        // The worker
        // must park before the screen command instead; resume then
        // runs it without re-paying the delay.
        // A leading keyboard command makes the delay window
        // observable: once it has sent, the worker is at (or inside)
        // the 300 ms pre-screen delay, so pausing 100 ms later lands
        // inside the delay, past the boundary check.
        let f = fixture(
            settings(),
            vec![kb(64), sc(FindImageCommand::default()), kb(65)],
        );
        f.engine.start();
        assert!(wait_for(|| f.host.has_call("send_key:64:KeyDown"), 3000));
        std::thread::sleep(Duration::from_millis(100));
        f.engine.pause();
        // Well past the 300 ms delay: the screen command itself may
        // not have executed (its ProgressChanged is current == 2).
        std::thread::sleep(Duration::from_millis(450));
        assert!(f.engine.is_paused());
        assert!(
            !f.events.lock().unwrap().iter().any(|e| matches!(
                e,
                PlaybackEvent::ProgressChanged { current: 2, .. }
            )),
            "screen command executed while paused: {:?}",
            f.events.lock().unwrap()
        );
        assert!(!f.host.has_call("send_key:65:KeyDown"));
        f.engine.resume();
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            3000
        ));
        assert!(f.host.has_call("send_key:65:KeyDown"));
    }

    #[test]
    fn stop_during_first_screen_delay_is_prompt() {
        // The 300 ms pre-screen delay slept uninterruptibly, so an
        // abort landing inside it only took effect ~300 ms later.
        // Stop must break the delay within one slice.
        let f = fixture(settings(), vec![sc(FindImageCommand::default()), kb(65)]);
        let start = std::time::Instant::now();
        f.engine.start();
        std::thread::sleep(Duration::from_millis(50));
        f.engine.stop();
        assert!(wait_for(|| !f.engine.worker_alive(), 3000));
        assert!(
            start.elapsed() < Duration::from_millis(250),
            "stop waited out the first-screen delay: {:?}",
            start.elapsed()
        );
        assert!(!f.host.has_call("send_key:65:KeyDown"));
    }

    #[test]
    fn infinite_playback_aborts_on_stop() {
        let mut s = settings();
        s.number_of_playbacks = 0; // infinite
        let progress = Arc::new(AtomicUsize::new(0));
        let f = fixture(
            s,
            vec![
                sc(LabelCommand {
                    label_name: "x".into(),
                }),
                sc(GotoCommand {
                    label_name: "x".into(),
                }),
            ],
        );
        let progress2 = progress.clone();
        f.engine.add_event_handler(move |e| {
            if matches!(e, PlaybackEvent::ProgressChanged { .. }) {
                progress2.fetch_add(1, Ordering::SeqCst);
            }
        });
        f.engine.start();
        std::thread::sleep(Duration::from_millis(150));
        f.engine.stop();
        assert!(wait_for(|| !f.engine.worker_alive(), 3000));
        assert_eq!(finished_events(&f.events).len(), 1);
        assert!(progress.load(Ordering::SeqCst) > 10);
    }

    #[test]
    fn panicking_command_reports_error_and_continues() {
        struct PanicCommand;
        impl MacroCommand for PanicCommand {
            fn process(&mut self, _ctx: &mut CommandContext) -> Option<usize> {
                panic!("boom");
            }
            fn command_name(&self) -> &'static str {
                "PANIC"
            }
            fn to_line(&self) -> String {
                "PANIC".into()
            }
        }
        let f = fixture(settings(), vec![sc(PanicCommand), kb(65)]);
        f.engine.start();
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            3000
        ));
        let messages = f.host.messages.lock().unwrap();
        assert!(messages
            .iter()
            .any(|m| m.contains("Error executing command 'PANIC'")));
        drop(messages);
        assert_eq!(
            send_keys(&f.host),
            vec![
                "send_key:65:KeyDown",
                "send_key:162:KeyUp",
                "send_key:161:KeyUp",
                "send_key:164:KeyUp",
                "send_key:65:KeyUp",
            ]
        );
        assert_eq!(finished_events(&f.events).len(), 1);
    }

    #[test]
    fn pause_on_mouse_triggers_pause() {
        let mut s = settings();
        s.pause_on_mouse = true;
        let f = fixture(s, vec![delay(3000), kb(65)]);
        f.host.set_cursor((0, 0));
        f.engine.start();

        // Keep the cursor moving for ~1.2s at a ~3ms cadence. The 15ms
        // poll detects a change nearly every sample, so consecutive
        // counted moves stay ~15ms apart — far inside the <50ms gap
        // budget even when the mover thread is starved (a fixed 10ms
        // stepper could stall past 50ms and reset the counter).
        let mover = f.host.clone();
        let mover_thread = std::thread::spawn(move || {
            for i in 1..=400 {
                mover.set_cursor((i % 50, 0));
                std::thread::sleep(Duration::from_millis(3));
            }
        });

        assert!(wait_for(|| f.engine.is_paused(), 3000));
        mover_thread.join().unwrap();
        // The DELAY freezes while paused; the worker stays alive in
        // it and resume continues the remaining delay.
        assert!(f.engine.worker_alive());
        f.engine.resume();
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            8000
        ));
        assert_eq!(
            send_keys(&f.host),
            vec![
                "send_key:65:KeyDown",
                "send_key:162:KeyUp",
                "send_key:161:KeyUp",
                "send_key:164:KeyUp",
                "send_key:65:KeyUp",
            ]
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

    #[test]
    fn notify_mouse_move_at_honors_pause_on_mouse_setting() {
        // The poll thread's injected-move-stale branch feeds
        // `notify_mouse_move_at` directly, bypassing `notify_mouse_move`;
        // the specified PauseOnMouse check must apply on that path too.
        let mut s = settings();
        s.pause_on_mouse = false;
        let f = fixture(s, vec![delay(60000), kb(65)]);
        f.engine.start();
        for i in 0..12i64 {
            f.engine.shared.notify_mouse_move_at(i * 10);
        }
        std::thread::sleep(Duration::from_millis(50));
        assert!(!f.engine.is_paused());
        f.engine.stop();
        assert!(wait_for(|| !f.engine.worker_alive(), 5000));

        // Same feed with the setting ON pauses (>4 moves, <50ms gaps).
        let mut s = settings();
        s.pause_on_mouse = true;
        let f = fixture(s, vec![delay(60000), kb(65)]);
        f.engine.start();
        for i in 0..12i64 {
            f.engine.shared.notify_mouse_move_at(i * 10);
        }
        assert!(wait_for(|| f.engine.is_paused(), 2000));
        f.engine.stop();
        assert!(wait_for(|| !f.engine.worker_alive(), 5000));
    }

    #[test]
    fn pause_after_finish_is_dropped() {
        // A stale pause (queued PauseOnMouse burst, late host
        // callback) landing after the run finished must not flip
        // the engine back to paused or emit a Paused status after
        // Finished — the strip reads that as a resumable pause.
        let mut s = settings();
        s.pause_on_mouse = true;
        s.number_of_playbacks = 1;
        let f = fixture(s, vec![kb(65)]);
        f.engine.start();
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            3000
        ));
        f.engine.pause();
        for i in 0..12i64 {
            f.engine.shared.notify_mouse_move_at(i * 10);
        }
        assert!(!f.engine.is_paused());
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
        assert!(
            !statuses.iter().any(|t| t.starts_with("Paused.")),
            "stale pause emitted Paused after finish: {statuses:?}"
        );
    }

    #[test]
    fn duplicate_pause_emits_paused_once() {
        // Repeated pause requests while already paused (mouse
        // bursts, double strip clicks) emit one Paused status.
        let f = fixture(settings(), vec![delay(60000), kb(65)]);
        f.engine.start();
        f.engine.pause();
        f.engine.pause();
        assert!(f.engine.is_paused());
        let paused_statuses = f
            .events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| matches!(e, PlaybackEvent::StatusChanged(t) if t.starts_with("Paused.")))
            .count();
        assert_eq!(paused_statuses, 1);
        f.engine.stop();
        assert!(wait_for(|| !f.engine.worker_alive(), 5000));
    }

    #[test]
    fn pause_on_mouse_prefers_host_move_watch_over_poll() {
        // Host provides an event-driven move watch (Windows LL hook):
        // per-event ticks feed the >4/<50 ms rule with NO cursor motion
        // for a poll to see, and the watch drops on stop so the hook
        // slot frees (C# uninstalls its mouse hook on stop).
        let mut s = settings();
        s.pause_on_mouse = true;
        let f = fixture(s, vec![delay(60000), kb(65)]);
        f.host.mouse_watch_ok.store(true, Ordering::SeqCst);
        f.engine.start();
        assert!(f.host.has_call("watch_mouse_moves"));
        // Burst inside one 15 ms poll tick: 6 moves 2 ms apart.
        for i in 0..6i64 {
            assert!(f.host.fire_mouse_move(1000 + i * 2));
        }
        assert!(wait_for(|| f.engine.is_paused(), 2000));
        // Moves while paused don't count (hook uninstalled in C#):
        // resume, then a fresh burst is needed to pause again.
        f.engine.resume();
        assert!(wait_for(|| !f.engine.is_paused(), 2000));
        for i in 0..6i64 {
            assert!(f.host.fire_mouse_move(5000 + i * 2));
        }
        assert!(wait_for(|| f.engine.is_paused(), 2000));
        f.engine.stop();
        assert!(wait_for(|| !f.engine.worker_alive(), 5000));
        assert!(!f.host.fire_mouse_move(9000), "watch dropped on stop");
    }

    #[test]
    fn wait_for_user_calls_playback_wait_hooks() {
        let mut s = settings();
        s.number_of_playbacks = 1;
        let f = fixture(
            s,
            vec![sc(WaitForUserCommand {
                wait_for_anything: true,
                key: 88,
                modifiers: HotkeyModifiers::ALT | HotkeyModifiers::CONTROL,
                pause_in_milliseconds: 0,
            })],
        );
        f.engine.start();
        // Simulate user input to release the wait. Retry until the
        // worker registers the input watch — a single fire after a fixed
        // sleep can land before `watch_any_input` runs when the worker
        // thread is starved. `fire_watch` consumes nothing while no
        // watch is registered.
        let host2 = f.host.clone();
        std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while std::time::Instant::now() < deadline {
                if host2.fire_watch() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        let ok = wait_for(|| f.engine.is_stopped() && !f.engine.worker_alive(), 5000);
        if !ok {
            f.engine.stop();
        }
        assert!(ok);
        let log = f.host.log.lock().unwrap().clone();
        let pause_pos = log.iter().position(|e| e == "pb:pause_play_wait_for_user");
        let resume_pos = log.iter().position(|e| e == "pb:resume_play_wait_for_user");
        assert!(pause_pos.is_some() && resume_pos.is_some());
        assert!(pause_pos.unwrap() < resume_pos.unwrap());
        assert_eq!(finished_events(&f.events).len(), 1);
    }

    /// `PlaybackForm.PausePlayWaitForUser`/`ResumePlayWaitForUser`
    /// set `StatusText` to `"Waiting for user..."` then restore
    /// `_playStatus`. This implementation emits those
    /// transitions as `StatusChanged` events engine-side so headless
    /// consumers — the compiled-runner strip, which only sees
    /// `PlaybackEvent`s — get the same status text the UI host sets
    /// through its `PlaybackHost` callback (bead `-kg5`).
    #[test]
    fn wait_for_user_emits_waiting_then_play_status() {
        let mut s = settings();
        s.number_of_playbacks = 1;
        let f = fixture(
            s,
            vec![sc(WaitForUserCommand {
                wait_for_anything: true,
                key: 88,
                modifiers: HotkeyModifiers::ALT | HotkeyModifiers::CONTROL,
                // `TestHost::tick_count` is a manual atomic, so the
                // timeout branch can't release the wait — user input
                // (the watch callback) does, like the sibling test.
                pause_in_milliseconds: 0,
            })],
        );
        f.engine.start();
        // Wait until the wait actually engages ("Waiting for user..."
        // status emitted) before exercising the pause drop — the wait
        // can't end without a watch fire or stop, so this is
        // deterministic.
        assert!(wait_for(
            || f.events.lock().unwrap().iter().any(
                |e| matches!(e, PlaybackEvent::StatusChanged(t) if t == "Waiting for user...")
            ),
            3000
        ));
        // `tbtnPlayPause.Enabled = false` during the wait
        // — a pause request in this window is
        // dropped, not honored. The compiled-runner strip's button
        // stays clickable, so the engine guards it.
        f.engine.pause();
        assert!(
            !f.engine.is_paused(),
            "pause during WAIT FOR USER must be dropped"
        );
        // Now release the wait with user input — retry until the watch
        // is registered (the status emit precedes `watch_any_input`).
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if f.host.fire_watch() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            5000
        ));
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
        let waiting = statuses
            .iter()
            .position(|t| t == "Waiting for user...")
            .unwrap_or_else(|| panic!("missing 'Waiting for user...' status in {statuses:?}"));
        // `ResumePlayWaitForUser` restores `_playStatus` — the
        // "Playing... <abort> to abort, <pause> to pause" text.
        assert!(
            statuses[waiting + 1..]
                .iter()
                .any(|t| t.starts_with("Playing...")),
            "expected play-status restore after the wait, got {statuses:?}"
        );
        assert!(
            !statuses.iter().any(|t| t.starts_with("Paused")),
            "dropped pause must not emit a Paused status, got {statuses:?}"
        );
    }

    /// A stop landing while WAIT FOR USER is actually waiting (the
    /// bracket claimed, the wait chords armed) must not run the
    /// resume tail's restore half: re-arming the playback chords
    /// after the abort leaves the pause chord live in the window
    /// before `Finished` is handled — a press there restarts the
    /// macro the user just aborted (`pause_resume` on a stopped
    /// engine starts it) — and the host resume callback + the
    /// "Playing..." status flash a running state (re-showing a
    /// hidden strip, re-enabling its pause button) for a run that
    /// is already over. The wait's own chords must still drain and
    /// the waiting shadow must still clear; chord/status restore
    /// for the stopped strip belongs to the `Finished` handlers,
    /// which re-register or clear exactly as the strip's fate
    /// requires. A wait that ends without a stop keeps the full
    /// restore (pinned by the sibling tests above).
    #[test]
    fn wait_for_user_stop_during_wait_skips_resume_restore() {
        let mut s = settings();
        s.number_of_playbacks = 1;
        let f = fixture(
            s,
            vec![sc(WaitForUserCommand {
                wait_for_anything: false,
                key: 88,
                modifiers: HotkeyModifiers::ALT | HotkeyModifiers::CONTROL,
                pause_in_milliseconds: 0,
            })],
        );
        f.engine.start();
        // Wait until the bracket is claimed and the wait's resume
        // chord (88) is armed — the stop must land inside the wait,
        // not before the claim (the entry gate covers that side).
        assert!(wait_for(
            || f.host
                .hotkeys
                .lock()
                .unwrap()
                .iter()
                .any(|(vk, _, _)| *vk == 88),
            3000
        ));
        f.engine.stop();
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            5000
        ));
        assert_eq!(finished_events(&f.events).len(), 1);
        assert!(
            !f.engine.waiting_for_user(),
            "waiting shadow must clear even when the restore is skipped"
        );
        let log = f.host.log.lock().unwrap().clone();
        assert!(
            !log.iter().any(|e| e == "pb:resume_play_wait_for_user"),
            "resume host callback ran after stop during the wait: {log:?}"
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
        let waiting = statuses
            .iter()
            .position(|t| t == "Waiting for user...")
            .unwrap_or_else(|| panic!("wait never engaged: {statuses:?}"));
        assert!(
            !statuses[waiting + 1..]
                .iter()
                .any(|t| t.starts_with("Playing...")),
            "Playing status flashed after stop during the wait: {statuses:?}"
        );
        // Neither the wait chords (88 resume / 81 abort) nor the
        // playback chords (80 pause / 81 abort) stay armed: the
        // drain still ran, the re-arm did not.
        let armed: Vec<i32> = f
            .host
            .hotkeys
            .lock()
            .unwrap()
            .iter()
            .map(|(vk, _, _)| *vk)
            .collect();
        assert!(
            armed.is_empty(),
            "chords re-armed after stop during the wait: {armed:?}"
        );
    }

    /// The resume tail's stop gate is check-then-act: the gate reads
    /// not-stopped, then the host resume callback runs (UI hosts
    /// re-register the playback chords inside it), then the engine
    /// re-arms. A stop landing inside that callback — the user
    /// hitting the strip abort while the callback registers — must
    /// not leave the tail's re-arm standing: the pause chord would
    /// stay live over the aborted run until `Finished` is handled,
    /// and a press there restarts the macro just aborted. The tail
    /// must re-check after the callback (and after its own re-arm)
    /// and tear down anything the restore armed.
    #[test]
    fn wait_for_user_stop_inside_resume_callback_tears_down_rearm() {
        let mut s = settings();
        s.number_of_playbacks = 1;
        let f = fixture(
            s,
            vec![
                sc(WaitForUserCommand {
                    wait_for_anything: false,
                    key: 88,
                    modifiers: HotkeyModifiers::ALT | HotkeyModifiers::CONTROL,
                    pause_in_milliseconds: 0,
                }),
                delay(200),
            ],
        );
        // The stop lands inside the host resume callback, after the
        // tail's stop gate already read not-stopped.
        let stopped = f.host.stopped.clone();
        *f.host.resume_hook.lock().unwrap() = Some(Box::new(move || {
            stopped.store(true, Ordering::SeqCst);
        }));
        f.engine.start();
        assert!(wait_for(
            || f.host
                .hotkeys
                .lock()
                .unwrap()
                .iter()
                .any(|(vk, _, _)| *vk == 88),
            3000
        ));
        // End the wait via its resume chord; the tail runs the
        // callback (stop lands) and must not re-arm 80/81.
        assert!(f.host.press_hotkey(88));
        assert!(wait_for(|| !f.engine.worker_alive(), 5000));
        assert!(
            !f.engine.waiting_for_user(),
            "waiting shadow must clear on the torn-down restore"
        );
        let armed: Vec<i32> = f
            .host
            .hotkeys
            .lock()
            .unwrap()
            .iter()
            .map(|(vk, _, _)| *vk)
            .collect();
        assert!(
            armed.is_empty(),
            "playback chords re-armed after stop inside the resume callback: {armed:?}"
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
        let waiting = statuses
            .iter()
            .position(|t| t == "Waiting for user...")
            .unwrap_or_else(|| panic!("wait never engaged: {statuses:?}"));
        assert!(
            !statuses[waiting + 1..]
                .iter()
                .any(|t| t.starts_with("Playing...")),
            "Playing status flashed after stop inside the resume callback: {statuses:?}"
        );
    }

    /// A host fault inside the WAIT FOR USER resume callback must
    /// not strand the run in the waiting state: the worker catches
    /// the panic, reports it and continues the macro, so the
    /// bracket the claim tore down (playback chords unregistered,
    /// pause requests dropped while the waiting shadow is up,
    /// pause-on-mouse polling stopped) has to be restored on that
    /// error path too — otherwise abort/pause stay dead and every
    /// later pause request is silently dropped for the rest of
    /// the run, behind a stale "Waiting for user..." status.
    #[test]
    fn wait_for_user_resume_callback_panic_restores_bracket() {
        let mut s = settings();
        s.number_of_playbacks = 1;
        let f = fixture(
            s,
            vec![
                sc(WaitForUserCommand {
                    wait_for_anything: false,
                    key: 88,
                    modifiers: HotkeyModifiers::ALT | HotkeyModifiers::CONTROL,
                    pause_in_milliseconds: 0,
                }),
                delay(4000),
            ],
        );
        *f.host.resume_hook.lock().unwrap() = Some(Box::new(|| {
            panic!("resume callback boom");
        }));
        f.engine.start();
        assert!(wait_for(
            || f.host
                .hotkeys
                .lock()
                .unwrap()
                .iter()
                .any(|(vk, _, _)| *vk == 88),
            3000
        ));
        assert!(f.host.press_hotkey(88));
        // The panic is reported and the macro continues into the
        // DELAY; the waiting shadow must clear on the error path.
        assert!(
            wait_for(
                || f.host
                    .messages
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|m| m.contains("WAIT FOR USER")),
                3000
            ),
            "wait panic was not reported: {:?}",
            f.host.messages.lock().unwrap()
        );
        assert!(
            wait_for(|| !f.engine.waiting_for_user(), 3000),
            "waiting shadow stranded after resume callback panic"
        );
        // The playback chords are armed again: the pause chord
        // (0x50) pauses the DELAY instead of being dead/dropped.
        assert!(
            f.host.press_hotkey(0x50),
            "pause chord not re-armed after resume callback panic"
        );
        assert!(wait_for(|| f.engine.is_paused(), 3000));
        f.engine.stop();
        assert!(wait_for(|| !f.engine.worker_alive(), 5000));
    }

    /// A modal dialog suspending every chord while WAIT FOR USER
    /// holds playback owns the playback chord slots until it
    /// closes: the wait ending under the modal must not re-arm
    /// abort/pause in its resume tail (a press there would
    /// pause/abort/restart from behind the dialog and steal the
    /// chord it is capturing), and neither may a bare
    /// `register_playback_hotkeys`. Nested suspends stack; the
    /// last resume plus an explicit register restores the chords
    /// for the still-live run.
    #[test]
    fn modal_suspend_blocks_wait_tail_rearm_until_last_resume() {
        let mut s = settings();
        s.number_of_playbacks = 1;
        let f = fixture(
            s,
            vec![
                sc(WaitForUserCommand {
                    wait_for_anything: false,
                    key: 88,
                    modifiers: HotkeyModifiers::ALT | HotkeyModifiers::CONTROL,
                    // Timeout ends the wait under the modal: the
                    // suspend drops the wait's own chords too, so
                    // no press can end it there.
                    pause_in_milliseconds: 800,
                }),
                delay(4000),
            ],
        );
        f.engine.start();
        assert!(wait_for(
            || f.host
                .hotkeys
                .lock()
                .unwrap()
                .iter()
                .any(|(vk, _, _)| *vk == 88),
            3000
        ));
        // Nested modal suspends land mid-wait; the wait then ends.
        f.engine.suspend_playback_hotkeys();
        f.engine.suspend_playback_hotkeys();
        assert!(f.engine.playback_hotkeys_suspended());
        // Advance the mock clock past the wait timeout.
        f.host.tick.fetch_add(2000, Ordering::SeqCst);
        assert!(wait_for(|| !f.engine.waiting_for_user(), 3000));
        // The tail ran (callback logged) but armed nothing, and a
        // bare register under the suspend is refused too.
        assert!(f.host.has_call("pb:resume_play_wait_for_user"));
        f.engine.register_playback_hotkeys();
        let armed: Vec<i32> = f
            .host
            .hotkeys
            .lock()
            .unwrap()
            .iter()
            .map(|(vk, _, _)| *vk)
            .collect();
        assert!(
            armed.is_empty(),
            "playback chords re-armed under a modal suspend: {armed:?}"
        );
        assert!(!f.engine.is_stopped(), "run must survive the suspend");
        // First resume: one suspend still outstanding, still dead.
        assert!(!f.engine.resume_playback_hotkeys_suspend());
        f.engine.register_playback_hotkeys();
        assert!(f.host.hotkeys.lock().unwrap().is_empty());
        // Last resume + register: chords back for the live run.
        assert!(f.engine.resume_playback_hotkeys_suspend());
        assert!(!f.engine.playback_hotkeys_suspended());
        f.engine.register_playback_hotkeys();
        let mut armed: Vec<i32> = f
            .host
            .hotkeys
            .lock()
            .unwrap()
            .iter()
            .map(|(vk, _, _)| *vk)
            .collect();
        armed.sort_unstable();
        assert_eq!(armed, vec![80, 81], "chords not restored on modal resume");
        // A stray resume at depth 0 is a no-op.
        assert!(!f.engine.resume_playback_hotkeys_suspend());
        f.engine.stop();
        assert!(wait_for(|| !f.engine.worker_alive(), 5000));
    }

    /// The wait's OWN chords (resume + abort) are raw host
    /// registrations, not playback chord slots: a modal suspend
    /// landing mid-wait must drop them too, or pressing the chord
    /// the dialog is capturing ends/aborts the wait from behind
    /// it. The last resume re-arms both for the still-live wait
    /// (the pause chord stays down until the wait tail).
    #[test]
    fn modal_suspend_drops_and_rearms_wait_user_chords() {
        let mut s = settings();
        s.number_of_playbacks = 1;
        let f = fixture(
            s,
            vec![
                sc(WaitForUserCommand {
                    wait_for_anything: false,
                    key: 88,
                    modifiers: HotkeyModifiers::ALT | HotkeyModifiers::CONTROL,
                    pause_in_milliseconds: 0,
                }),
                delay(4000),
            ],
        );
        f.engine.start();
        assert!(wait_for(
            || f.host
                .hotkeys
                .lock()
                .unwrap()
                .iter()
                .any(|(vk, _, _)| *vk == 88),
            3000
        ));
        f.engine.suspend_playback_hotkeys();
        f.engine.suspend_playback_hotkeys();
        let armed: Vec<i32> = f
            .host
            .hotkeys
            .lock()
            .unwrap()
            .iter()
            .map(|(vk, _, _)| *vk)
            .collect();
        assert!(
            armed.is_empty(),
            "wait chords live under a modal suspend: {armed:?}"
        );
        assert!(!f.host.press_hotkey(88), "resume chord fired under modal");
        assert!(!f.host.press_hotkey(81), "abort chord fired under modal");
        assert!(f.engine.waiting_for_user(), "wait must survive the modal");
        assert!(!f.engine.is_stopped());
        // Nested resume: still down. Last resume: both wait chords
        // back, pause (80) still down for the wait's duration.
        assert!(!f.engine.resume_playback_hotkeys_suspend());
        assert!(f.host.hotkeys.lock().unwrap().is_empty());
        assert!(f.engine.resume_playback_hotkeys_suspend());
        let mut armed: Vec<i32> = f
            .host
            .hotkeys
            .lock()
            .unwrap()
            .iter()
            .map(|(vk, _, _)| *vk)
            .collect();
        armed.sort_unstable();
        assert_eq!(armed, vec![81, 88], "wait chords not re-armed on resume");
        assert!(f.host.press_hotkey(88));
        assert!(wait_for(|| !f.engine.waiting_for_user(), 3000));
        f.engine.stop();
        assert!(wait_for(|| !f.engine.worker_alive(), 5000));
    }

    /// A wait that STARTS while a modal suspend is already up
    /// (playback running behind the dialog reaches WAIT FOR USER)
    /// must park its chords instead of arming them under the
    /// dialog; the last resume arms them for the live wait.
    #[test]
    fn wait_user_chords_park_when_wait_starts_under_modal_suspend() {
        let mut s = settings();
        s.number_of_playbacks = 1;
        let f = fixture(
            s,
            vec![
                sc(WaitForUserCommand {
                    wait_for_anything: false,
                    key: 88,
                    modifiers: HotkeyModifiers::ALT | HotkeyModifiers::CONTROL,
                    pause_in_milliseconds: 0,
                }),
                delay(4000),
            ],
        );
        f.engine.suspend_playback_hotkeys();
        f.engine.start();
        assert!(wait_for(|| f.engine.waiting_for_user(), 3000));
        // Give a buggy arming path its chance, then prove no chord
        // armed under the modal and the wait did not skip itself.
        std::thread::sleep(Duration::from_millis(300));
        assert!(
            f.host.hotkeys.lock().unwrap().is_empty(),
            "wait chords armed under a modal suspend"
        );
        assert!(f.engine.waiting_for_user(), "parked wait must keep waiting");
        assert!(f.engine.resume_playback_hotkeys_suspend());
        assert!(wait_for(
            || f.host
                .hotkeys
                .lock()
                .unwrap()
                .iter()
                .any(|(vk, _, _)| *vk == 88),
            3000
        ));
        assert!(f.host.press_hotkey(88));
        assert!(wait_for(|| !f.engine.waiting_for_user(), 3000));
        f.engine.stop();
        assert!(wait_for(|| !f.engine.worker_alive(), 5000));
    }

    /// Any-input mode: input typed/clicked into the modal dialog
    /// must not end the wait either — the watch callback is gated
    /// while a modal suspend is up.
    #[test]
    fn modal_suspend_gates_wait_user_any_input_watch() {
        let mut s = settings();
        s.number_of_playbacks = 1;
        let f = fixture(
            s,
            vec![
                sc(WaitForUserCommand {
                    wait_for_anything: true,
                    key: 88,
                    modifiers: HotkeyModifiers::ALT | HotkeyModifiers::CONTROL,
                    pause_in_milliseconds: 0,
                }),
                delay(4000),
            ],
        );
        f.engine.start();
        assert!(wait_for(|| f.host.has_call("watch_any_input"), 3000));
        f.engine.suspend_playback_hotkeys();
        assert!(f.host.fire_watch(), "watch callback present");
        std::thread::sleep(Duration::from_millis(300));
        assert!(
            f.engine.waiting_for_user(),
            "dialog input ended the wait under a modal suspend"
        );
        assert!(f.engine.resume_playback_hotkeys_suspend());
        f.engine.stop();
        assert!(wait_for(|| !f.engine.worker_alive(), 5000));
    }

    /// A pause landing after the WAIT FOR USER entry freeze check
    /// but before the wait is claimed (the deadline-anchor tick is
    /// that exact window) is a pause BEFORE the wait: it must freeze
    /// before the watch/chords arm, like a pause already set at
    /// entry — not set `is_paused` underneath an armed wait, where
    /// the timeout would run behind the "Paused" status and the
    /// resume click would be consumed as the any-input signal.
    #[test]
    fn wait_for_user_pause_landing_before_claim_freezes_before_arming() {
        let mut s = settings();
        s.number_of_playbacks = 1;
        let f = fixture(
            s,
            vec![sc(WaitForUserCommand {
                wait_for_anything: true,
                key: 88,
                modifiers: HotkeyModifiers::ALT | HotkeyModifiers::CONTROL,
                pause_in_milliseconds: 0,
            })],
        );
        let engine2 = PlaybackEngine {
            shared: Arc::clone(&f.engine.shared),
        };
        *f.host.tick_hook.lock().unwrap() = Some(Box::new(move || {
            engine2.pause();
        }));
        f.engine.start();
        assert!(wait_for(|| f.engine.is_paused(), 3000), "pause landed");
        // Give a buggy arming path ample time to register the watch
        // underneath the pause; a correct one stays frozen.
        std::thread::sleep(Duration::from_millis(250));
        let armed_while_paused = f.host.has_call("watch_any_input");
        let waiting_while_paused = f.engine.waiting_for_user();
        // Resume: the freeze lifts, the wait claims and arms, then
        // user input releases it.
        f.engine.resume();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if f.host.fire_watch() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let finished = wait_for(|| f.engine.is_stopped() && !f.engine.worker_alive(), 5000);
        if !finished {
            f.engine.stop();
            let _ = wait_for(|| !f.engine.worker_alive(), 5000);
        }
        assert!(finished, "wait completes after resume + input");
        assert!(
            !armed_while_paused,
            "watch armed while playback was paused before the wait"
        );
        assert!(
            !waiting_while_paused,
            "wait claimed while playback was paused before the wait"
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
        let paused_pos = statuses
            .iter()
            .position(|t| t.starts_with("Paused"))
            .unwrap_or_else(|| panic!("missing Paused status in {statuses:?}"));
        let waiting_pos = statuses
            .iter()
            .position(|t| t == "Waiting for user...")
            .unwrap_or_else(|| panic!("missing Waiting status in {statuses:?}"));
        assert!(
            paused_pos < waiting_pos,
            "pause must freeze before the wait claims: {statuses:?}"
        );
    }

    /// A pause landing inside the arming bracket itself (the first
    /// playback-chord unregister of `PausePlayWaitForUser`) is a
    /// pause DURING the wait: the pause button is disabled for the
    /// whole wait, so it must be dropped — it must not set
    /// `is_paused` underneath the armed watch.
    #[test]
    fn wait_for_user_pause_landing_during_arming_is_dropped() {
        let mut s = settings();
        s.number_of_playbacks = 1;
        let f = fixture(
            s,
            vec![sc(WaitForUserCommand {
                wait_for_anything: true,
                key: 88,
                modifiers: HotkeyModifiers::ALT | HotkeyModifiers::CONTROL,
                pause_in_milliseconds: 0,
            })],
        );
        let engine2 = PlaybackEngine {
            shared: Arc::clone(&f.engine.shared),
        };
        *f.host.unregister_hook.lock().unwrap() = Some(Box::new(move || {
            engine2.pause();
        }));
        f.engine.start();
        assert!(
            wait_for(|| f.host.has_call("watch_any_input"), 3000),
            "wait armed"
        );
        let paused_at_arm = f.engine.is_paused();
        let waiting_at_arm = f.engine.waiting_for_user();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if f.host.fire_watch() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let finished = wait_for(|| f.engine.is_stopped() && !f.engine.worker_alive(), 5000);
        if !finished {
            f.engine.stop();
            let _ = wait_for(|| !f.engine.worker_alive(), 5000);
        }
        assert!(finished, "wait completes on user input");
        assert!(
            !paused_at_arm,
            "pause during WAIT FOR USER arming must be dropped"
        );
        assert!(waiting_at_arm, "wait claimed before arming");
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
        assert!(
            !statuses.iter().any(|t| t.starts_with("Paused")),
            "dropped pause must not emit a Paused status, got {statuses:?}"
        );
    }

    #[test]
    fn multiple_playbacks_repeat_the_list() {
        let mut s = settings();
        s.number_of_playbacks = 2;
        let f = fixture(s, vec![kb(65)]);
        f.engine.start();
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            3000
        ));
        assert_eq!(f.engine.playback_count(), 2);
        assert_eq!(
            send_keys(&f.host),
            vec![
                "send_key:65:KeyDown",
                "send_key:65:KeyDown",
                "send_key:162:KeyUp",
                "send_key:161:KeyUp",
                "send_key:164:KeyUp",
                "send_key:65:KeyUp",
            ]
        );
        assert_eq!(f.engine.last_cmd_played(), 1);
        let iterations: Vec<usize> = f
            .events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                PlaybackEvent::IterationChanged { iteration, .. } => Some(*iteration),
                _ => None,
            })
            .collect();
        assert_eq!(iterations, vec![1, 2]);
    }

    #[test]
    fn pause_hotkey_pauses_and_resumes() {
        let mut s = settings();
        s.number_of_playbacks = 1;
        let f = fixture(s, vec![delay(3000), kb(65), kb(66)]);
        f.engine.start();
        std::thread::sleep(Duration::from_millis(120));
        // pause_play_key = 0x50 (P) with CONTROL.
        assert!(f.host.press_hotkey(0x50));
        assert!(wait_for(|| f.engine.is_paused(), 2000));
        // The DELAY freezes while paused; the worker stays alive in
        // it and the second press resumes the remaining delay.
        assert!(f.engine.worker_alive());
        // Second press resumes (PauseResume -> Resume).
        assert!(f.host.press_hotkey(0x50));
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            5000
        ));
        assert_eq!(
            send_keys(&f.host),
            vec![
                "send_key:65:KeyDown",
                "send_key:66:KeyDown",
                "send_key:162:KeyUp",
                "send_key:161:KeyUp",
                "send_key:164:KeyUp",
                "send_key:66:KeyUp",
                "send_key:65:KeyUp",
            ]
        );
    }

    #[test]
    fn abort_hotkey_stops_playback() {
        let mut s = settings();
        s.number_of_playbacks = 1;
        let f = fixture(s, vec![delay(60000), kb(65)]);
        f.engine.start();
        std::thread::sleep(Duration::from_millis(120));
        // abort_play_key = 0x51 (Q) with CONTROL.
        assert!(f.host.press_hotkey(0x51));
        assert!(wait_for(|| !f.engine.worker_alive(), 5000));
        assert!(f.engine.is_stopped());
        assert_eq!(finished_events(&f.events).len(), 1);
        assert!(!f.host.has_call("send_key:65:KeyDown"));
    }

    #[test]
    fn abort_mid_delay_suppresses_progress_changed() {
        // `SetProgeressBar` early-returns on `IsStopped`: the
        // ProgressChanged emitted after `_currCmdNumber++` must NOT
        // fire on the abort path (playback.rs gates the emit on
        // `!is_stopped`). First DELAY completes normally -> one
        // ProgressChanged{current:1}; the second is aborted mid-sleep
        // -> no ProgressChanged{current:2} may appear afterwards.
        let mut s = settings();
        s.number_of_playbacks = 1;
        let f = fixture(s, vec![delay(50), delay(60000), kb(65)]);
        f.engine.start();
        // Wait until the first delay has completed (ProgressChanged
        // for index 0) and the worker is inside the long second delay.
        assert!(wait_for(
            || f.events
                .lock()
                .unwrap()
                .iter()
                .any(|e| matches!(e, PlaybackEvent::ProgressChanged { current: 1, .. })),
            3000
        ));
        std::thread::sleep(Duration::from_millis(50));
        f.engine.stop();
        assert!(wait_for(|| !f.engine.worker_alive(), 5000));
        assert!(f.engine.is_stopped());
        // Drain any in-flight tail, then verify no ProgressChanged was
        // emitted after the stop — the last progress event must still
        // be current==1 (the completed first delay only).
        std::thread::sleep(Duration::from_millis(100));
        let progress: Vec<usize> = f
            .events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                PlaybackEvent::ProgressChanged { current, .. } => Some(*current),
                _ => None,
            })
            .collect();
        assert_eq!(progress, vec![1]);
        assert_eq!(finished_events(&f.events).len(), 1);
        assert!(!f.host.has_call("send_key:65:KeyDown"));
    }

    #[test]
    fn empty_command_list_runs_degenerate_finish() {
        // `StartPlayback` has no empty guard: the worker starts, the
        // inner loop is skipped and `StopPlayback` fires
        // `PlaybackFinished(0)` — e.g. Current mode with no selection.
        let f = fixture(settings(), vec![]);
        f.engine.start();
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            3000
        ));
        assert_eq!(finished_events(&f.events).len(), 1);
        assert!(matches!(
            finished_events(&f.events)[0],
            PlaybackEvent::Finished { last_cmd_played: 0 }
        ));
        // No command KeyDowns — only the finish-path modifier KeyUps.
        assert!(send_keys(&f.host).iter().all(|c| c.ends_with("KeyUp")));
    }

    #[test]
    fn pause_resume_hotkey_restarts_after_finish() {
        let f = fixture(settings(), vec![kb(65)]);
        f.engine.start();
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            3000
        ));
        assert_eq!(send_keys(&f.host).len(), 5); // keydown + 3 finish KeyUps + held-key release
                                                 // PauseResume when IsStopped -> Start() again (C# behaviour).
                                                 // (The OS hotkey is unregistered at Finish, so invoke the same
                                                 // code path the callback would: PlaybackEngine::pause_resume.)
        f.engine.pause_resume();
        assert!(wait_for(
            || { f.engine.is_stopped() && f.host.calls("send_key:").len() == 10 },
            3000
        ));
        assert_eq!(
            send_keys(&f.host),
            vec![
                "send_key:65:KeyDown",
                "send_key:162:KeyUp",
                "send_key:161:KeyUp",
                "send_key:164:KeyUp",
                "send_key:65:KeyUp",
                "send_key:65:KeyDown",
                "send_key:162:KeyUp",
                "send_key:161:KeyUp",
                "send_key:164:KeyUp",
                "send_key:65:KeyUp"
            ]
        );
    }

    /// F1 regression: on a RESTART the playback chords are already armed
    /// (`finish()` keeps them; C#'s `PlaybackForm_Shown` registers once
    /// per form and never re-registers), so `start()` must NOT re-apply
    /// the Shown→StartPlayback flag reset — a pause chord landing
    /// between the early flag reset and the worker spawn has to be
    /// honored, not erased (the old unconditional second reset cleared
    /// `is_paused`, leaving input unblocked and the pause lost).
    #[test]
    fn queued_playback_hotkey_dispatch_after_unregister_is_dropped() {
        // A pause/abort press the backend accepted while the strip
        // was up can dispatch only after teardown unregistered the
        // chords (WM_HOTKEY queued behind a busy pump, a portal
        // signal in flight): the strip-close guards cover the
        // BUTTON, but the hotkey callback called `pause_resume` /
        // `stop` directly — restarting a macro the user had just
        // closed (recorder/launcher/runner strips), or aborting the
        // NEXT session that re-armed the same chord.
        //
        // Arm 1: queued pause dispatching after strip teardown
        // (unregister + stop) must not restart.
        let mut s = settings();
        s.number_of_playbacks = 1;
        let f = fixture(s, vec![delay(60000), kb(65)]);
        f.engine.start();
        std::thread::sleep(Duration::from_millis(120));
        let mut queued_pause = f.host.take_queued_hotkey(0x50).expect("pause chord armed");
        f.engine.unregister_playback_hotkeys();
        f.engine.stop();
        assert!(wait_for(|| !f.engine.worker_alive(), 5000));
        assert_eq!(finished_events(&f.events).len(), 1);
        queued_pause();
        std::thread::sleep(Duration::from_millis(150));
        assert!(
            f.engine.is_stopped(),
            "queued pause restarted after teardown"
        );
        assert!(!f.host.has_call("send_key:65:KeyDown"));
        assert_eq!(finished_events(&f.events).len(), 1);

        // Arm 2: queued abort from a previous arming dispatching
        // after the chord was unregistered and re-armed for a new
        // session must not stop the new session; the fresh abort
        // chord still works.
        let mut s = settings();
        s.number_of_playbacks = 1;
        let f = fixture(s, vec![delay(60000), kb(65)]);
        f.engine.start();
        std::thread::sleep(Duration::from_millis(120));
        let mut queued_abort = f.host.take_queued_hotkey(0x51).expect("abort chord armed");
        f.engine.unregister_playback_hotkeys();
        f.engine.register_playback_hotkeys();
        queued_abort();
        std::thread::sleep(Duration::from_millis(150));
        assert!(
            !f.engine.is_stopped() && f.engine.worker_alive(),
            "queued abort stopped the re-armed session"
        );
        assert!(f.host.press_hotkey(0x51), "fresh abort chord dead");
        assert!(wait_for(|| !f.engine.worker_alive(), 5000));
        assert!(f.engine.is_stopped());

        // Arm 3: finish invalidation (autoclose / strip-dispose
        // hosts) — a pause press queued during the run dispatching
        // after the natural finish must not restart the completed
        // macro, even before any Finished handler unregisters.
        // The handler's re-arm (stopped strip stays open) then
        // gives a FRESH press the Play-again restart.
        let mut s = settings();
        s.number_of_playbacks = 1;
        let f = fixture(s, vec![delay(300), kb(65)]);
        f.engine.set_invalidate_playback_chords_on_finish(true);
        f.engine.start();
        std::thread::sleep(Duration::from_millis(120));
        let mut queued_pause = f.host.take_queued_hotkey(0x50).expect("pause chord armed");
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            5000
        ));
        queued_pause();
        std::thread::sleep(Duration::from_millis(150));
        assert!(
            f.engine.is_stopped() && !f.engine.worker_alive(),
            "queued pause restarted after finish invalidation"
        );
        assert_eq!(finished_events(&f.events).len(), 1);
        f.engine.register_playback_hotkeys();
        assert!(f.host.press_hotkey(0x50), "re-armed pause chord dead");
        assert!(wait_for(|| !f.engine.is_stopped(), 3000));
        f.engine.stop();
        assert!(wait_for(|| !f.engine.worker_alive(), 5000));

        // Positive control: with the chords still armed (stopped
        // strip stays open), the pause hotkey still restarts after
        // finish — the specified Play-again.
        let f = fixture(settings(), vec![kb(65)]);
        f.engine.start();
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            3000
        ));
        assert!(f.host.press_hotkey(0x50));
        assert!(wait_for(
            || f.engine.is_stopped() && f.host.calls("send_key:").len() == 10,
            3000
        ));
    }

    #[test]
    fn hotkey_ops_lock_is_reentrant_and_serializes_dispatch() {
        // Dispatch holds `hotkey_ops` across check+action while
        // the action re-enters it (restart re-register, abort
        // Finished-handler unregister): same-thread nesting must
        // not deadlock, and another thread's invalidation must
        // wait for the outermost hold to release.
        let mutex = Arc::new(ReentrantMutex::new());
        let outer = mutex.lock();
        let inner = mutex.lock();
        drop(inner);
        let (tx, rx) = std::sync::mpsc::channel();
        let other = {
            let mutex = Arc::clone(&mutex);
            std::thread::spawn(move || {
                let _guard = mutex.lock();
                tx.send(()).unwrap();
            })
        };
        assert!(
            rx.recv_timeout(Duration::from_millis(150)).is_err(),
            "other thread entered while dispatch held the lock"
        );
        drop(outer);
        rx.recv_timeout(Duration::from_secs(5))
            .expect("other thread never entered after release");
        other.join().unwrap();
    }

    #[test]
    fn restart_preserves_hotkey_press_landing_mid_start() {
        let f = fixture(settings(), vec![kb(65)]);
        f.engine.start();
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            3000
        ));
        assert_eq!(finished_events(&f.events).len(), 1);
        // First start armed both chords exactly once.
        let registrations = f.host.calls("try_register_hotkey:").len();
        assert_eq!(registrations, 2);

        // Land a PAUSE-hotkey press inside the restart's `start()`:
        // `run_on_ui_thread` runs after the early flag reset but before
        // `register_playback_hotkeys`/`spawn_worker_claimed`.
        let host2 = f.host.clone();
        *f.host.ui_hook.lock().unwrap() = Some(Box::new(move || {
            host2.press_hotkey(0x50);
        }));
        f.engine.pause_resume(); // IsStopped -> Start() again.

        // `pause()` ran synchronously inside `start()` — `is_paused`
        // must survive (previously the unconditional second reset
        // erased it).
        assert!(f.engine.is_paused());
        // The spawned worker sees `is_paused` at its first boundary and
        // exits WITHOUT finishing — still paused, not stopped, and no
        // second `Finished` event.
        assert!(wait_for(|| !f.engine.worker_alive(), 3000));
        assert!(f.engine.is_paused());
        assert!(!f.engine.is_stopped());
        assert_eq!(finished_events(&f.events).len(), 1);
        // The restart did not re-register the already-armed chords.
        assert_eq!(f.host.calls("try_register_hotkey:").len(), registrations);
    }

    #[test]
    fn load_collection_uses_its_label_map() {
        let mut coll = MacroCommandsCollection::new();
        coll.add(sc(LabelCommand {
            label_name: "loop".into(),
        }));
        coll.add(sc(GotoCommand {
            label_name: "loop".into(),
        }));
        // GOTO "loop" jumps to index 0 -> infinite; just verify it runs once
        // then stop.
        let f = fixture(settings(), vec![]);
        f.engine.load_collection(&coll);
        f.engine.start();
        std::thread::sleep(Duration::from_millis(80));
        f.engine.stop();
        assert!(wait_for(|| !f.engine.worker_alive(), 3000));
        assert_eq!(finished_events(&f.events).len(), 1);
    }

    /// BREAKPOINT must actually halt playback in headless contexts
    /// (compiled runner, `--play`, scheduler): `HeadlessHost::stop_playback`
    /// only invokes-and-discards `is_stopped_func`, so the proxy must set
    /// the engine stop flag itself — the extp_etl `PlaybackForm.StopPlayback`
    /// -> `IsStopped` equivalent.
    #[test]
    fn breakpoint_stops_headless_playback() {
        use crate::HeadlessHost;
        let mut pb = HeadlessHost::new();
        pb.set_is_stopped_func(|| false);
        let engine = PlaybackEngine::new(Box::new(HeadlessHost::new()), Box::new(pb), settings());
        engine.load_commands(vec![delay(10), sc(BreakpointCommand), kb(65)]);
        let events = Arc::new(Mutex::new(Vec::new()));
        let ev2 = events.clone();
        engine.add_event_handler(move |e| ev2.lock().unwrap().push(e));
        engine.start();
        assert!(wait_for(
            || engine.is_stopped() && !engine.worker_alive(),
            3000
        ));
        assert!(wait_for(|| !engine.worker_alive(), 3000));
        assert_eq!(finished_events(&events).len(), 1);
        // Playback stopped at the BREAKPOINT — last_cmd_played counts the
        // commands actually processed (DELAY + BREAKPOINT = index 1).
        assert_eq!(engine.last_cmd_played(), 2);
    }

    /// `last_cmd_played` maps the flat playback position back to a
    /// document row for the selection restore. Only the PLAY MACRO
    /// rows inlined BEFORE the stop point may be subtracted: with a
    /// second PLAY MACRO later in the macro, subtracting the total
    /// imported count pushed the result to 0/negative, so aborting
    /// (here BREAKPOINT) between the two children restored no
    /// selection at all instead of landing on the BREAKPOINT row.
    #[test]
    fn last_cmd_played_ignores_play_macro_rows_after_the_stop() {
        use crate::collection::FileMacroParser;
        use crate::commands::flow::PlayMacroCommand;
        let dir = std::env::temp_dir().join(format!(
            "openrecorder-lastcmd-playmacro-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let child = dir.join("child.mcr");
        std::fs::write(&child, "Keyboard : A : KeyDown\nKeyboard : A : KeyUp\n").unwrap();
        let play_child = || {
            sc(PlayMacroCommand {
                filename: child.to_string_lossy().to_string(),
            })
        };
        let mut collection = MacroCommandsCollection::new();
        collection.set_parser(FileMacroParser::new(|text: &str| {
            crate::mcr::parse_commands_lossy(text)
        }));
        // Document rows: PLAY MACRO, BREAKPOINT, PLAY MACRO, B.
        // Flat rows: PM, A-down, A-up, BREAKPOINT, PM, A-down, A-up, B.
        collection.add(play_child());
        collection.add(sc(BreakpointCommand));
        collection.add(play_child());
        collection.add(kb(66));
        assert_eq!(collection.len(), 8);
        assert_eq!(collection.imported_commands_counter(), 4);

        let f = fixture(settings(), vec![]);
        f.engine.load_collection(&collection);
        f.engine.start();
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            3000
        ));
        // Stopped at the BREAKPOINT (document row 1): two document
        // rows played, so the restore index is 0 + 2 - 1 = 1.
        assert_eq!(f.engine.last_cmd_played(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression: a panic in the post-`time_begin_period` section of
    /// `start()` (here `try_register_hotkey`) must still run the
    /// `finish()` tail — `is_stopped` is set, the run is marked
    /// finished, and a later `start()` works normally. The 2 ms timer
    /// resolution is NOT leaked: it stays held until the strip closes
    /// (C# ends it only in `FormClosing`), and the strip-close
    /// release is what the counts below pin.
    #[test]
    fn start_panic_after_time_begin_runs_finish_tail() {
        let f = fixture(settings(), vec![kb(65)]);
        f.host
            .panic_on_hotkey_register
            .store(true, Ordering::SeqCst);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f.engine.start()));
        assert!(result.is_err());
        // finish() ran exactly once: engine stopped, and the timer
        // resolution is still HELD (strip open) — not ended, not leaked.
        assert_eq!(f.host.calls("time_end_period:").len(), 0);
        assert!(f.host.has_call("block_input:false"));
        assert!(f.engine.is_stopped());
        assert!(f.engine.finished());
        assert!(!f.engine.worker_alive());
        // Strip close releases it exactly once.
        f.engine.unregister_playback_hotkeys();
        assert_eq!(f.host.calls("time_end_period:").len(), 1);
        // The unwind still propagated (behaviour compatibility) and `starting` was
        // released, so a subsequent start() is not vetoed.
        f.host
            .panic_on_hotkey_register
            .store(false, Ordering::SeqCst);
        f.engine.start();
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            3000
        ));
        assert!(f.host.has_call("send_key:65:KeyDown"));
        // The second run re-began the resolution (held was released
        // by the strip close above) and finish() again leaves it held.
        assert_eq!(f.host.calls("time_end_period:").len(), 1);
        assert_eq!(finished_events(&f.events).len(), 2);
        f.engine.unregister_playback_hotkeys();
        assert_eq!(f.host.calls("time_end_period:").len(), 2);
    }

    /// Regression for the stale-worker epilogue race: a pause-teardown
    /// worker publishes `worker_completed` before returning, so
    /// `start()` can begin a NEW run (bumping `worker_gen`, resetting
    /// `is_stopped`/`finished`) while the old thread is still exiting.
    /// `finish_if_current_gen` must refuse the claim for a stale
    /// generation and for a not-stopped run.
    #[test]
    fn finish_if_current_gen_requires_current_gen_and_stopped() {
        let f = fixture(settings(), vec![kb(65)]);
        f.engine.start();
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            3000
        ));
        let s = &f.engine.shared;
        let gen = s.worker_gen.load(Ordering::SeqCst);
        s.is_stopped.store(true, Ordering::SeqCst);
        s.finished.store(false, Ordering::SeqCst);
        // Stale generation -> refused even though is_stopped && !finished
        // (this is the interleaving that used to kill the new worker).
        s.finish_if_current_gen(gen.wrapping_sub(1));
        assert!(!s.finished.load(Ordering::SeqCst));
        // Current generation but not stopped -> refused.
        s.is_stopped.store(false, Ordering::SeqCst);
        s.finish_if_current_gen(gen);
        assert!(!s.finished.load(Ordering::SeqCst));
        // Current generation + stopped -> claims and runs the tail.
        s.is_stopped.store(true, Ordering::SeqCst);
        s.finish_if_current_gen(gen);
        assert!(s.finished.load(Ordering::SeqCst));
        assert!(s.is_stopped.load(Ordering::SeqCst));
    }

    /// `worker_alive()` must report true during the spawn→handle-store
    /// gap (`worker_spawning`) — `stop()` landing there used to see a
    /// dead worker and run `finish()` under the live one.
    #[test]
    fn worker_alive_covers_spawn_gap() {
        let f = fixture(settings(), vec![kb(65)]);
        // Never started: no handle, but the spawning flag alone must
        // read as alive.
        f.engine
            .shared
            .worker_spawning
            .store(true, Ordering::SeqCst);
        assert!(f.engine.worker_alive());
        f.engine
            .shared
            .worker_spawning
            .store(false, Ordering::SeqCst);
        assert!(!f.engine.worker_alive());
    }

    /// WAIT FOR USER's own hotkey unregisters are deferred by the command
    /// (it can't reach `hotkey_ops`) and drained inside
    /// `PlaybackProxy::resume_play_wait_for_user` under `hotkey_ops` —
    /// BEFORE the specified `PauseExecution(100)` tail and `ResumePlayWaitForUser`,
    /// matching the specification where the chords are dead
    /// inside that window. They must therefore land BEFORE
    /// `pb:resume_play_wait_for_user` in the host log (previously they
    /// were drained after it, leaving the abort chord live ~100 ms too
    /// long).
    #[test]
    fn wait_for_user_hotkey_unregisters_are_serialized() {
        let mut s = settings();
        s.number_of_playbacks = 1;
        let f = fixture(
            s,
            vec![sc(WaitForUserCommand {
                wait_for_anything: false,
                key: 88,
                modifiers: HotkeyModifiers::ALT | HotkeyModifiers::CONTROL,
                pause_in_milliseconds: 0,
            })],
        );
        f.engine.start();
        // Press the resume chord once the command registers it.
        let host2 = f.host.clone();
        std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while std::time::Instant::now() < deadline {
                if host2.press_hotkey(88) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        let ok = wait_for(|| f.engine.is_stopped() && !f.engine.worker_alive(), 5000);
        if !ok {
            f.engine.stop();
        }
        assert!(ok);
        let log = f.host.log.lock().unwrap().clone();
        let resume_pos = log
            .iter()
            .position(|e| e == "pb:resume_play_wait_for_user")
            .expect("resume_play_wait_for_user ran");
        // The deferred resume-chord unregister (vk 88 — unique to the
        // WAIT FOR USER command; the playback chords are 80/81) must
        // appear BEFORE the resume call — i.e. inside the serialized
        // engine-side drain that now precedes the specified
        // `PauseExecution(100)` tail. (The abort chord 0x51 = 81 is
        // also unregistered at wait START for the playback chord, so
        // its drain unregister is verified by the tail-order check
        // below instead.)
        let early_unregister_88 = log
            .iter()
            .enumerate()
            .any(|(i, e)| i < resume_pos && e.starts_with("unregister_hotkey:88:"));
        assert!(
            early_unregister_88,
            "resume chord unregister not drained before resume: {log:?}"
        );
        // C# order inside the drain: abort chord (0x51 = 81) first, then
        // the resume chord (88). The 100 ms `PauseExecution` tail logs
        // nothing, so the two drain unregisters are the entries
        // immediately before `pb:resume_play_wait_for_user`. (An earlier
        // `unregister_hotkey:81:` also exists — the wait-start playback
        // -chord unregister hits the same AbortPlayKey chord — so match
        // on the tail, not the first occurrence.)
        let tail = |offset: usize| log.get(resume_pos.wrapping_sub(offset));
        assert!(
            tail(1).is_some_and(|e| e.starts_with("unregister_hotkey:88:")),
            "resume chord unregister not immediately before resume: {log:?}"
        );
        assert!(
            tail(2).is_some_and(|e| e.starts_with("unregister_hotkey:81:")),
            "abort chord unregister not before resume chord: {log:?}"
        );
    }

    /// Regression (bug 2): the WAIT FOR USER abort/resume chords must be
    /// DEAD for the whole `PauseExecution(100)` tail — C#
    /// the specification unregisters them BEFORE the sleep.
    /// Previously the deferred unregisters ran inside
    /// `resume_play_wait_for_user` AFTER the sleep, so the chords stayed
    /// armed ~100 ms too long. Measure the both-unarmed window between
    /// the drain and the playback-chord re-arm: it must span the
    /// ~100 ms tail, not collapse to ~0.
    #[test]
    fn wait_for_user_chords_dead_during_pause_execution_tail() {
        let mut s = settings();
        s.number_of_playbacks = 1;
        let f = fixture(
            s,
            vec![sc(WaitForUserCommand {
                wait_for_anything: false,
                key: 88,
                modifiers: HotkeyModifiers::ALT | HotkeyModifiers::CONTROL,
                pause_in_milliseconds: 0,
            })],
        );
        f.engine.start();
        // Wait until the command armed its resume (88) + abort (0x51)
        // chords, then release the wait via the resume chord.
        let host2 = f.host.clone();
        std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while std::time::Instant::now() < deadline {
                if host2.press_hotkey(88) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        });
        // Sample armed state every ~1 ms until the run finishes.
        let samples = Arc::new(Mutex::new(Vec::<(u128, bool, bool)>::new()));
        let samples2 = samples.clone();
        let host3 = f.host.clone();
        let shared = f.engine.shared.clone();
        let poller = std::thread::spawn(move || {
            let start = std::time::Instant::now();
            let deadline = start + Duration::from_secs(5);
            while std::time::Instant::now() < deadline {
                let armed = |vk: i32| {
                    host3
                        .hotkeys
                        .lock()
                        .unwrap()
                        .iter()
                        .any(|(k, _, _)| *k == vk)
                };
                samples2.lock().unwrap().push((
                    start.elapsed().as_millis(),
                    armed(88),
                    armed(0x51),
                ));
                if shared.finished.load(Ordering::SeqCst) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            8000
        ));
        poller.join().unwrap();
        let samples = samples.lock().unwrap();
        // The resume chord (88) is armed ONLY by the WAIT FOR USER
        // command — find the last sample where it's still armed, then
        // the first later sample where the abort chord (0x51) is dead:
        // that's the drain. The first later sample where 0x51 is armed
        // again is the playback-chord re-arm. The gap must cover the
        // ~100 ms `PauseExecution` tail (pre-fix the drain+re-arm ran
        // back-to-back inside `resume_play_wait_for_user`, gap ~0).
        let last_88 = samples
            .iter()
            .rposition(|(_, a88, _)| *a88)
            .expect("resume chord never observed armed");
        let dead_start = samples
            .iter()
            .enumerate()
            .skip(last_88 + 1)
            .find(|(_, (_, _, a51))| !*a51)
            .map(|(i, _)| i)
            .expect("abort chord never observed unarmed after wait release");
        let rearm = samples
            .iter()
            .enumerate()
            .skip(dead_start + 1)
            .find(|(_, (_, _, a51))| *a51)
            .map(|(i, _)| i)
            .expect("abort chord never re-armed");
        let dead_ms = samples[rearm].0.saturating_sub(samples[dead_start].0);
        assert!(
            dead_ms >= 50,
            "wait chords dead only {dead_ms}ms — the PauseExecution(100) \
             tail must run with them unregistered (C# order)"
        );
    }

    /// Regression (bug 1): `finish()` must clear `is_paused` — C#
    /// `StopPlayback` sets `_bPause = false`. A pause landing on the
    /// LAST command (after the worker's `is_paused` boundary check —
    /// e.g. PAUSE PLAYBACK as the final command, or the pause hotkey
    /// during the last DELAY) used to leave the flag set on a finished
    /// run.
    struct PauseEngineCommand {
        shared: Arc<Shared>,
    }

    impl MacroCommand for PauseEngineCommand {
        fn process(&mut self, _ctx: &mut CommandContext) -> Option<usize> {
            // The net effect of PAUSE PLAYBACK through a real host:
            // `PlaybackForm.PausePlayback` -> `_bPause = true`.
            self.shared.pause();
            None
        }
        fn command_name(&self) -> &'static str {
            "PAUSE PLAYBACK"
        }
        fn to_line(&self) -> String {
            "PAUSE PLAYBACK".to_string()
        }
    }

    #[test]
    fn finish_clears_is_paused_left_by_last_command() {
        let mut s = settings();
        s.number_of_playbacks = 1;
        let host = TestHost::new();
        let engine = PlaybackEngine::new(Box::new(host.clone()), Box::new(host.clone()), s);
        let shared = engine.shared.clone();
        engine.load_commands(vec![sc(PauseEngineCommand { shared })]);
        engine.start();
        assert!(wait_for(
            || engine.is_stopped() && !engine.worker_alive(),
            3000
        ));
        assert!(engine.finished());
        assert!(
            !engine.is_paused(),
            "finish() must clear is_paused like C# StopPlayback's _bPause = false"
        );
    }

    /// Pin (audit w4 §4.8 AK15d / T8, bead `-89k`): `NumberOfPlaybacks`
    /// is re-read LIVE at the pass-wrap `if`, not
    /// from the pass-top snapshot. Raising the setting 1 -> 2 DURING
    /// pass 1 makes the wrap reset `curr` immediately, so pass 2 replays
    /// the command list — matching the specified, which would NOT emit a phantom
    /// `IterationChanged` for a pass whose commands never re-run.
    /// `set_settings` mid-playback is the existing seam; the 500 ms
    /// delay gives a wide deterministic window.
    #[test]
    fn number_of_playbacks_change_mid_pass_replays_commands() {
        let mut s = settings();
        s.number_of_playbacks = 1;
        let f = fixture(s, vec![delay(500), kb(65)]);
        let shared = f.engine.shared.clone();
        std::thread::spawn(move || {
            // Land inside pass 1 (which takes ~500 ms): after the pass-1
            // snapshot read but well before the pass-2 read.
            std::thread::sleep(Duration::from_millis(150));
            shared.settings_lock().number_of_playbacks = 2;
        });
        f.engine.start();
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            5000
        ));
        // The bumped count IS observed at the next pass boundary: two
        // IterationChanged events and playback_count == 2 ...
        let iterations: Vec<usize> = f
            .events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                PlaybackEvent::IterationChanged { iteration, .. } => Some(*iteration),
                _ => None,
            })
            .collect();
        // The bumped count IS observed at the wrap: the live re-read at
        // the specification reset `curr`, so pass 2 replays the command
        // list — send_key:65 fired exactly twice, like the specified.
        assert_eq!(iterations, vec![1, 2]);
        assert_eq!(f.engine.playback_count(), 2);
        assert_eq!(
            f.host.calls("send_key:65:KeyDown"),
            vec![
                "send_key:65:KeyDown".to_string(),
                "send_key:65:KeyDown".to_string()
            ]
        );
    }

    /// Pin (audit w4 §4.8 / T8): an abort mid-REPEAT leaves entries on
    /// `Shared::repeaters`; `start()` clears the stack outright because
    /// the specified builds a FRESH `MacroCommandsCollection` per play
    /// (`MainForm.PrepareCollectionForPlayback` -> ctor news an empty
    /// `RepeatersStack`, the specification) plus
    /// `StartPlayback` resets every `RepeatCommand` counter
    ///. Mechanism differs (explicit clear vs
    /// fresh collection) but the observable result matches: the next
    /// play starts with an empty repeater stack, so REPEAT .. ENDOREPEAT
    /// runs the body exactly N times again.
    #[test]
    fn restart_after_abort_clears_repeaters_stack() {
        let mut repeat = RepeatCommand::new();
        repeat.repeat_count = 3;
        let f = fixture(
            settings(),
            vec![sc(repeat), delay(400), kb(65), sc(EndRepeatCommand), kb(66)],
        );
        f.engine.start();
        // Abort while inside the REPEAT body — the repeater stack holds
        // a live entry when stop() lands.
        std::thread::sleep(Duration::from_millis(250));
        f.engine.stop();
        assert!(wait_for(
            || f.engine.is_stopped() && !f.engine.worker_alive(),
            5000
        ));
        // Restart the SAME engine: start() must clear the stale stack.
        f.engine.start();
        // `Finished` fires once per run — wait for the SECOND one so we
        // don't return in the gap between the abort and the restart.
        assert!(wait_for(
            || finished_events(&f.events).len() == 2 && !f.engine.worker_alive(),
            8000
        ));
        // Second run: the body key fired exactly 3 more times (fresh
        // count) — a stale stack entry would have made the re-push
        // inherit the live iteration and run fewer/zero times.
        assert_eq!(
            f.host.calls("send_key:65:KeyDown").len(),
            3,
            "REPEAT body must run exactly 3 times on the restarted play"
        );
        assert_eq!(f.host.calls("send_key:66:KeyDown").len(), 1);
    }

    // Silence unused-import warnings for Rect if a future test needs it.
    #[allow(dead_code)]
    fn _unused(_: Rect) {}
}
