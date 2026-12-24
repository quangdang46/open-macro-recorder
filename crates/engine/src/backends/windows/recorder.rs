//! `InputRecorder` implementation for Windows — the platform half of
//! `WinInputHook`: WH_KEYBOARD_LL + WH_MOUSE_LL hooks
//! (see `input::InputHook`) feeding the shared [`Recorder`] state machine
//! in `crate::recording`.
//!
//! The C# hook gated events on `_recording && !_paused` inside the hook
//! proc; the cross-platform design does the same with an atomic check. Here the
//! [`Recorder`]'s `accepting` flag (an `Arc<AtomicBool>` mirror of
//! `accepts_events`) is handed to [`InputHook`], whose procs drop gated
//! events before enqueueing — plus the dispatch-time `accepts_events`
//! gate in `Recorder::on_*` stays as the authoritative second layer.
//!
//! Divergence note: the specified hook casts *every* unrecognized hook message
//! to `MouseEventCodes` verbatim; `MouseEventCodes::Other(msg)` preserves
//! those raw ids (XBUTTON etc.) the same way.

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, MutexGuard};

use crate::backends::windows::input::{InputHook, RecordedInput};
use crate::backends::windows::WindowsHost;
use crate::backends::windows_pure::{
    recorded_key_dispatch, recorded_mouse_dispatch, recorded_wheel_scroll, RecordedMouseDispatch,
};
use crate::command::SharedCommand;
use crate::host::PlatformHost;
use crate::primitives::MouseEventCodes;
use crate::recording::{windows_wheel_field_delta, InputRecorder, Recorder};
use crate::settings::Settings;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Everything the dispatcher thread needs per event: the shared
/// [`Recorder`], a `PlatformHost` for the `&dyn` parameters (a dedicated
/// `WindowsHost` — every method the recorder calls is a stateless query or
/// `tick_count`, so a second instance behaves identically to the UI's) and
/// the live [`Settings`] snapshot.
struct Shared {
    recorder: Mutex<Recorder>,
    /// Clone of the `Recorder`'s hook-time gate flag, handed to
    /// [`InputHook::start`] so the LL hook procs can drop paused/stopped
    /// events before they reach the channel.
    accepting: Arc<AtomicBool>,
    host: WindowsHost,
    settings: Mutex<Settings>,
}

/// Windows `IInputRecorder` — owns the LL hooks plus the shared
/// [`Recorder`]. Construct with [`WinInputRecorder::new`], optionally call
/// [`WinInputRecorder::set_settings`] before `start` so recording honours
/// the app's current `Settings` (the `InputRecorder` trait has no settings
/// parameter on `start`; events need them asynchronously).
pub struct WinInputRecorder {
    shared: Arc<Shared>,
    hook: Option<InputHook>,
}

impl WinInputRecorder {
    pub fn new() -> Self {
        let recorder = Recorder::new();
        let accepting = recorder.accepting_flag();
        Self {
            shared: Arc::new(Shared {
                recorder: Mutex::new(recorder),
                accepting,
                host: WindowsHost::new(),
                settings: Mutex::new(Settings::default()),
            }),
            hook: None,
        }
    }

    /// Update the settings snapshot used by hook events. Call before
    /// `start` and whenever settings change mid-recording.
    pub fn set_settings(&mut self, settings: Settings) {
        *lock(&self.shared.settings) = settings;
    }
}

impl Default for WinInputRecorder {
    fn default() -> Self {
        Self::new()
    }
}

impl InputRecorder for WinInputRecorder {
    fn is_recording(&self) -> bool {
        lock(&self.shared.recorder).is_recording()
    }

    fn is_paused(&self) -> bool {
        lock(&self.shared.recorder).is_paused()
    }

    fn set_commands_changed(&mut self, callback: Option<Box<dyn FnMut() + Send>>) {
        lock(&self.shared.recorder).set_commands_changed(callback);
    }

    /// `WinInputHook.Start`: install both LL hooks on the pump thread
    /// AND arm the core recorder. Returns false when hook installation
    /// fails (`_recording = ok` in the specified). C# also early-returns `true`
    /// when already recording (the specification `if (_recording)
    /// return true`) — without the guard a second `start()` would clear
    /// the live command list and then fail hook install on the occupied
    /// recorder slot, silently killing session 1.
    fn start(&mut self, host: &dyn PlatformHost) -> bool {
        if self.hook.is_some() || lock(&self.shared.recorder).is_recording() {
            return true;
        }
        let core_ok = lock(&self.shared.recorder).start(host);
        if !core_ok {
            return false;
        }
        let shared = Arc::clone(&self.shared);
        let accepting = Arc::clone(&shared.accepting);
        match InputHook::start_stamped(
            move |ev, time_ms| dispatch_event(&shared, ev, time_ms),
            accepting,
        ) {
            Ok(hook) => {
                self.hook = Some(hook);
                // `WinInputHook.Start` / RecordForm_Load:
                // `WinApi.TimeBeginPeriod(2)` once hooks are installed.
                host.time_begin_period(2);
                // RecordForm_Load then arms `_timeHolder` — re-stamp the
                // delay clock so hook-install latency isn't recorded.
                lock(&self.shared.recorder).input_source_ready(host);
                true
            }
            Err(_) => {
                // C# only flips `_recording` after hooks install —
                // roll the core recorder back so `is_recording()`
                // doesn't report true with no hooks attached.
                lock(&self.shared.recorder).stop();
                false
            }
        }
    }

