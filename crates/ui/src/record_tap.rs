//! Platform input-tap plumbing for the recording session — the missing
//! half of `RecorderApp::begin_recording` (internal design notes Bug 2).
//!
//! The engine owns two different tap shapes:
//!
//! - macOS [`MacInputRecorder`] is a raw `CGEventTap` event *source*; it
//!   converts `CGEvent`s into [`RecordedInputEvent`]s. `Inner` feeds them
//!   into the shared [`Recorder`] through `record_*_event`, exactly like
//!   the documented drain mapping in `backends/macos/recorder.rs`.
//! - Windows has no equivalent raw source wired to the UI: the LL hooks
//!   live in `backends::windows::InputHook`, which delivers
//!   [`RecordedInput`]s on its dispatcher thread. `Inner::feed_windows_input`
//!   applies the same translation `WinInputRecorder::dispatch_event` uses.
//!
//! Both taps call back into `Inner` through a `Weak`, so a stopped or
//! dropped app never keeps the tap alive, and `RecorderApp::with_host`
//! (the test constructor) disables the tap entirely — unit tests feed
//! events through `Inner::feed_*` directly.

use std::sync::Weak;
#[cfg(any(windows, target_os = "linux"))]
use std::sync::{atomic::AtomicBool, Arc};

use crate::record_play::Inner;

/// Running platform input tap. `stop` tears the OS hook down and joins
/// the tap's threads (bounded — the macOS wrapper waits on a channel the
/// tap thread services, Windows `InputHook::drop` joins its pump).
#[cfg(target_os = "macos")]
pub(crate) struct InputTapHandle {
    /// Signals the owner thread to stop the `MacInputRecorder`.
    stop_tx: std::sync::mpsc::Sender<()>,
    /// The owner thread — joins after the recorder reports stopped.
    join: Option<std::thread::JoinHandle<()>>,
}

/// Running platform input tap — Windows keeps the `InputHook` itself;
/// dropping it unhooks and joins the pump/dispatcher threads.
#[cfg(windows)]
pub(crate) struct InputTapHandle {
    hook: Option<openrecorder_engine::backends::InputHook>,
}

/// Running platform input tap — Linux keeps the
/// `LinuxInputRecorder` itself; dropping it stops the XInput2
/// capture thread.
#[cfg(target_os = "linux")]
pub(crate) struct InputTapHandle {
    recorder: Option<openrecorder_engine::LinuxInputRecorder>,
}

/// Placeholder on platforms without an input backend.
#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
pub(crate) struct InputTapHandle;

impl InputTapHandle {
    /// Stop the tap. Idempotent; also runs on drop.
    pub(crate) fn stop(&mut self) {
        #[cfg(target_os = "macos")]
        {
            let _ = self.stop_tx.send(());
            if let Some(join) = self.join.take() {
                let _ = join.join();
            }
        }
        #[cfg(windows)]
        {
            // Drop runs InputHook's unhook + thread joins — the
            // dispatcher drains every event enqueued before the unhook
            // (`WinInputHook.Stop` -> `UninstallHooks` ordering), so
            // the stop/pause trim that follows sees the triggering
            // event as the command-list tail.
            self.hook = None;
        }
        #[cfg(target_os = "linux")]
        {
            if let Some(mut recorder) = self.recorder.take() {
                recorder.stop();
            }
        }
        #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
        {}
    }

    /// Stop from pause — queued input occurred while the gate was
    /// closed and no trim follows, so it must drop, not deliver
    /// past the gate (Linux X11 stop drain). Windows procs drop
    /// paused input at enqueue and macOS delivers synchronously
    /// through the gate, so plain `stop` is already discard-safe
    /// there.
    pub(crate) fn stop_discard_queued(&mut self) {
        #[cfg(target_os = "linux")]
        {
            if let Some(mut recorder) = self.recorder.take() {
                recorder.stop_discard_queued();
            }
        }
        #[cfg(not(target_os = "linux"))]
        self.stop();
    }

    /// Drain barrier, deliver mode — see `Inner::drain_input_tap`.
    /// No-op where the tap delivers synchronously (macOS CGEventTap
    /// runs the feed inside the tap callback, like the specified
    /// hook proc).
    #[cfg(windows)]
    pub(crate) fn flush(&self) {
        if let Some(hook) = &self.hook {
            hook.flush();
        }
    }

    /// Linux drain barrier, deliver mode: the capture thread
    /// delivers everything queued before the pause mark (gate
    /// bypassed) so the trim sees the triggering event.
    #[cfg(target_os = "linux")]
    pub(crate) fn flush(&self) {
        if let Some(recorder) = &self.recorder {
            recorder.flush_deliver();
        }
    }