    fn pause(&mut self) {
        lock(&self.shared.recorder).pause();
        // FIFO barrier: events accepted before the gate closed must
        // reach the recorder before the caller trims (C# synchronous
        // hook ordering).
        if let Some(hook) = &self.hook {
            hook.flush();
        }
    }

    fn resume(&mut self, host: &dyn PlatformHost) {
        lock(&self.shared.recorder).resume(host);
    }

    fn clear(&mut self) {
        lock(&self.shared.recorder).clear();
    }

    fn trim_last_key_event(&mut self, settings: &Settings) {
        lock(&self.shared.recorder).trim_last_key_event(settings);
    }

    fn trim_last_key_event_for_trigger(
        &mut self,
        settings: &Settings,
        trigger: Option<crate::recording::TriggerChord>,
    ) {
        lock(&self.shared.recorder).trim_last_key_event_for_trigger(settings, trigger);
    }

    fn trim_last_mouse_clicks(&mut self, host: &dyn PlatformHost, settings: &Settings) {
        lock(&self.shared.recorder).trim_last_mouse_clicks(host, settings);
    }

    /// `Stop`: unhook first, `TimeEndPeriod(2)`, then trim trailing
    /// DELAYs and hand back the recorded list. cross-platform design ordering: clear
    /// `_recording` BEFORE `UnhookWindowsHookEx` so no event enqueued
    /// between the flag flip and the unhook can pass `accepts_events`.
    fn stop(&mut self) -> Vec<SharedCommand> {
        lock(&self.shared.recorder).mark_stopped();
        // Drain events accepted before `mark_stopped` closed the gate —
        // InputHook::drop joins the pump first, so the dispatcher still
        // delivers the backlog; flush() makes the ordering explicit for
        // the trim below (best-effort, same as the UI tap).
        if let Some(hook) = &self.hook {
            hook.flush();
        }
        self.hook = None; // Drop unhooks + joins the pump/dispatcher threads.
                          // `stop()` has no `PlatformHost` parameter; the winmm call is
                          // process-global so the module-level FFI is equivalent.
        super::time_end_period(2);
        lock(&self.shared.recorder).stop()
    }
}

/// Translate one [`RecordedInput`] into the matching [`Recorder::on_*_at`]
/// call. Runs on the hook dispatcher thread; `event_ms` is the proc-side
/// `GetTickCount64` stamp so DELAYs measure event-to-event time like the
/// C# synchronous hook callbacks.
fn dispatch_event(shared: &Shared, ev: RecordedInput, event_ms: i64) {
    let settings = lock(&shared.settings);
    let host: &dyn PlatformHost = &shared.host;
    let mut rec = lock(&shared.recorder);
    match ev {
        RecordedInput::Key { vk, up, sys, .. } => {
            // up -> KeyUp/KeyDown; sys (WM_SYSKEY*) -> on_sys_key_event_at
            // — the route decision lives in windows_pure (unit-tested).
            let d = recorded_key_dispatch(vk, up, sys);
            // `SysHook_KeyboardEvent`: WM_SYSKEYUP bypasses the
            // empty-list/just-resumed skip that WM_KEYUP gets.
            if d.sys {
                rec.on_sys_key_event_at(d.vk, d.event, event_ms, host, &settings);
            } else {
                rec.on_key_event_at(d.vk, d.event, event_ms, host, &settings);
            }
        }
        RecordedInput::Mouse {
            msg,
            x,
            y,
            mouse_data,
            ..
        } => match recorded_mouse_dispatch(msg) {
            RecordedMouseDispatch::Move => rec.on_mouse_move_at(x, y, event_ms, host, &settings),
            RecordedMouseDispatch::Button(code) => {
                rec.on_mouse_button_at(x, y, code, event_ms, host, &settings)
            }
            RecordedMouseDispatch::Wheel(code) => {
                // `(int)mouseData / 65536` — signed division of the WHOLE
                // DWORD per reference the specification, so the low MK_*
                // word stays in (the cross-platform design's clean-high-word read diverges
                // for negative deltas with modifier flags held). The
                // `/ 120` notch step happens in `on_mouse_wheel_inner`.
                // C# records the command even when the delta is zero.
                // The WheelScroll field constants live in windows_pure.
                let raw = windows_wheel_field_delta(mouse_data);
                rec.on_mouse_wheel_at(
                    x,
                    y,
                    recorded_wheel_scroll(code, raw),
                    event_ms,
                    host,
                    &settings,
                );
            }
            // `SysHook_MouseEvent` records EVERY message verbatim —
            // `(MouseEventCodes)mouseEventCode` preserves unknown ids
            // (XBUTTON 523-525, etc.) with WheelDelta = 0.
            RecordedMouseDispatch::Other(other) => rec.on_mouse_button_at(
                x,
                y,
                MouseEventCodes::Other(other),
                event_ms,
                host,
                &settings,
            ),
        },
    }
}