    /// Mid-session InputCapture failure (consent revoked, capture
    /// disabled/failed): user-facing text, `None` while healthy or
    /// on the X11 path. Start-time denial already fails
    /// `start_input_tap`; without this poll a revoke mid-recording
    /// left a silently dead session recording nothing.
    #[cfg(target_os = "linux")]
    pub(crate) fn portal_recording_error(&self) -> Option<String> {
        portal_error_text(&self.recorder.as_ref()?.portal_status()?)
    }

    #[cfg(not(target_os = "linux"))]
    pub(crate) fn portal_recording_error(&self) -> Option<String> {
        None
    }

    /// Linux drain barrier, discard mode: queued input drops
    /// through the closed gate before resume reopens it, so the
    /// resume click cannot record as a stray button-up.
    #[cfg(target_os = "linux")]
    pub(crate) fn flush_discard(&self) {
        if let Some(recorder) = &self.recorder {
            recorder.flush_discard();
        }
    }
}

impl Drop for InputTapHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// User-facing text for a mid-session portal capture failure, `None`
/// while the session is healthy (armed/active/establishing) or idle.
#[cfg(target_os = "linux")]
fn portal_error_text(status: &openrecorder_engine::PortalCaptureStatus) -> Option<String> {
    use openrecorder_engine::PortalCaptureState;
    match status.state {
        PortalCaptureState::Disabled | PortalCaptureState::Revoked | PortalCaptureState::Failed => {
            Some(format!(
                "Wayland input recording stopped ({}) — the desktop \
                 revoked or disabled input capture; stop and start \
                 recording again to re-grant consent",
                bounded_reason(status.last_error.as_deref())
            ))
        }
        _ => None,
    }
}

/// The failure reason comes from the compositor/portal over D-Bus, so
/// it is untrusted display text: an unbounded or control-character
/// laden string would blow up the warning dialog (and the caller's
/// seen-warning set that retains it), and an empty one rendered as a
/// bare `stopped ()`. Flatten to one line, cap the length, and fall
/// back to a generic reason when nothing printable remains.
#[cfg(target_os = "linux")]
fn bounded_reason(raw: Option<&str>) -> String {
    const MAX_CHARS: usize = 512;
    // Trim first so leading blank/control padding cannot consume the
    // whole cap and hide the printable reason behind it.
    let raw = raw
        .unwrap_or_default()
        .trim_matches(|c: char| c.is_whitespace() || c.is_control());
    // Flatten controls, retaining a little context past the cap
    // so the cut can land on a grapheme boundary: a cluster
    // straddling the cap drops whole instead of leaving half of
    // itself before the ellipsis.
    let mut flattened = String::new();
    let mut flattened_chars = 0usize;
    let mut truncated = false;
    for ch in raw.chars() {
        if flattened_chars == MAX_CHARS + 64 {
            truncated = true;
            break;
        }
        flattened.push(if ch.is_control() { ' ' } else { ch });
        flattened_chars += 1;
    }
    let out = if truncated || flattened_chars > MAX_CHARS {
        format!(
            "{}…",
            openrecorder_app::grapheme_safe_head(&flattened, MAX_CHARS)
        )
    } else {
        flattened
    };
    let out = out.trim();
    if out.is_empty() {
        "capture session ended".to_string()
    } else {
        out.to_string()
    }
}

/// Install the platform input tap feeding `inner`. Returns `Err` when the
/// OS refuses the hook (missing Accessibility/Input Monitoring permission
/// on macOS, `SetWindowsHookEx` failure on Windows) — the caller treats
/// that like the specified `Start()` returning false.
#[cfg(target_os = "macos")]
pub(crate) fn start_input_tap(inner: Weak<Inner>) -> Result<InputTapHandle, String> {
    use openrecorder_engine::MacInputRecorder;

    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<bool>();
    let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
    // Kept for the post-handshake re-stamp — `inner` itself moves into
    // the tap thread's event handler.
    let note_inner = inner.clone();
    // `MacInputRecorder` owns a `CFRunLoop`-holding `InputTap` and is not
    // `Send`; it must live on its own thread for its whole lifetime.
    let join = std::thread::Builder::new()
        .name("MacInputRecorder".into())
        .spawn(move || {
            let mut recorder = MacInputRecorder::new();
            recorder.set_event_handler(move |ev| {
                if let Some(inner) = inner.upgrade() {
                    inner.feed_recorded_event(ev);
                }
            });
            let ok = recorder.start();
            let _ = ready_tx.send(ok);
            if !ok {
                return;
            }
            // Block until `InputTapHandle::stop` signals (or the sender is
            // dropped), then tear the CGEventTap down — `stop` joins the
            // tap's runloop thread, so no handler call outlives this.
            let _ = stop_rx.recv();
            recorder.stop();
        })
        .map_err(|e| format!("cannot spawn input tap thread: {e}"))?;

    match ready_rx.recv_timeout(std::time::Duration::from_secs(5)) {
        Ok(true) => {
            // The CGEventTap is installed and its runloop is live —
            // re-arm the recorder's delay clock like the Windows
            // `InputHook` path (`RecordForm_Load` stamps `_timeHolder`
            // only after the hooks exist) so tap-setup latency isn't
            // absorbed into the first recorded DELAY.
            if let Some(inner) = note_inner.upgrade() {
                inner.note_input_source_ready();
            }
            Ok(InputTapHandle {
                stop_tx,
                join: Some(join),
            })
        }
        Ok(false) => {
            let _ = join.join();
            Err("CGEventTap could not be created — grant Accessibility and \
                 Input Monitoring permission in System Settings → Privacy & \
                 Security."
                .to_string())
        }
        Err(e) => {
            // The tap thread may still be inside `recorder.start()` or
            // about to block in `stop_rx.recv()` — a tap succeeding
            // just after the timeout would wait on `stop_rx` forever
            // while `stop_tx` is still alive here, so `join` would
            // never return and `begin_recording` would hang the UI
            // thread. Dropping `stop_tx` makes that `recv` fail so the
            // thread tears the tap down and exits.
            drop(stop_tx);
            let _ = join.join();
            Err(format!("input tap did not start: {e}"))
        }
    }
}

/// Windows: `InputHook` runs its own pump + dispatcher threads and calls
/// `on_event` per low-level input event — feed them straight into `Inner`.
/// `accepting` is the session `Recorder`'s hook-time gate flag
/// (`Recorder::accepting_flag`): the LL hook procs drop events while it
/// reads false, so input during pause/after stop is never enqueued —
/// the cross-platform design's `_recording && !_paused`-inside-the-proc behaviour.
#[cfg(windows)]
pub(crate) fn start_input_tap(
    inner: Weak<Inner>,
    accepting: Arc<AtomicBool>,
) -> Result<InputTapHandle, String> {
    use openrecorder_engine::backends::InputHook;

    let ready_inner = inner.clone();
    let hook = InputHook::start_stamped(
        move |ev, time_ms| {
            if let Some(inner) = inner.upgrade() {
                inner.feed_windows_input(ev, time_ms);
            }
        },
        accepting,
    )
    .map_err(|e| e.to_string())?;
    // `RecordForm_Load` stamps `_timeHolder` only after the hooks
    // install — re-arm the delay clock now that events can flow.
    if let Some(inner) = ready_inner.upgrade() {
        inner.note_input_source_ready();
    }
    Ok(InputTapHandle { hook: Some(hook) })
}

/// Linux: `LinuxInputRecorder` runs XInput2 raw capture on its own
/// thread (InputCapture portal + libei on Wayland-native) and calls
/// the handler per global input event — feed them straight into
/// `Inner`, like the macOS tap. `accepting` is the session
/// `Recorder`'s gate flag: capture drops input while paused/stopped
/// (the Windows proc-gate counterpart), and the flush/stop drains
/// deliver what was queued before the gate closed so the
/// pause/stop trims remove the triggering event, not an earlier
/// legitimate command the async capture thread had not fed yet.
#[cfg(target_os = "linux")]
pub(crate) fn start_input_tap(
    inner: Weak<Inner>,
    accepting: Arc<AtomicBool>,
) -> Result<InputTapHandle, String> {
    use openrecorder_engine::LinuxInputRecorder;

    let ready_inner = inner.clone();
    let mut recorder = LinuxInputRecorder::new();
    recorder.set_accepting_flag(accepting);
    recorder.set_event_handler(move |ev, event_ms| {
        if let Some(inner) = inner.upgrade() {
            inner.feed_linux_event(ev, event_ms);
        }
    });
    if !recorder.start() {
        return Err(
            "Input capture could not start — on X11 an XInput2-capable DISPLAY \
             is required; on native Wayland the InputCapture portal must be \
             available and its consent dialog granted (see stderr for the \
             exact reason)."
                .to_string(),
        );
    }
    if let Some(inner) = ready_inner.upgrade() {
        inner.note_input_source_ready();
    }
    Ok(InputTapHandle {
        recorder: Some(recorder),
    })
}

/// No platform input backend on this OS (BSD/…) — recording must
/// NOT silently succeed: `begin_recording` treats `Err` like the specified
/// `SystemHook.InstallHooks` `SetWindowsHookEx` failure (roll back the
/// session and surface the reason) instead of showing the record strip
/// over a recorder that can never capture an event (audit W4-M5).
#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
pub(crate) fn start_input_tap(_inner: Weak<Inner>) -> Result<InputTapHandle, String> {
    Err("input recording is not supported on this platform".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    fn status(
        state: openrecorder_engine::PortalCaptureState,
        last_error: Option<&str>,
    ) -> openrecorder_engine::PortalCaptureStatus {
        openrecorder_engine::PortalCaptureStatus {
            state,
            capabilities: 0,
            last_error: last_error.map(str::to_string),
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn portal_error_only_for_terminal_states() {
        use openrecorder_engine::PortalCaptureState as S;
        for state in [S::Idle, S::Establishing, S::Enabled, S::Active] {
            assert_eq!(portal_error_text(&status(state, Some("boom"))), None);
        }
        for state in [S::Disabled, S::Revoked, S::Failed] {
            let text = portal_error_text(&status(state, Some("boom"))).unwrap();
            assert!(text.contains("(boom)"), "{text}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn portal_error_reason_is_bounded_single_line() {
        use openrecorder_engine::PortalCaptureState as S;
        // Empty / whitespace / control-only reasons fall back instead
        // of rendering a bare `stopped ()`.
        for raw in [None, Some(""), Some("  \n\t "), Some("\u{0}\u{7}")] {
            let text = portal_error_text(&status(S::Failed, raw)).unwrap();
            assert!(text.contains("(capture session ended)"), "{text}");
        }
        // Embedded newlines/control chars flatten to spaces.
        let text = portal_error_text(&status(S::Revoked, Some("line1\nline2\u{1b}[31m"))).unwrap();
        assert!(text.contains("(line1 line2 [31m)"), "{text}");
        assert!(!text.contains('\n') && !text.contains('\u{1b}'), "{text}");
        // A compositor-supplied mega-string is capped (char-boundary
        // safe with multibyte input) and marked as truncated.
        let huge = "é".repeat(100_000);
        let text = portal_error_text(&status(S::Disabled, Some(&huge))).unwrap();
        assert!(text.chars().count() < 700, "{}", text.chars().count());
        assert!(text.contains('…'), "{text}");
        // Leading blank/control padding must not consume the cap and
        // hide the printable reason behind it.
        let padded = format!("{}\u{0}real reason", " ".repeat(600));
        let text = portal_error_text(&status(S::Failed, Some(&padded))).unwrap();
        assert!(text.contains("(real reason)"), "{text}");
        // A cap landing inside a grapheme cluster drops it whole
        // instead of leaving half a flag pair before the ellipsis.
        let split = format!("{}\u{1f1fb}\u{1f1f3}tail", "a".repeat(511));
        let text = portal_error_text(&status(S::Failed, Some(&split))).unwrap();
        assert!(
            text.contains(&format!("({}\u{2026})", "a".repeat(511))),
            "{text}"
        );
        assert!(!text.contains('\u{1f1fb}') && !text.contains('\u{1f1f3}'));
        // Exactly at the cap: no truncation marker.
        let exact = "a".repeat(512);
        let text = portal_error_text(&status(S::Failed, Some(&exact))).unwrap();
        assert!(!text.contains('…'), "{text}");
    }

    /// Stop/flush latch invariants on a handle whose tap never
    /// started (and after it has stopped): every entry point is a
    /// no-op rather than a panic, hang, or resurrected recorder, in
    /// any order and repeated — pause/stop/shutdown/drop can race
    /// these calls against each other.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_handle_stop_flush_idempotent_any_order() {
        let mut tap = InputTapHandle {
            recorder: Some(openrecorder_engine::LinuxInputRecorder::new()),
        };
        tap.flush();
        tap.flush_discard();
        assert_eq!(tap.portal_recording_error(), None);
        tap.stop_discard_queued();
        // After stop the recorder is gone: flushes and a second
        // (deliver-mode) stop must not resurrect or re-drain it.
        tap.flush();
        tap.flush_discard();
        tap.stop();
        tap.stop_discard_queued();
        assert_eq!(tap.portal_recording_error(), None);
        drop(tap);

        let mut empty = InputTapHandle { recorder: None };
        empty.flush();
        empty.flush_discard();
        empty.stop();
        empty.stop_discard_queued();
        assert_eq!(empty.portal_recording_error(), None);
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn portal_recording_error_none_off_linux() {
        #[cfg(windows)]
        let mut tap = InputTapHandle { hook: None };
        #[cfg(target_os = "macos")]
        let mut tap = InputTapHandle {
            stop_tx: std::sync::mpsc::channel().0,
            join: None,
        };
        #[cfg(not(any(windows, target_os = "macos")))]
        let mut tap = InputTapHandle;
        assert_eq!(tap.portal_recording_error(), None);
        tap.stop();
        tap.stop_discard_queued();
        tap.stop();
    }
}
