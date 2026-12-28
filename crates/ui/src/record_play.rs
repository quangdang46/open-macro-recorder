//! Record/play orchestration — the glue connecting the engine's
//! [`Recorder`] (recording session) and [`PlaybackEngine`] to the command
//! list ([`MacroCommandsCollection`]), the settings store and the strip
//! state types in [`crate::strips`].
//!
//! This is the Rust implementation of the record/play half of
//! the specification (which mirrors
//! the specified behaviour the specification):
//!
//! - `RegisterMainHotkeys` / `OnRecordHotkey` / `ToggleRecordingPause` /
//!   `RegisterRecordingHotkeys` — the record-key toggle, the abort-rec
//!   hotkey and the pause/resume hotkey paths (the hotkey path trims the
//!   KEY event, the strip button trims MOUSE clicks — preserved verbatim).
//! - `BeginRecording` / `OnStopRecordClick` — confirm-on-overwrite
//!   (`HideRecordingConfirmation`), hotkey suspend/resume, merge modes
//!   (Replace / InsertAtCursor / Append / PlayThenRecord) and the
//!   "Recorded N commands" status.
//! - `StartPlayback` + the `PlaybackFinished` handler — engine creation,
//!   `DontRestoreMousePosition` (`Current` mode or `HidePlayWnd`),
//!   `NumberOfPlaybacks` save/restore, hotkey hand-off and the
//!   play-then-record chain.
//!
//! ## Threading
//!
//! [`PlaybackEngine`] is `Send + Sync` (all state lives in `Arc<Shared>`),
//! so — unlike the specified dedicated playback thread — it is owned directly by
//! [`RecorderApp`] behind a `Mutex<Option<Arc<PlaybackEngine>>>`. Its event
//! handlers fire on the engine's worker thread; they update
//! [`PlaybackStripState`] / [`RecordStripState`] (plain data behind
//! `Mutex`) and then invoke the `state_listener` so the Slint side can
//! refresh. Hotkey callbacks fire on the host's input thread and call the
//! same [`Inner`] methods — every mutation is mutex/atomic-guarded, which
//! replaces the specified's `Dispatcher.UIThread.Post` marshalling. Operations
//! that genuinely need the UI thread (dialogs, `run_on_ui_thread`) go
//! through [`UiRequest`] and are drained by [`RecorderApp::take_ui_requests`].
//!
//! ## Deliberate simplifications vs C#
//!
//! - The undo engine (`PushUndo`/`_undoEngine`) is a separate bead; the
//!   merge still computes `undo_index`/`undo_description` via
//!   [`merge_recorded`] and exposes them through
//!   [`RecorderApp::last_record_merge`].
//! - `HotkeyBindings.RegisterAll()` (macro-hotkey restore after playback)
//!   belongs to the launcher bead; `host.unregister_hotkeys()` clears ALL
//!   host hotkeys exactly like the specified `Host.UnregisterHotkeys`, so the
//!   launcher must re-register on the next `state_listener` tick.
//! - The `.mcr` file watcher (`InitFileSystemWatcher`) lives in
//!   `file_watch.rs` / `AppState::sync_file_watch`.
//! - Recorded-command merge mutates the collection minimally (clear+add /
//!   `insert_at`) instead of re-`add`ing existing commands, so PLAY MACRO
//!   `#ext<N>` suffixes and the label map of untouched commands are not
//!   churned on every stop.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard, Weak};

#[cfg(windows)]
use openrecorder_engine::backends::RecordedInput;
use openrecorder_engine::collection::FileMacroParser;
use openrecorder_engine::mcr;
#[cfg(target_os = "linux")]
use openrecorder_engine::LinuxRecordedEvent;
#[cfg(windows)]
use openrecorder_engine::WINDOWS_WHEEL_DELTA;
use openrecorder_engine::{
    create_host, effective_hotkey_chord, hotkey_chords_collide, merge_recorded, HotkeyModifiers,
    InputRecorder, KeyboardEventType, MacroCommandsCollection, MouseEventCodes, PlatformHost,
    PlaybackEngine, PlaybackEvent, PlaybackHost, RecordMergeMode, Recorder, Settings,
    SharedCommand, TriggerChord, WheelScroll,
};
#[cfg(target_os = "macos")]
use openrecorder_engine::RecordedInputEvent;

use crate::dialog_text::backend_warning_dialog_texts;
use crate::record_tap::{self, InputTapHandle};
use crate::strips::{PlaybackStripState, RecordStripState, StripEnv};

// ---------- UI requests (dialogs / UI-thread actions) ----------

/// Requests the playback host needs the UI layer to service. Drained via
/// [`RecorderApp::take_ui_requests`]; blocking requests carry an
/// `mpsc::Sender` the UI answers after showing its dialog (the worker
/// thread blocks on `recv`, exactly like the specified modal dialog).
pub enum UiRequest {
    /// `IPlaybackHost.ShowMessage` / `Host.ShowMessage`.
    ShowMessage(String),
    /// `MessageBox.Show(text, caption)` variant — explicit C# caption.
    /// Non-blocking: shell notifications (warnings, vetoes) that no
    /// worker waits on.
    ShowMessageTitled { text: String, title: String },
    /// Playback-host `MessageBox.Show(text, caption)` (RUN CSHARP error
    /// reports): modal like the runner/headless hosts, so the worker
    /// blocks on `reply` until the dialog is dismissed instead of
    /// injecting the next commands behind the error box.
    ShowMessageTitledModal {
        text: String,
        title: String,
        reply: mpsc::Sender<()>,
    },
    /// `IPlaybackHost.ShowMessageBlocking` — the specified `MESSAGE BOX`
    /// command's modal `TopMostMessageBox`; the worker blocks on `reply`
    /// until the dialog is dismissed.
    ShowMessageModal {
        text: String,
        reply: mpsc::Sender<()>,
    },
    /// `IPlaybackHost.ConfirmYesNo` — reply `true` = Yes.
    ConfirmYesNo {
        text: String,
        reply: mpsc::Sender<bool>,
    },
    /// `IPlaybackHost.PromptString`.
    PromptString {
        text: String,
        multiline: bool,
        reply: mpsc::Sender<String>,
    },
    /// `IPlaybackHost.PromptInt`.
    PromptInt {
        text: String,
        default_value: i32,
        reply: mpsc::Sender<i32>,
    },
    /// `IPlaybackHost.RunOnUiThread` — execute on the UI thread.
    RunOnUiThread(Box<dyn FnOnce() + Send>),
    /// Step-by-step hotkey — needs the UI-side list selection, so it is
    /// routed through the request queue like the other UI-touching work.
    /// Carries the press's arming generation: unlike PLAY/RECORD, whose
    /// dispatch acts synchronously and re-validates the generation at
    /// the act, this request only acts when the shell drains it, so the
    /// service must re-validate then — a press queued before a modal
    /// suspend (Settings/edit/Welcome) tore the arming down must drop
    /// instead of playing behind the dialog, exactly like a queued
    /// PLAY/RECORD dispatch after the suspend.
    StepPlayback { gen: u64 },
    /// `record_start` Replace-mode overwrite prompt reached from a path
    /// that cannot show the dialog synchronously (the RECORD hotkey).
    /// Carries the press's arming generation (`None` for the
    /// menu/toolbar path, which resolves inline and leaves a stale
    /// request that must no-op): like [`UiRequest::StepPlayback`], the
    /// service re-validates it at drain time, so a press queued before
    /// a modal suspend (Settings/edit/Welcome) drops instead of
    /// showing — and acting — behind the dialog that opened after it.
    ConfirmRecordOverwrite { gen: Option<u64> },
    /// WAIT FOR USER strip transition — `true` entering the wait
    /// ("Waiting for user...", pause disabled), `false` leaving it.
    /// The recorder applies this to its strip state inside the host
    /// callback; the launcher owns its strip state in the bin, so it
    /// queues this request instead.
    PlaybackWaitUser { waiting: bool },
    /// A process handoff the shell spawned (elevated relaunch /
    /// hotkey launcher) finished its start phase: `success` is the
    /// helper's exit verdict (auth approved + replacement started,
    /// or launcher still running / forwarded to a running one).
    /// The shell exits this instance only on success — an auth
    /// cancel or an instantly-crashing launcher must not take the
    /// recorder down with it.
    HandoffFinished { elevated: bool, success: bool },
}

// ---------- public enums ----------

/// Port of the cross-platform design `PlayMode`. `XTimes` is not a
/// mode — it is `All` with an explicit `NumberOfPlaybacks`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlayMode {
    All,
    Selection,
    FromPosition,
    ToPosition,
    /// `PlaybackModes.Current` — play one command, step forward on finish.
    Current,
    /// Play everything, then start recording in Append mode.
    PlayAllThenRecord,
}

/// Result of [`RecorderApp::record_start`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordStartOutcome {
    /// Recording began.
    Started,
    /// A previous recording is still active (`if (_recording) return`).
    AlreadyRecording,
    /// Replace-mode overwrite needs confirmation — call
    /// [`RecorderApp::confirm_record_start`] or
    /// [`RecorderApp::cancel_record_start`].
    AwaitingConfirmation,
    /// The platform refused to start the input hook.
    Failed,
}

/// What [`RecorderApp::last_record_merge`] reports — the undo payload the
/// `UndoEngine.LogAction` would have stored.
#[derive(Clone)]
pub struct RecordMergeInfo {
    pub undo_index: usize,
    pub undo_description: String,
    pub recorded_count: usize,
    /// The merge mode the recording ran under — the document state
    /// needs it to preserve/remap selection like `BulkAddCommands`
    /// (only Replace wipes `ListViewItem`s).
    pub mode: RecordMergeMode,
    /// Serialized recorded commands — the specified `LogAction` payload
    /// (`item.ToString() + "\n"` per command), adopted by the document
    /// state for undo/redo.
    pub undo_payload: String,
    /// Post-merge collection snapshot — the document adopt must use
    /// THIS, not the live collection: a second session can finish
    /// before the shell tick drains the first merge, and adopting
    /// the live (already re-merged) collection for the first entry
    /// would apply the second session's commands twice.
    pub merged: Vec<SharedCommand>,
}

impl std::fmt::Debug for RecordMergeInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecordMergeInfo")
            .field("undo_index", &self.undo_index)
            .field("undo_description", &self.undo_description)
            .field("recorded_count", &self.recorded_count)
            .field("mode", &self.mode)
            .field("undo_payload", &self.undo_payload)
            .field("merged_len", &self.merged.len())
            .finish()
    }
}

/// Snapshot of a finished playback for the UI's "select last played"
/// logic (`frmPlay_PlaybackFinished`: `num = startIndex + LastCmdPlayed - 1`,
/// plus one extra step in `Current` mode).
#[derive(Debug, Clone, Copy)]
pub struct PlaybackResult {
    /// Monotonic per-`start_playback` id — distinguishes two identical
    /// fast playbacks that finish inside one UI tick (same
    /// `last_cmd_played`/`start_index`/`mode` tuple would dedup the
    /// second finish away and strand the hidden main window).
    pub generation: u64,
    /// `PlaybackEngine.LastCmdPlayed` (already minus imported commands).
    pub last_cmd_played: isize,
    /// `_playbackStartIndex` — first index of the played slice.
    pub start_index: usize,
    pub mode: PlayMode,
    /// `AutoCloseAfterPlayback` for `Current` mode — the strip closes.
    pub close_playback_strip: bool,
}

// ---------- internals ----------

fn lock<'a, T>(mutex: &'a Mutex<T>) -> MutexGuard<'a, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Which tail-trim the specified stop path applies after unhooking — both
/// `RecordForm` stop paths trim something (`_hkAbort_Pressed` removes the
/// trailing key event, `tbtnStop_MouseUp` removes trailing mouse clicks).
#[derive(Clone, Copy, PartialEq, Eq)]
enum StopTrim {
    /// `_hkAbort_Pressed` — `RemoveLastKeyEvent` before `StopRecording`.
    KeyEvent,
    /// `tbtnStop_MouseUp` — `RemoveLastMouseClicks` before stop.
    MouseClicks,
    /// OS close of the strip window. A bare close (taskbar menu)
    /// trims nothing, but the keyboard close chord (Alt+F4) was
    /// itself recorded before the close request arrived — leaving
    /// it would end the macro with an unmatched Alt+F4 press that
    /// closes the foreground window at playback. Trim that
    /// identified chord, and only while its F4 press is still the
    /// tail key event with no release drained: a balanced Alt+F4
    /// tap ahead of a mouse close is genuine recorded content.
    WindowClose,
}

/// Which configured hotkey fired — keeps `register_hotkey` callbacks small
/// and the dispatch table in one place. (The engine registers its own
/// playback abort/pause hotkeys directly on the host; those never reach
/// this enum.)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum HotkeyAction {
    PlayAll,
    RecordToggle,
    StepPlayback,
    AbortRecording,
}

impl HotkeyAction {
    /// User-facing name used in hotkey-conflict diagnostics.
    fn label(self) -> &'static str {
        match self {
            HotkeyAction::PlayAll => "PLAY",
            HotkeyAction::RecordToggle => "RECORD",
            HotkeyAction::StepPlayback => "STEP PLAYBACK",
            HotkeyAction::AbortRecording => "STOP RECORDING",
        }
    }
}

/// `IPlaybackHost` for the engine — implementation of the Avalonia `PlaybackHost`
/// delegate bag wired in `WireHost()`. Holds only a
/// `Weak<Inner>` so host -> callback -> Inner -> host is not a cycle.
struct AppPlaybackHost {
    inner: Weak<Inner>,
}

/// Cap on playback dialog text handed to the shell. The text is
/// macro-authored or an engine error report embedding a command
/// line, so one extreme line could otherwise hand the modal dialog
/// an unbounded body (layout hang / unreadable box) while the
/// worker blocks behind it. Ordinary messages render exactly as
/// before; only the display copy is truncated, with the true
/// length noted. Deliberately unlike
/// [`crate::dialog_text::bounded_display_line`]: this text may
/// legitimately span lines, so it is capped but never escaped or
/// folded onto one line.
fn bounded_dialog_text(text: &str, max_chars: usize) -> String {
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_string();
    }
    // Grapheme-safe head within the same char budget: a cluster
    // straddling the cap drops whole instead of leaving half of
    // itself against the ellipsis.
    let head = openrecorder_app::grapheme_safe_head(text, max_chars);
    format!("{head}… ({total} chars total)")
}

impl AppPlaybackHost {
    fn upgrade(&self) -> Option<Arc<Inner>> {
        self.inner.upgrade()
    }

    fn push(&self, request: UiRequest) {
        if let Some(inner) = self.upgrade() {
            lock(&inner.ui_requests).push(request);
            inner.notify();
        }
    }
}

impl PlaybackHost for AppPlaybackHost {
    /// `_host.IsStoppedFunc = () => _engine == null || _engine.IsStopped`.
    fn is_stopped(&self) -> bool {
        match self.upgrade().and_then(|i| i.engine()) {
            Some(engine) => engine.is_stopped(),
            None => true,
        }
    }

    /// `_host.PauseRequested = () => _engine?.Pause()`.
    fn pause_playback(&mut self) {
        if let Some(engine) = self.upgrade().and_then(|i| i.engine()) {
            engine.pause();
        }
    }

    /// `_host.ResumeRequested = () => _engine?.Resume()`.
    fn resume_playback(&mut self) {
        if let Some(engine) = self.upgrade().and_then(|i| i.engine()) {
            engine.resume();
        }
    }

    /// `_host.StopRequested = () => _engine?.Stop()`.
    fn stop_playback(&mut self) {
        if let Some(engine) = self.upgrade().and_then(|i| i.engine()) {
            engine.stop();
        }
    }

    /// `PauseWaitRequested`: unregister the playback abort/pause chords +
    /// `_playbackWindow?.WaitForUser(true)` — status "Waiting for user...",
    /// pause button disabled. `PausePlayWaitForUser` drops only
    /// `_hkAbort`/`_hkPause`; the main-window hotkeys stay armed.
    fn pause_play_wait_for_user(&mut self) {
        if let Some(inner) = self.upgrade() {
            // The playback chords' guarded unregister happens engine-side
            // in `PlaybackProxy::pause_play_wait_for_user` (C#
            // `PlaybackForm.PausePlayWaitForUser`'s `.Registered` guards)
            // so headless hosts get it too.
            // C# also uninstalls the PauseOnMouse hook while waiting.
            if let Some(engine) = inner.engine() {
                engine.stop_mouse_pause_polling();
            }
            lock(&inner.playback_state).pause_play_wait_for_user();
            inner.notify();
        }
    }

    /// `ResumeWaitRequested`: `_engine?.RegisterPlaybackHotkeys()` +
    /// `WaitForUser(false)` — status restored to `PlayStatus`. C# has no
    /// `BlockInput` call here, so `BlockInputOnPlayback` stays blocked
    /// for the rest of the playback.
    fn resume_play_wait_for_user(&mut self) {
        if let Some(inner) = self.upgrade() {
            if let Some(engine) = inner.engine() {
                // A stop that landed after the engine tail's stop
                // gate must not flash the strip back to running or
                // re-arm the chords here — the `Finished` handlers
                // own the stopped strip's state. (A modal suspend
                // needs no check here: the engine refuses the
                // register while suspended, and the strip status
                // restore is truthful either way.)
                if engine.is_stopped() {
                    return;
                }
                engine.register_playback_hotkeys();
                // `PlaybackProxy::resume_play_wait_for_user` already
                // restarts the mouse poll engine-side — a second call
                // here would spawn a duplicate poll generation.
                let status = engine.play_status();
                lock(&inner.playback_state).resume_play_wait_for_user(&status);
            }
            inner.notify();
        }
    }

    /// Engine error reports (`Error executing command ...`, invalid
    /// IF/REPEAT conditions) arrive here. The dialog the shell shows
    /// for them is modal, so the worker blocks until it is dismissed
    /// — like `show_message_blocking` — instead of injecting input
    /// behind the error box, queueing one box per REPEAT iteration,
    /// or letting a scheduled `/a /c` run autoclose before the error
    /// is read. A dropped queue (app exiting) releases the worker.
    fn show_message(&self, text: &str) {
        let (tx, rx) = mpsc::channel();
        self.push(UiRequest::ShowMessageModal {
            text: bounded_dialog_text(text, 4096),
            reply: tx,
        });
        let _ = rx.recv();
    }

    /// `MessageBox.Show(text, caption)` is modal on the playback
    /// thread (RUN CSHARP error reports) — block on the reply like
    /// `show_message`, matching the runner/headless hosts. A dropped
    /// queue (app exiting) releases the worker.
    fn show_message_captioned(&self, text: &str, caption: &str) {
        let (tx, rx) = mpsc::channel();
        self.push(UiRequest::ShowMessageTitledModal {
            text: bounded_dialog_text(text, 4096),
            title: bounded_dialog_text(caption, 256),
            reply: tx,
        });
        let _ = rx.recv();
    }

    /// `TopMostMessageBox` — modal OK; the worker blocks on `recv` like
    /// the specified playback thread blocks inside `MessageBox.Show`.
    fn show_message_blocking(&self, text: &str) {
        let (tx, rx) = mpsc::channel();
        self.push(UiRequest::ShowMessageModal {
            text: bounded_dialog_text(text, 4096),
            reply: tx,
        });
        let _ = rx.recv();
    }

    /// `ConfirmRequested` — modal Yes/No; `false` when the UI never answers
    /// (disconnected channel), like the specified `?? false`.
    fn confirm_yes_no(&self, text: &str) -> bool {
        let (tx, rx) = mpsc::channel();
        self.push(UiRequest::ConfirmYesNo {
            text: bounded_dialog_text(text, 4096),
            reply: tx,
        });
        rx.recv().unwrap_or(false)
    }

    fn prompt_string(&self, text: &str, multiline: bool) -> String {
        let (tx, rx) = mpsc::channel();
        self.push(UiRequest::PromptString {
            text: bounded_dialog_text(text, 4096),
            multiline,
            reply: tx,
        });
        rx.recv().unwrap_or_default()
    }

    fn prompt_int(&self, text: &str, default_value: i32) -> i32 {
        let (tx, rx) = mpsc::channel();
        self.push(UiRequest::PromptInt {
            text: bounded_dialog_text(text, 4096),
            default_value,
            reply: tx,
        });
        rx.recv().unwrap_or(default_value)
    }

    /// `RunOnUiThread` — C# posts to the Avalonia dispatcher; here the UI
    /// drains [`UiRequest::RunOnUiThread`] and runs the action itself.
    fn run_on_ui_thread(&self, action: Box<dyn FnOnce() + Send>) {
        self.push(UiRequest::RunOnUiThread(action));
    }
}

/// All state shared between the [`RecorderApp`] handle, the engine worker
/// thread, the mouse-poll thread and the host's hotkey/input threads.
/// Mirrors the `MainWindow` fields the specified record/play paths touch.
pub(crate) struct Inner {
    host: Arc<dyn PlatformHost>,
    /// `Weak` self-reference for hotkey callbacks (same pattern as the
    /// engine's `Shared::me`) — installed by [`RecorderApp::build`].
    me: Mutex<Weak<Inner>>,
    settings: Mutex<Settings>,
    collection: Mutex<MacroCommandsCollection>,
    /// `Arc` so callbacks can clone it out of the lock, call engine
    /// methods and drop the guard before the engine emits events
    /// synchronously (its handlers read engine state — holding the mutex
    /// across `pause()`/`stop()` would deadlock on a non-reentrant Mutex).
    engine: Mutex<Option<Arc<PlaybackEngine>>>,
    recorder: Mutex<Option<Recorder>>,
    /// Running platform input tap (CGEventTap / LL hooks) feeding the
    /// recorder — installed by `begin_recording`, torn down by
    /// `finish_recording_trimmed`/`shutdown`.
    input_tap: Mutex<Option<InputTapHandle>>,
    /// Whether `begin_recording` installs the platform tap. `true` for
    /// [`RecorderApp::new`] (production); `false` for
    /// [`RecorderApp::with_host`] so tests with a `MockHost` never spawn a
    /// real OS hook.
    use_platform_tap: bool,
    /// Test seam: the next tap install fails as if the platform
    /// refused it (portal consent denied / hook install error), so
    /// the tap-failure rollback paths are deterministic without a
    /// real OS hook. Production never sets it — the setter is
    /// `#[cfg(test)]`.
    fail_next_tap_start: AtomicBool,
    /// Test seam: the next `Recorder::start` fails (early start
    /// failure, before any hotkey/tap/window state changes).
    /// Production never sets it — the setter is `#[cfg(test)]`.
    fail_next_recorder_start: AtomicBool,
    playback_state: Mutex<PlaybackStripState>,
    record_state: Mutex<RecordStripState>,
    /// `StatusBarText` (initial "Ready").
    status: Mutex<String>,
    ui_requests: Mutex<Vec<UiRequest>>,
    /// Backend warnings already surfaced as dialogs, as rendered
    /// dialog lines (see [`backend_warning_dialog_texts`]: dedup on
    /// top of the host's kind+subject dedup, per-drain dialog cap
    /// with an omitted-count summary, seen set reset at its cap)
    /// + latch for the mid-recording portal-revoke dialog, reset
    /// when recording ends so a later session can warn again.
    seen_backend_warnings: Mutex<std::collections::HashSet<String>>,
    portal_recording_warned: AtomicBool,
    /// Serializes the record-start critical section — C# is
    /// single-UI-thread so `is_recording()`-check-then-store could
    /// never race; two concurrent hotkey-thread calls here could both
    /// pass the check and start two sessions. Held from BEFORE the
    /// `is_recording` check through `begin_recording`'s store, released
    /// on every exit (RAII guard).
    record_lifecycle: Mutex<()>,
    /// Depth counter for record-start critical sections — `true`-equivalent
    /// while >0. Covers the `is_recording()` check-then-store window that
    /// `start_playback` (which does NOT hold `record_lifecycle`) could
    /// otherwise slip a playback start into between `recorder.start()`
    /// and the `recorder` slot store. A counter (not a bool) because
    /// `record_start_pub` -> `begin_recording_locked` nests two
    /// `with_record_starting` scopes and concurrent hotkey-thread calls
    /// can overlap before the lifecycle mutex serializes them.
    record_starting: AtomicU64,
    /// Depth counter for playback-start critical sections
    /// (`start_playback` and the strip Play-again restart) — the
    /// playback twin of `record_starting`. An OS close of the
    /// playback strip landing inside one must keep the strip
    /// shown: stopping then is unreliable (the engine slot /
    /// dismissed flag are reset mid-start and `engine.start()`
    /// still runs), and hiding would strand the newborn run with
    /// no stop/pause control (the shell tick's shown-latch never
    /// re-shows the strip).
    playback_starting: AtomicU64,
    /// Replace-mode overwrite confirmation in flight: mode, anchor
    /// index, and the arming generation of the press that raised it
    /// (`None` when raised inline by the menu/toolbar path). The
    /// generation lets the queued prompt's service tell its own
    /// pending confirm from a fresher press's, so dropping a stale
    /// request never clears the fresh one.
    pending_record_confirm: Mutex<Option<(RecordMergeMode, Option<usize>, Option<u64>)>>,
    record_mode: Mutex<RecordMergeMode>,
    /// `_pendingRecordAt` — first selected command index for InsertAtCursor.
    pending_record_at: Mutex<Option<usize>>,
    play_mode: Mutex<PlayMode>,
    /// `_playbackStartIndex` — first index of the played slice, used by
    /// `frmPlay_PlaybackFinished` to select the last played command.
    playback_start_index: Mutex<usize>,
    /// `_playsBeforePlayback` — restored on `PlaybackFinished`.
    plays_before_playback: Mutex<Option<i32>>,
    /// `IsVisible` — the main window hides during record/play.
    main_window_visible: AtomicBool,
    /// `WinApi.HideMacroRecorder` — makes the main window transparent +
    /// click-through while a capture picker (SelectorUtils, mouse F3)
    /// is active; `ShowMacroRecorder` restores on dialog close. Kept
    /// separate from `main_window_visible` so record/play state is not
    /// clobbered; `main_window_visible()` ANDs both.
    dialog_hidden_main: AtomicBool,
    /// `AutoCloseAfterPlayback` for `PlayMode::Current` /
    /// `PlayAllThenRecord` / the startup autoplay.
    close_playback_strip: AtomicBool,
    /// `_bAutoPlayAlreadyLaunched` seen by `Replay()` — arms
    /// `AutoCloseAfterPlayback` for the first playback only; consumed in
    /// `finish_playback`.
    autoplay_playback_armed: AtomicBool,
    /// `Environment.GetCommandLineArgs().Length > 1` — true when ANY
    /// command-line argument was passed (`/sched`, `/c`, `/a`, a file).
    /// Combined with the live `Settings.AutoCloseShellOpen` read in
    /// `finish_playback` (`StopPlayback` evaluates both at stop time).
    launched_with_args: AtomicBool,
    /// The strip's Close button was clicked — the specified `FormClosed` disposes
    /// the form, so it must stay hidden even though the `Finished` event
    /// re-asserts `PlaybackStripState::visible`. Reset by `start_playback`.
    playback_strip_dismissed: AtomicBool,
    /// `Finished` arrived while the strip stays open in "Stopped." — the
    /// `frmPlay_PlaybackFinished` tail (main hotkeys, plays restore,
    /// window re-show) is deferred to `FormClosed`, i.e. the strip's
    /// Close button. Cleared by `start_playback`/`finish_playback`.
    pending_playback_finish: AtomicBool,
    /// Single-shot latch for the deferred finish tail: set by whichever
    /// of `playback_finished` (immediate path) / `run_pending_playback_finish`
    /// runs `finish_playback` first, so a strip close racing the worker's
    /// `Finished` event can't run the tail twice. Reset by `start_playback`.
    playback_tail_done: AtomicBool,
    /// Finished-session merges in finish order. A queue (not a
    /// single slot) for the same reason as `last_playback_result`:
    /// a second session can finish before the shell tick drains the
    /// first merge, and overwriting it would lose that session's
    /// undo entry. `begin_recording_core` must NOT clear unhandled
    /// merges or their undo entries would be lost.
    last_record_merge: Mutex<Vec<RecordMergeInfo>>,
    /// Finished-run results in latch order. A queue (not a single slot)
    /// because a fast restart can begin before the shell tick drains the
    /// previous finish — C# can't interleave (UI-thread `FormClosing`),
    /// but hotkey callbacks here can. `start_playback` must NOT clear
    /// unhandled results or their finish tails would be lost.
    last_playback_result: Mutex<Vec<PlaybackResult>>,
    /// Bumped on every `start_playback`; the Finished event handler
    /// captures the value so each result carries a unique id.
    playback_generation: AtomicU64,
    /// Generation of the finish currently being processed — latched by
    /// `playback_finished` so the deferred `FormClosed` tail
    /// (`run_pending_playback_finish`) reports the same id.
    playback_result_generation: AtomicU64,
    /// Last hotkey-registration failure (`RegisterHotkeyWarn`).
    hotkey_warning: Mutex<Option<String>>,
    /// `Hotkey.Registered` flags — one entry per armed action. A
    /// second `RegisterHotKeys` pass skips armed hotkeys, and a chord
    /// already held (by us or another app) fails `RegisterHotKey`, so
    /// duplicate chords resolve first-wins like the specified behaviour.
    /// Entries carry their arming generation: a press queued in
    /// the backend before teardown (session stop, modal suspend,
    /// playback start) can dispatch after the same action was
    /// re-armed with a different meaning (RecordKey: main RECORD
    /// vs recording pause-toggle) — `dispatch_hotkey` drops a
    /// generation that is no longer the armed entry.
    armed_hotkeys: Mutex<Vec<(HotkeyAction, i32, HotkeyModifiers, u64)>>,
    hotkey_gen: AtomicU64,
    /// Bumped by every teardown (`clear_armed_hotkeys` /
    /// `take_armed_hotkey`). A registration pass captures it up front;
    /// a grab still in flight when a teardown lands (modal
    /// suspend, shutdown, session hand-off) must roll back
    /// instead of committing an armed entry the teardown's
    /// unregister already passed — that entry would either arm
    /// behind the modal or, when the unregister removed the
    /// grab first, strand the action as armed-but-dead so the
    /// next resume skips re-registering it.
    hotkey_epoch: AtomicU64,
    /// Serializes a registration's commit (armed-entry push /
    /// rollback unregister) against a teardown's epoch bump +
    /// unregister, so the two cannot interleave into either
    /// outcome above. Held only for bookkeeping and the
    /// rollback/teardown unregisters, never across the grab
    /// itself, which can block on a backend round-trip.
    hotkey_commit: Mutex<()>,
    /// Latched by `shutdown`: no registration pass (including a
    /// rollback retry) may arm a chord after it.
    hotkeys_shutdown: AtomicBool,
    /// Effective-chord conflicts already diagnosed, keyed by
    /// (winner, loser, effective vk, effective mods): re-arm cycles
    /// (dialog close, settings apply, finish tails) must not repeat
    /// the same modal warning, while a different pairing or chord
    /// is a different subject and warns on its own.
    hotkey_conflicts_warned:
        Mutex<std::collections::HashSet<(HotkeyAction, HotkeyAction, i32, i32)>>,
    /// Modal-dialog suspend DEPTH for the main hotkeys — C#
    /// `UnregisterHotKeys()`/`RegisterHotKeys()` pairs around
    /// `SettingsForm.ShowDialog` and `OpenSelectedItemForEditing`.
    /// A counter (not a bool) so NESTED suspends — e.g. an edit dialog
    /// opened while SettingsForm is up — only re-arm when the LAST
    /// modal closes. [`Inner::register_main_hotkeys`] refuses while
    /// depth > 0, so the unconditional re-arms on the
    /// playback/recording finish paths can't resurrect the chords
    /// mid-dialog (the specified owner is disabled for the whole `ShowDialog`).
    /// The depth is mirrored into the playback engine, whose
    /// abort/pause re-arms refuse while it is up for the same
    /// reason.
    main_hotkey_suspend: AtomicU64,
    /// Invoked after every state mutation — the Slint glue hooks this to a
    /// timer/`invoke_from_event_loop` refresh. Replaces `Dispatcher.Post`.
    state_listener: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl Inner {
    fn weak(&self) -> Weak<Inner> {
        lock(&self.me).clone()
    }

    fn notify(&self) {
        let listener = lock(&self.state_listener).clone();
        if let Some(f) = listener {
            // `notify` can run on worker/hotkey/tap threads — a listener
            // panic must not cross those boundaries. Currently test-only
            // (`set_state_listener` has no production caller), but keep
            // the boundary safe if one is ever wired up.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f()));
        }
    }

    fn set_status(&self, text: impl Into<String>) {
        *lock(&self.status) = text.into();
        self.notify();
    }

    fn engine(&self) -> Option<Arc<PlaybackEngine>> {
        lock(&self.engine).clone()
    }

    fn is_recording(&self) -> bool {
        lock(&self.recorder).is_some()
    }

    /// `true` while any record-start critical section is between its
    /// entry and return — the `is_recording()` check-then-store window
    /// that `start_playback` (no `record_lifecycle`) could otherwise
    /// slip into. Depth-counted; cleared on every exit, including panic.
    fn record_start_in_progress(&self) -> bool {
        self.record_starting.load(Ordering::SeqCst) > 0
    }

    /// `true` while a playback run owns the input-injection / chord
    /// slots — either the engine is live (running, or stopped but its
    /// worker is still inside `finish()`) or a finished run left the
    /// strip open with the playback abort/pause chords re-armed for
    /// strip restart (`pending_playback_finish`). C# never arms the
    /// record hotkeys in either state (`Replay` unregisters ALL mains
    /// and the stopped strip keeps `_hkAbort`/`_hkPause` until
    /// FormClosed), so a record start there is unreachable — and
    /// harmful here: recording would capture injected input, and the
    /// deferred `finish_playback` -> `clear_armed_hotkeys` would drop
    /// the live recording session's chords.
    fn playback_blocks_recording(&self) -> bool {
        self.engine()
            .is_some_and(|e| !e.is_stopped() || e.worker_alive())
            || self.pending_playback_finish.load(Ordering::SeqCst)
    }

    /// Record-start vetoed by live playback (UI-8): surface it instead
    /// of failing silently. C# cannot reach this state (`Replay`
    /// unregisters all main hotkeys), so there is no reference text — but
    /// this implementation CAN reach it (queued `UiRequest`s, a stale overwrite
    /// confirmation, menu clicks while the stopped strip is open), and
    /// a silent no-op there reads as a broken RECORD button. Same
    /// status + titled-dialog pairing as the tap-failure path in
    /// `begin_recording_core` (`status` alone has no production
    /// consumer).
    fn record_vetoed_by_playback(&self) -> RecordStartOutcome {
        let text = "Cannot start recording while playback is in progress.".to_string();
        self.set_status(text.clone());
        lock(&self.ui_requests).push(UiRequest::ShowMessageTitled {
            text,
            title: "Macro Recorder".to_string(),
        });
        self.notify();
        RecordStartOutcome::Failed
    }

    /// Run `f` inside a `record_starting` scope; the depth is dropped
    /// on every exit and a panic is resumed after the drop so it can't
    /// wedge playback starts forever. Scopes nest safely (counter).
    fn with_record_starting<R>(&self, f: impl FnOnce() -> R) -> R {
        self.record_starting.fetch_add(1, Ordering::SeqCst);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
        self.record_starting.fetch_sub(1, Ordering::SeqCst);
        match result {
            Ok(r) => r,
            Err(payload) => std::panic::resume_unwind(payload),
        }
    }

    /// `true` while a playback start (fresh `start_playback` or a
    /// strip Play-again restart) is between entry and return.
    fn playback_start_in_progress(&self) -> bool {
        self.playback_starting.load(Ordering::SeqCst) > 0
    }

    /// Run `f` inside a `playback_starting` scope; the depth is
    /// dropped on every exit and a panic is resumed after the drop
    /// so it can't wedge strip closes forever. Scopes nest safely
    /// (counter).
    fn with_playback_starting<R>(&self, f: impl FnOnce() -> R) -> R {
        self.playback_starting.fetch_add(1, Ordering::SeqCst);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
        self.playback_starting.fetch_sub(1, Ordering::SeqCst);
        match result {
            Ok(r) => r,
            Err(payload) => std::panic::resume_unwind(payload),
        }
    }

    /// Run `f`; on panic restore `main_window_visible` before resuming
    /// the unwind — a fault inside a finish tail (hotkey re-arm, merge
    /// bookkeeping, status) must not strand the flag `false`, which
    /// would leave `transport_live` stuck and the main window hidden
    /// after the session is already gone.
    fn with_main_window_recovery(&self, f: impl FnOnce()) {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
        if result.is_err() {
            self.main_window_visible.store(true, Ordering::SeqCst);
        }
        if let Err(payload) = result {
            std::panic::resume_unwind(payload);
        }
    }

    fn settings(&self) -> Settings {
        lock(&self.settings).clone()
    }

    fn with_collection<R>(&self, f: impl FnOnce(&MacroCommandsCollection) -> R) -> R {
        f(&lock(&self.collection))
    }

    fn with_collection_mut<R>(&self, f: impl FnOnce(&mut MacroCommandsCollection) -> R) -> R {
        f(&mut lock(&self.collection))
    }

    // ---------- hotkey registration ----------

    /// Port of `RegisterHotkey`/`RegisterHotkeyWarn`: register without
    /// unregistering first; a failed `try_register_hotkey` is recorded
    /// in `hotkey_warning` (the specified shows a message box).
    fn register_hotkey(
        &self,
        vk: i32,
        mods: HotkeyModifiers,
        name: &str,
        action: HotkeyAction,
        epoch: u64,
    ) {
        self.register_hotkey_inner(vk, mods, name, action, true, epoch);
    }

    /// `warn_on_fail` mirrors `MainForm.RegisterHotKeys` (warns for
    /// PLAY/RECORD/STEP) vs `RecordForm_Load` (silent `_hkAbort`/`_hkPause`).
    /// `epoch` is the registration pass's `hotkey_epoch` snapshot:
    /// a teardown landing mid-pass (or mid-grab) supersedes the
    /// whole pass, not just the chord in flight.
    fn register_hotkey_inner(
        &self,
        vk: i32,
        mods: HotkeyModifiers,
        name: &str,
        action: HotkeyAction,
        warn_on_fail: bool,
        epoch: u64,
    ) {
        if epoch != self.hotkey_epoch.load(Ordering::SeqCst)
            || self.hotkeys_shutdown.load(Ordering::SeqCst)
            || self.main_hotkeys_suspended()
        {
            return;
        }
        // `MainForm.RegisterHotKeys` skips `KeyCode == 0` outright —
        // an empty hotkey is "not bound", not a registration failure. A
        // negative VK is NOT skipped: it reaches `RegisterHotKey`, fails,
        // and warns like any other unregistrable chord. LWin/RWin
        // (91/92) skip like the unbind: they are chord modifiers the
        // capture control renders as "None" and the load/store
        // sanitize drops to unbound, so an in-memory settings
        // snapshot carrying one (pushed without that sanitize) must
        // not arm the Win key itself.
        if vk == 0 || matches!(vk, 91 | 92) {
            return;
        }
        // `if (!_hkX.Registered ...)`: an already-armed hotkey is
        // never re-registered (callers `UnregisterHotKeys` first when
        // settings change).
        if lock(&self.armed_hotkeys)
            .iter()
            .any(|(a, _, _, _)| *a == action)
        {
            return;
        }
        // Effective-chord duplicate against an already-armed action
        // (hand-edited settings: alias VK spellings and stray
        // modifier bits included). Decide here instead of relying
        // on the OS grab failing — some backends accept both
        // spellings and a press would dispatch unpredictably, the
        // others fail with a misleading "taken by another app" (or
        // silently, for the recording chords). First registration
        // wins deterministically; the loser is not attempted and
        // the user gets one diagnostic per conflict subject naming
        // both actions, even on the silent recording paths.
        let winner = lock(&self.armed_hotkeys)
            .iter()
            .find(|(_, avk, amods, _)| hotkey_chords_collide(*avk, *amods, vk, mods))
            .map(|(a, _, _, _)| *a);
        if let Some(winner) = winner {
            let (eff_vk, eff_mods) = effective_hotkey_chord(vk, mods);
            if lock(&self.hotkey_conflicts_warned).insert((winner, action, eff_vk, eff_mods.0)) {
                let warning = format!(
                    "Warning: the {name} hotkey is the same chord as the {} \
                     hotkey, so {name} was not registered — pressing it \
                     triggers {} only. Please assign a different key in \
                     'Settings'.",
                    winner.label(),
                    winner.label()
                );
                *lock(&self.hotkey_warning) = Some(warning.clone());
                lock(&self.ui_requests).push(UiRequest::ShowMessageTitled {
                    text: warning,
                    title: String::new(),
                });
            }
            self.notify();
            return;
        }
        // No unregister-first: `GetCanRegister` probes `Register()`
        // then `Unregister()`s; a chord already held makes Win32
        // `RegisterHotKey` fail -> warning + skip (first-wins on
        // duplicate chords).
        let weak = self.weak();
        let gen = self.hotkey_gen.fetch_add(1, Ordering::SeqCst) + 1;
        let ok = self.host.try_register_hotkey(
            vk,
            mods,
            Box::new(move || {
                if let Some(inner) = weak.upgrade() {
                    inner.dispatch_hotkey(action, gen);
                }
            }),
        );
        if !ok {
            // A grab overtaken by a teardown, or beaten by a
            // concurrent pass that armed this action first, is
            // not a user-facing failure: the superseding state
            // (modal suspend, shutdown, the winning arming)
            // governs, and warning here would blame another app
            // for our own chord.
            if epoch != self.hotkey_epoch.load(Ordering::SeqCst)
                || lock(&self.armed_hotkeys)
                    .iter()
                    .any(|(a, _, _, _)| *a == action)
            {
                return;
            }
            // C# the specification warns only for the three main
            // hotkeys (PLAY/RECORD/STEP PLAYBACK); recording/playback
            // hotkey failures are silent.
            if warn_on_fail
                && matches!(
                    action,
                    HotkeyAction::PlayAll | HotkeyAction::RecordToggle | HotkeyAction::StepPlayback
                )
            {
                let warning = format!(
                    "Warning: Failed to register {name} hotkey. Might be taken by another app.\nPlease consider assigning a different key in 'Settings'."
                );
                *lock(&self.hotkey_warning) = Some(warning.clone());
                // `MessageBox.Show(text)` single-arg -> empty caption,
                // no icon (rfd has no icon-less level; Info is closest).
                // Dedupe against the still-undrained queue: one dialog
                // close re-arms twice in a single synchronous burst
                // (resume + post-dialog sync_settings cycle), which
                // queued two identical modal boxes back to back where
                // the specified RegisterHotKeys warns once. A later
                // burst (queue drained by the shell tick) warns again.
                let mut requests = lock(&self.ui_requests);
                if !requests.iter().any(|r| {
                    matches!(r, UiRequest::ShowMessageTitled { text, title }
                        if *text == warning && title.is_empty())
                }) {
                    requests.push(UiRequest::ShowMessageTitled {
                        text: warning,
                        title: String::new(),
                    });
                }
            }
            self.notify();
        } else {
            // Commit under `hotkey_commit`, serialized against
            // teardown: if a teardown overtook the grab, its
            // unregister already ran, so committing would arm
            // behind it (or strand an armed-but-dead entry when
            // the unregister removed this grab). Roll the grab
            // back instead — unless a superseding pass already
            // armed this action, in which case the live OS
            // registration is theirs and must not be dropped —
            // then re-arm whichever owner is current, healing a
            // superseding pass whose own grab failed against
            // this one while it squatted the chord.
            let rolled_back = {
                let _commit = lock(&self.hotkey_commit);
                let mut armed = lock(&self.armed_hotkeys);
                if armed.iter().any(|(a, _, _, _)| *a == action) {
                    false
                } else if epoch != self.hotkey_epoch.load(Ordering::SeqCst)
                    || self.hotkeys_shutdown.load(Ordering::SeqCst)
                {
                    drop(armed);
                    self.host.unregister_hotkey(vk, mods);
                    true
                } else {
                    armed.push((action, vk, mods, gen));
                    false
                }
            };
            if rolled_back {
                self.rearm_current_hotkey_owner();
            }
        }
    }

    /// After an overtaken grab rolled back, arm the chords of
    /// whoever owns the slots now — the superseding pass may
    /// have failed against the rolled-back grab while it
    /// squatted the chord, leaving that owner silently dead.
    /// Every arm here is idempotent (armed actions/chords skip),
    /// so this is a no-op when the superseding pass succeeded.
    fn rearm_current_hotkey_owner(&self) {
        if self.hotkeys_shutdown.load(Ordering::SeqCst) || self.main_hotkeys_suspended() {
            return;
        }
        if self.is_recording() {
            self.register_recording_hotkeys();
        } else if self.playback_blocks_recording()
            && !self.playback_tail_done.load(Ordering::SeqCst)
        {
            if let Some(engine) = self.engine() {
                if !engine.waiting_for_user() {
                    engine.register_playback_hotkeys();
                }
            }
        } else {
            self.register_main_hotkeys();
        }
    }

    /// `UnregisterHotKeys()` + clearing the `Registered` flags — every
    /// site that drops ALL OS hotkeys must also reset `armed_hotkeys`
    /// or the next `RegisterHotKeys` would skip re-arming.
    fn clear_armed_hotkeys(&self) {
        // Engine chords first: unregistering them invalidates their
        // arming generations, so a pause/abort press queued in the
        // backend cannot dispatch in the window before the
        // host-wide clear and restart/stop a torn-down session.
        // (The host-wide clear would drop the OS chords anyway, but
        // the engine slots must clear too, or a later re-arm sees
        // `current == desired` and skips re-registering a chord
        // that no longer exists.)
        // Epoch bump + unregisters under `hotkey_commit`: a grab
        // committing concurrently either lands first (and is
        // unregistered here) or observes the new epoch and
        // rolls itself back.
        let _commit = lock(&self.hotkey_commit);
        self.hotkey_epoch.fetch_add(1, Ordering::SeqCst);
        lock(&self.armed_hotkeys).clear();
        if let Some(engine) = lock(&self.engine).as_ref() {
            engine.unregister_playback_hotkeys();
        }
        self.host.unregister_hotkeys();
    }

    /// Drop the armed entry for `action`, returning the chord that
    /// was actually registered for it — mirrors unregistering one
    /// `Hotkey` object. Teardown must key on the armed entry, not
    /// the current settings chord: a settings snapshot pushed
    /// mid-session (`set_settings` swaps it without cycling the
    /// live session's chords) makes the settings chord a chord
    /// that was never armed, so unregistering by settings left
    /// the old chord registered and tracked as armed forever —
    /// the re-arm then skipped that action and the new chord
    /// never fired, while the stray unregister could drop a
    /// foreign registration of the new chord.
    fn take_armed_hotkey(&self, action: HotkeyAction) -> Option<(i32, HotkeyModifiers)> {
        let _commit = lock(&self.hotkey_commit);
        self.hotkey_epoch.fetch_add(1, Ordering::SeqCst);
        let mut armed = lock(&self.armed_hotkeys);
        let pos = armed.iter().position(|(a, _, _, _)| *a == action)?;
        let (_, vk, mods, _) = armed.remove(pos);
        Some((vk, mods))
    }

    /// The chord currently armed for `action`, without dropping
    /// it — for paths that must identify the chord that fired
    /// while it stays registered (the record pause trim: the
    /// chord must survive to resume). Like teardown, this keys
    /// on the armed entry, not the current settings chord: a
    /// settings snapshot pushed mid-session names a chord that
    /// was never armed, while the armed chord is the one whose
    /// keystrokes were recorded.
    fn armed_hotkey(&self, action: HotkeyAction) -> Option<(i32, HotkeyModifiers)> {
        lock(&self.armed_hotkeys)
            .iter()
            .find(|(a, _, _, _)| *a == action)
            .map(|(_, vk, mods, _)| (*vk, *mods))
    }

    /// Whether `gen` is still the armed generation of `action`.
    /// Checked at dispatch AND again inside each action's own
    /// critical section (record lifecycle / play entry): a press
    /// that passed the dispatch check can still be overtaken by
    /// teardown before it acts, and the second check is what
    /// drops it then instead of starting/aborting a successor.
    fn hotkey_dispatch_live(&self, action: HotkeyAction, gen: u64) -> bool {
        lock(&self.armed_hotkeys)
            .iter()
            .any(|(a, _, _, g)| *a == action && *g == gen)
    }

    fn dispatch_hotkey(&self, action: HotkeyAction, gen: u64) {
        // A press queued before this arming was torn down (and the
        // action possibly re-armed for another session/meaning)
        // must not act now: e.g. a recording pause-toggle press
        // dispatching after stop would start a new recording, a
        // PLAY press after a modal suspend would play behind the
        // dialog, an abort-recording press could abort a successor
        // session.
        if !self.hotkey_dispatch_live(action, gen) {
            return;
        }
        // AL17 (DOC-17): the recording chords arm BEFORE the platform
        // input tap installs — macOS tap setup takes ~5 s, and the
        // hotkey tap must stay OLDER than the recorder tap so the trim
        // sees the triggering key events. A chord pressed in that
        // window must be ignored, not queued against the newborn
        // session: an abort would merge 0 commands over a cleared
        // Replace doc, and a RECORD press would pause-toggle a session
        // that hasn't recorded anything yet. C# registers the chords
        // only after the hooks install, so a press in the window is
        // never seen there either. `record_starting` covers the whole
        // start critical section (tap install included); `play_hotkey`
        // already guards the same window, and StepPlayback can't fire
        // here — the main hotkeys are unregistered before the
        // recording chords arm.
        if self.record_start_in_progress()
            && matches!(
                action,
                HotkeyAction::AbortRecording | HotkeyAction::RecordToggle
            )
        {
            return;
        }
        match action {
            HotkeyAction::PlayAll => self.play_hotkey(gen),
            HotkeyAction::RecordToggle => self.record_hotkey(gen),
            // `_hkStepByStepPlay_Pressed` -> `ReplayCurrent()` plays
            // `listCommands.SelectedItems[0]` — the selection lives in
            // AppState, so route through the UI request queue.
            HotkeyAction::StepPlayback => {
                lock(&self.ui_requests).push(UiRequest::StepPlayback { gen });
                self.notify();
            }
            HotkeyAction::AbortRecording => {
                self.finish_recording_abort_pub(Some(gen));
            }
        }
    }

    /// `RegisterMainHotkeys` — PLAY / RECORD / STEP PLAYBACK.
    fn register_main_hotkeys(&self) {
        // A modal suspend (SettingsForm / edit dialog) owns the chord
        // slots until its LAST `resume_main_hotkeys` — the playback and
        // recording finish paths call this unconditionally and must not
        // re-arm early while a `ShowDialog` still holds the owner.
        // A live recording owns the slots too (stop/pause chords): the
        // mains must never arm over it, whatever path asks — the
        // finish tail calls this only after the recorder is taken.
        if self.main_hotkeys_suspended() || self.is_recording() {
            return;
        }
        let s = self.settings();
        // One epoch for the whole pass: a teardown landing
        // between chords supersedes the remaining ones too.
        let epoch = self.hotkey_epoch.load(Ordering::SeqCst);
        self.register_hotkey(
            s.pause_play_key,
            s.pause_play_key_mod,
            "PLAY",
            HotkeyAction::PlayAll,
            epoch,
        );
        self.register_hotkey(
            s.record_key,
            s.record_key_mod,
            "RECORD",
            HotkeyAction::RecordToggle,
            epoch,
        );
        self.register_hotkey(
            s.step_by_step_play_key,
            s.step_by_step_play_key_mod,
            "STEP PLAYBACK",
            HotkeyAction::StepPlayback,
            epoch,
        );
    }

    /// `UnregisterHotKeys()` for a modal suspend — depth-counted so
    /// nested dialogs each need their own [`Inner::resume_main_hotkeys`]
    /// before any chord comes back. The depth is mirrored into the
    /// playback engine BEFORE `clear_armed_hotkeys` drops every OS
    /// chord: while it is up the engine refuses every playback
    /// re-arm (WAIT FOR USER resume tail, playback start,
    /// stopped-strip restore), so the abort/pause chords cannot
    /// resurrect under the dialog the way the mains already could
    /// not. The recording stop/pause pair refuses the same way
    /// ([`Inner::register_recording_hotkeys`]); whichever owner is
    /// live at the last resume — recording, playback, or idle —
    /// gets its own chords back, never another owner's.
    fn suspend_main_hotkeys(&self) {
        self.main_hotkey_suspend.fetch_add(1, Ordering::SeqCst);
        if let Some(engine) = self.engine() {
            engine.suspend_playback_hotkeys();
        }
        self.clear_armed_hotkeys();
    }

    /// `RegisterHotKeys()` counterpart — decrements the suspend depth
    /// and re-arms only when the LAST suspend resolves. Returns
    /// `true` when a suspend was outstanding (safe no-op on paths
    /// that never suspended, e.g. insert dialogs).
    fn resume_main_hotkeys(&self) -> bool {
        let prev =
            match self
                .main_hotkey_suspend
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |depth| {
                    depth.checked_sub(1)
                }) {
                Ok(prev) => prev,
                Err(_) => return false,
            };
        // Mirror the decrement into the engine on EVERY resume so
        // its depth tracks this one exactly (a playback started
        // under nested modals seeds the full depth — see
        // `start_playback_inner`).
        let engine = self.engine();
        if let Some(engine) = &engine {
            engine.resume_playback_hotkeys_suspend();
        }
        if prev == 1 {
            if self.is_recording() {
                // A live recording owns the chord slots: the modal
                // held its stop/pause chords down (or the session
                // started under the modal and never armed them), so
                // this resume owes those back — arming the mains
                // instead would leave the stop chord dead for the
                // rest of the session with PLAY / STEP live over the
                // recording strip. The finish tail re-arms the mains
                // when the session ends.
                self.register_recording_hotkeys();
            } else if self.playback_blocks_recording()
                && !self.playback_tail_done.load(Ordering::SeqCst)
            {
                // Playback owns the chord slots (live run, or the
                // stopped strip's restart chords): the mains stay
                // down — arming PLAY here would squat the pause
                // chord's slot and leave pause dead — and the
                // playback chords the modal held down come back
                // instead. The finish tail re-arms the mains when
                // the strip closes. A live WAIT FOR USER owns the
                // slots instead: the engine resume above re-armed
                // the wait's own chords, and the playback pair
                // stays down until the wait tail restores it.
                if let Some(engine) = &engine {
                    if !engine.waiting_for_user() {
                        engine.register_playback_hotkeys();
                    }
                }
            } else {
                // No live playback ownership — including a finish
                // tail that already ran under the modal (strip
                // closed while suspended), whose own main re-arm
                // the suspend refused: this resume owes the mains.
                self.register_main_hotkeys();
            }
        }
        true
    }

    /// Startup-gate force reset — `MainForm_Load` arms the mains once
    /// the trial/welcome gate resolves; no live dialog can hold a
    /// suspend at that point, so any stale depth is dropped.
    fn reset_main_hotkey_suspend(&self) {
        self.main_hotkey_suspend.store(0, Ordering::SeqCst);
        if let Some(engine) = self.engine() {
            while engine.playback_hotkeys_suspended() {
                engine.resume_playback_hotkeys_suspend();
            }
        }
        // Unreachable at the startup gate, but keep the slot-owner
        // rule total: a live session gets its recording chords back,
        // never the mains over it.
        if self.is_recording() {
            self.register_recording_hotkeys();
        } else {
            self.register_main_hotkeys();
        }
    }

    /// `true` while a modal suspend holds the main hotkeys down.
    fn main_hotkeys_suspended(&self) -> bool {
        self.main_hotkey_suspend.load(Ordering::SeqCst) > 0
    }

    /// The recording session's chord pair: AbortRecKey (stop) first,
    /// then RecordKey re-armed as the pause/resume hotkey — the
    /// specified `RecordForm_Load` order, so a chord collision keeps
    /// the STOP hotkey and drops pause, never the inverse. The pause
    /// arm is silent (a lost chord race drops pause, never warns).
    ///
    /// Refuses while a modal suspend is up, mirroring
    /// [`Inner::register_main_hotkeys`] and the playback engine's
    /// suspend: a session started under a dialog must not arm
    /// stop/pause behind it (a press there would stop/pause from
    /// behind the modal and steal the chord it is capturing). The
    /// last modal resume arms the pair for the still-live session.
    fn register_recording_hotkeys(&self) {
        if self.main_hotkeys_suspended() {
            return;
        }
        let s = self.settings();
        let epoch = self.hotkey_epoch.load(Ordering::SeqCst);
        self.register_hotkey(
            s.abort_rec_key,
            s.abort_rec_key_mod,
            "STOP RECORDING",
            HotkeyAction::AbortRecording,
            epoch,
        );
        self.register_hotkey_inner(
            s.record_key,
            s.record_key_mod,
            "RECORD",
            HotkeyAction::RecordToggle,
            false,
            epoch,
        );
    }

    /// `UnregisterRecordingHotkeys` — drop the session's armed
    /// stop/pause pair by action (see `take_armed_hotkey` for why
    /// the current settings chords must not key this). Disarm
    /// first: a queued dispatch must observe the stale generation
    /// before the OS unregister runs. A chord that never armed
    /// (conflict loser, failed grab, modal suspend) unregisters
    /// nothing.
    fn unregister_recording_hotkeys(&self) {
        for action in [HotkeyAction::AbortRecording, HotkeyAction::RecordToggle] {
            if let Some((vk, mods)) = self.take_armed_hotkey(action) {
                self.host.unregister_hotkey(vk, mods);
            }
        }
    }

    /// PLAY hotkey callback: `!_recording && _commands.Count > 0 &&
    /// (_engine == null || _engine.IsStopped)` -> play all.
    fn play_hotkey(&self, gen: u64) {
        if self.is_recording() || self.record_start_in_progress() {
            return;
        }
        let engine_stopped = self.engine().map(|e| e.is_stopped()).unwrap_or(true);
        if !engine_stopped {
            return;
        }
        if self.with_collection(|c| c.is_empty()) {
            return;
        }
        // Re-validate at the act: a modal suspend / playback start
        // that tore this arming down after the dispatch check
        // must not be overtaken by the start below.
        if !self.hotkey_dispatch_live(HotkeyAction::PlayAll, gen) {
            return;
        }
        self.play_all_pub();
    }

    /// RECORD hotkey callback (`OnRecordHotkey`): toggles record
    /// start/pause-resume.
    fn record_hotkey(&self, gen: u64) {
        if self.is_recording() {
            self.record_pause_toggle_hotkey_pub(Some(gen));
        } else {
            self.record_start_replace_pub(Some(gen));
        }
    }

    // ---------- shared helpers ----------

    /// Take the recorder out, run `f` on it — keeps the
    /// `Mutex<Option<Recorder>>` pattern in one place.
    fn with_recorder<R>(&self, f: impl FnOnce(&mut Recorder) -> R) -> Option<R> {
        let mut slot = lock(&self.recorder);
        slot.as_mut().map(f)
    }

    /// Trim the abort chord that fired — identified, so a
    /// genuine key queued after its press is not eaten in its
    /// place. `armed` is the chord actually registered for the
    /// session (captured at teardown): a mid-session settings
    /// push can move `abort_rec_key` while the old chord stays
    /// the one that fires, and trimming by the new settings
    /// chord would leave the trigger event in the macro. Falls
    /// back to the settings chord when nothing was armed (the
    /// abort path reached without a registration).
    fn trim_last_key_event(&self, armed: Option<(i32, HotkeyModifiers)>) {
        let settings = self.settings();
        let (key, modifiers) =
            armed.unwrap_or((settings.abort_rec_key, settings.abort_rec_key_mod));
        let trigger = TriggerChord { key, modifiers };
        let _ =
            self.with_recorder(|rec| rec.trim_last_key_event_for_trigger(&settings, Some(trigger)));
    }

    /// Trim the Alt+F4 chord that closed the record strip (see
    /// `StopTrim::WindowClose`). The close request fires on the F4
    /// press, so the chord's signature in the recorded list is an
    /// F4 `KeyDown` as the tail key event, still unmatched — the
    /// releases are gated by the stop itself. Anything else (a
    /// balanced Alt+F4 tap, another key last) means the close came
    /// from elsewhere and the tail is genuine content.
    fn trim_window_close_chord(&self) {
        const VK_F4: i32 = 0x73;
        let tail_is_f4_press = lock(&self.recorder)
            .as_ref()
            .map(|rec| {
                rec.commands()
                    .iter()
                    .rev()
                    .find_map(|cmd| {
                        cmd.lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .keyboard_key_info()
                    })
                    .is_some_and(|(vk, event)| vk == VK_F4 && event == KeyboardEventType::KeyDown)
            })
            .unwrap_or(false);
        if !tail_is_f4_press {
            return;
        }
        let settings = self.settings();
        let trigger = TriggerChord {
            key: VK_F4,
            modifiers: HotkeyModifiers::ALT,
        };
        let _ = self
            .with_recorder(|rec| rec.trim_last_key_event_for_trigger(&settings, Some(trigger)));
    }

    fn trim_last_mouse_clicks(&self) {
        let settings = self.settings();
        let host = self.host.clone();
        let _ = self.with_recorder(|rec| rec.trim_last_mouse_clicks(&*host, &settings));
    }

    // ---------- recorded-event feeds (RecorderApp + platform tap) ----------

    /// `Recorder::on_key_event` with the live settings/host snapshot.
    /// Called by [`RecorderApp::record_key_event`] and the platform taps.
    pub(crate) fn record_key_event(&self, vk: i32, event: KeyboardEventType) {
        let settings = self.settings();
        let host = self.host.clone();
        let _ = self.with_recorder(|rec| rec.on_key_event(vk, event, &*host, &settings));
    }

    /// macOS tap feed — `Recorder::on_key_event_macos` (the specified
    /// `MacInputRecorder` keyup-skip clears `_justResumed`).
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    fn record_key_event_macos(&self, vk: i32, event: KeyboardEventType) {
        let settings = self.settings();
        let host = self.host.clone();
        let _ = self.with_recorder(|rec| rec.on_key_event_macos(vk, event, &*host, &settings));
    }

    /// `Recorder::on_mouse_move` — see [`Self::record_key_event`].
    pub(crate) fn record_mouse_move(&self, x: i32, y: i32) {
        let settings = self.settings();
        let host = self.host.clone();
        let _ = self.with_recorder(|rec| rec.on_mouse_move(x, y, &*host, &settings));
    }

    /// `Recorder::on_mouse_button` — see [`Self::record_key_event`].
    pub(crate) fn record_mouse_button(&self, x: i32, y: i32, code: MouseEventCodes) {
        let settings = self.settings();
        let host = self.host.clone();
        let _ = self.with_recorder(|rec| rec.on_mouse_button(x, y, code, &*host, &settings));
    }

    /// `Recorder::on_mouse_wheel` — see [`Self::record_key_event`].
    pub(crate) fn record_mouse_wheel(&self, x: i32, y: i32, scroll: WheelScroll) {
        let settings = self.settings();
        let host = self.host.clone();
        let _ = self.with_recorder(|rec| rec.on_mouse_wheel(x, y, scroll, &*host, &settings));
    }

    // ---- hook-channel feeds (Windows LL hooks) ----
    //
    // These route through the `Recorder::on_*_at` variants: `event_ms`
    // is the hook proc's own tick (event time, not drain time) and the
    // event bypasses the dispatch-time `accepts_events` gate — the
    // proc-side `accepting` flag already filtered at enqueue time, so
    // an enqueued event always predates the pause/stop mark (C# hook
    // callbacks record synchronously on the hook thread). Kept
    // callable on every OS so tests can exercise the ordering without
    // real hooks.

    /// `Recorder::on_key_event_at`/`on_sys_key_event_at` — see above.
    #[cfg_attr(not(windows), allow(dead_code))]
    fn record_key_event_hook(
        &self,
        vk: i32,
        event: KeyboardEventType,
        is_sys: bool,
        event_ms: i64,
    ) {
        let settings = self.settings();
        let host = self.host.clone();
        let _ = self.with_recorder(|rec| {
            if is_sys {
                rec.on_sys_key_event_at(vk, event, event_ms, &*host, &settings)
            } else {
                rec.on_key_event_at(vk, event, event_ms, &*host, &settings)
            }
        });
    }

    /// `Recorder::on_mouse_move_at` — see above.
    #[cfg_attr(not(windows), allow(dead_code))]
    fn record_mouse_move_hook(&self, x: i32, y: i32, event_ms: i64) {
        let settings = self.settings();
        let host = self.host.clone();
        let _ = self.with_recorder(|rec| rec.on_mouse_move_at(x, y, event_ms, &*host, &settings));
    }

    /// `Recorder::on_mouse_button_at` — see above.
    #[cfg_attr(not(windows), allow(dead_code))]
    fn record_mouse_button_hook(&self, x: i32, y: i32, code: MouseEventCodes, event_ms: i64) {
        let settings = self.settings();
        let host = self.host.clone();
        let _ = self
            .with_recorder(|rec| rec.on_mouse_button_at(x, y, code, event_ms, &*host, &settings));
    }

    /// `Recorder::on_mouse_wheel_at` — see above.
    #[cfg_attr(not(windows), allow(dead_code))]
    fn record_mouse_wheel_hook(&self, x: i32, y: i32, scroll: WheelScroll, event_ms: i64) {
        let settings = self.settings();
        let host = self.host.clone();
        let _ = self
            .with_recorder(|rec| rec.on_mouse_wheel_at(x, y, scroll, event_ms, &*host, &settings));
    }

    /// macOS tap drain entry point — maps one [`RecordedInputEvent`] onto
    /// the `Recorder::on_*` calls documented in
    /// `backends/macos/recorder.rs`. Runs on the CGEventTap runloop thread.
    #[cfg(target_os = "macos")]
    pub(crate) fn feed_recorded_event(&self, ev: RecordedInputEvent) {
        match ev {
            RecordedInputEvent::Key { vk, down } => {
                // `MacInputRecorder` clears `_justResumed` even on
                // a skipped keyup — only the Windows SysHook path keeps
                // it set, so route through the macOS variant.
                self.record_key_event_macos(
                    vk,
                    if down {
                        KeyboardEventType::KeyDown
                    } else {
                        KeyboardEventType::KeyUp
                    },
                );
            }
            RecordedInputEvent::Modifier { vk, down } => {
                // `OnEvent` case 12 (`flagsChanged`) records
                // modifiers UNCONDITIONALLY — no empty-list/just-resumed
                // keyup skip.
                let settings = self.settings();
                let host = self.host.clone();
                let _ = self
                    .with_recorder(|rec| rec.on_macos_modifier_event(vk, down, &*host, &settings));
            }
            RecordedInputEvent::UnmappedKey { key_up } => {
                // Unmapped macOS keycode — C# clears `_justResumed`
                // before the `vk == 0` early return; no command/delay.
                let settings = self.settings();
                let host = self.host.clone();
                let _ =
                    self.with_recorder(|rec| rec.on_macos_unmapped_key(key_up, &*host, &settings));
            }
            RecordedInputEvent::MouseMove { x, y } => self.record_mouse_move(x, y),
            RecordedInputEvent::MouseButton { button, down, x, y } => {
                self.record_mouse_button(x, y, button.event_code(down))
            }
            RecordedInputEvent::Scroll { delta_y, delta_x } => {
                // Raw scroll lines (3 per notch); the recorder
                // carries sub-notch remainders between events, so
                // a slow trackpad gesture records as whole notches
                // instead of a zero-delta wheel command per step.
                let settings = self.settings();
                let host = self.host.clone();
                let _ = self
                    .with_recorder(|rec| rec.on_macos_scroll(delta_y, delta_x, &*host, &settings));
            }
        }
    }

    /// Linux tap drain entry point — maps one [`LinuxRecordedEvent`]
    /// (XInput2 raw capture) onto the `Recorder::on_*` calls, with
    /// Windows semantics: base-VK key events, coords on mouse/wheel
    /// records, wheel delta already in WHEEL_DELTA units. Runs on
    /// the capture thread.
    #[cfg(target_os = "linux")]
    pub(crate) fn feed_linux_event(&self, ev: LinuxRecordedEvent, event_ms: i64) {
        // Trusted hook-channel feed, like Windows: the capture
        // thread already applied the `accepting` gate at capture
        // time, and the flush/stop drains deliberately deliver
        // events queued before the pause/stop mark closed it.
        // Routing through the direct feed would drop exactly
        // those tail events at dispatch (`paused`/stopped), and
        // the trim that follows would eat an earlier legitimate
        // command instead of the pause/stop trigger.
        // `event_ms` is the capture-side stamp (server time mapped
        // into the tick domain), not dispatch time — a held
        // auto-repeat release or a drain backlog must not shift
        // the recorded DELAYs.
        let now = event_ms;
        match ev {
            LinuxRecordedEvent::Key { vk, down } => self.record_key_event_hook(
                vk,
                if down {
                    KeyboardEventType::KeyDown
                } else {
                    KeyboardEventType::KeyUp
                },
                false,
                now,
            ),
            LinuxRecordedEvent::MouseMove { x, y } => self.record_mouse_move_hook(x, y, now),
            LinuxRecordedEvent::MouseButton { code, x, y } => {
                self.record_mouse_button_hook(x, y, code, now)
            }
            LinuxRecordedEvent::Scroll {
                delta,
                horizontal,
                x,
                y,
            } => self.record_mouse_wheel_hook(
                x,
                y,
                WheelScroll {
                    code: if horizontal {
                        MouseEventCodes::HorizontalWheel
                    } else {
                        MouseEventCodes::Wheel
                    },
                    raw_delta: delta,
                    units_per_notch: 120,
                    use_current_position: false,
                },
                now,
            ),
        }
    }

    /// Platform tap reports ready (Windows LL hooks installed / macOS
    /// `CGEventTap` live) — re-arm the delay clock like
    /// `RecordForm_Load`'s post-`InstallHooks` `_timeHolder` stamp so
    /// hook/tap-install latency isn't absorbed into the first DELAY.
    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    pub(crate) fn note_input_source_ready(&self) {
        let host = self.host.clone();
        let _ = self.with_recorder(|rec| rec.input_source_ready(&*host));
    }

    /// Windows tap drain entry point — the same `RecordedInput` →
    /// `Recorder::on_*` translation as `WinInputRecorder::dispatch_event`,
    /// but feeding this session's `Recorder` instead of the backend's own.
    /// Runs on the hook dispatcher thread. `event_ms` is the hook proc's
    /// own tick — DELAYs measure event-to-event time like the specified
    /// synchronous hook callbacks, not drain time.
    #[cfg(windows)]
    pub(crate) fn feed_windows_input(&self, ev: RecordedInput, event_ms: i64) {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL,
            WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_RBUTTONDOWN, WM_RBUTTONUP,
        };

        match ev {
            RecordedInput::Key { vk, up, sys, .. } => {
                let ty = if up {
                    KeyboardEventType::KeyUp
                } else {
                    KeyboardEventType::KeyDown
                };
                self.record_key_event_hook(vk as i32, ty, sys, event_ms);
            }
            RecordedInput::Mouse {
                msg,
                x,
                y,
                mouse_data,
                ..
            } => match msg {
                WM_MOUSEMOVE => self.record_mouse_move_hook(x, y, event_ms),
                WM_LBUTTONDOWN => {
                    self.record_mouse_button_hook(x, y, MouseEventCodes::LeftButtonDown, event_ms)
                }
                WM_LBUTTONUP => {
                    self.record_mouse_button_hook(x, y, MouseEventCodes::LeftButtonUp, event_ms)
                }
                WM_RBUTTONDOWN => {
                    self.record_mouse_button_hook(x, y, MouseEventCodes::RightButtonDown, event_ms)
                }
                WM_RBUTTONUP => {
                    self.record_mouse_button_hook(x, y, MouseEventCodes::RightButtonUp, event_ms)
                }
                WM_MBUTTONDOWN => {
                    self.record_mouse_button_hook(x, y, MouseEventCodes::MiddleButtonDown, event_ms)
                }
                WM_MBUTTONUP => {
                    self.record_mouse_button_hook(x, y, MouseEventCodes::MiddleButtonUp, event_ms)
                }
                WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
                    // the specification `(int)mouseData / 65536` — whole-DWORD
                    // signed division keeps the low MK_* word, so buttons
                    // pressed during the wheel poll contaminate the delta.
                    // C# records the command even when the delta is zero.
                    let raw = openrecorder_engine::recording::windows_wheel_field_delta(mouse_data);
                    self.record_mouse_wheel_hook(
                        x,
                        y,
                        WheelScroll {
                            code: if msg == WM_MOUSEWHEEL {
                                MouseEventCodes::Wheel
                            } else {
                                MouseEventCodes::HorizontalWheel
                            },
                            raw_delta: raw,
                            units_per_notch: WINDOWS_WHEEL_DELTA,
                            use_current_position: false,
                        },
                        event_ms,
                    );
                }
                // C# records every message verbatim, unknown ids included.
                other => self.record_mouse_button_hook(
                    x,
                    y,
                    MouseEventCodes::Other(other as i32),
                    event_ms,
                ),
            },
        }
    }

    /// Flush the platform input tap so every event accepted before the
    /// recorder's gate closed has been fed — the drain-before-trim half
    /// of the specified synchronous-hook ordering (LL-hook callbacks record on
    /// the hook thread, so the pause/stop hotkey handler already sees
    /// the triggering event as the command-list tail). No-op where the
    /// tap delivers synchronously (macOS CGEventTap) or is absent.
    #[cfg(any(windows, target_os = "linux"))]
    fn drain_input_tap(&self) {
        if let Some(tap) = lock(&self.input_tap).as_ref() {
            tap.flush();
        }
    }

    #[cfg(not(any(windows, target_os = "linux")))]
    fn drain_input_tap(&self) {}

    /// Resume-side drain: drop input queued while paused BEFORE
    /// the gate reopens (Linux capture is async — the resume
    /// click's button-up may still be queued and would otherwise
    /// record as a stray LeftButtonUp). Windows procs drop at
    /// enqueue while paused and macOS delivers synchronously, so
    /// only Linux needs the barrier.
    #[cfg(target_os = "linux")]
    fn drain_input_tap_discard(&self) {
        if let Some(tap) = lock(&self.input_tap).as_ref() {
            tap.flush_discard();
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn drain_input_tap_discard(&self) {}

    fn sync_record_state(&self) {
        let paused = lock(&self.recorder)
            .as_ref()
            .map(|r| r.is_paused())
            .unwrap_or(false);
        lock(&self.record_state).paused = paused;
        self.notify();
    }

    // ---------- record/play entry points (Inner-side, hotkey-safe) ----------
    // The public `RecorderApp` methods delegate here so hotkey callbacks
    // (which only hold `Arc<Inner>`) can reach them without a `RecorderApp`
    // handle.

    fn record_start_replace_pub(&self, gen: Option<u64>) -> RecordStartOutcome {
        self.record_start_pub(RecordMergeMode::Replace, None, gen)
    }

    fn record_pause_toggle_hotkey_pub(&self, gen: Option<u64>) {
        self.record_pause_toggle(true, gen);
    }

    fn play_all_pub(&self) {
        self.play_all_inner();
    }

    fn finish_recording_abort_pub(&self, gen: Option<u64>) {
        self.finish_recording_abort(gen);
    }

    fn finish_recording_trimmed_pub(&self, trim: StopTrim) {
        self.finish_recording_trimmed(trim, None);
    }

    fn record_start_pub(
        &self,
        mode: RecordMergeMode,
        at_index: Option<usize>,
        gen: Option<u64>,
    ) -> RecordStartOutcome {
        // `record_starting` covers the whole check-then-act span —
        // including the gate checks and the AwaitingConfirmation
        // decision — so `start_playback` (no `record_lifecycle`) can't
        // slip a playback start into any part of it.
        self.with_record_starting(|| {
            // Claim the lifecycle guard BEFORE the `is_recording` check and
            // hold it through `begin_recording`'s store — C# runs this on a
            // single UI thread so the check-then-act race was unreachable;
            // two concurrent hotkey-thread calls here could both pass it.
            let _lifecycle = lock(&self.record_lifecycle);
            // Hotkey dispatch re-validation under the lifecycle:
            // teardown (session stop, modal suspend, playback
            // start) invalidates the generation before releasing
            // this lock / clearing the armed list, so a press that
            // passed the dispatch check but was overtaken must not
            // start a session now.
            if gen.is_some_and(|g| !self.hotkey_dispatch_live(HotkeyAction::RecordToggle, g)) {
                return RecordStartOutcome::AlreadyRecording;
            }
            if self.is_recording() {
                return RecordStartOutcome::AlreadyRecording;
            }
            // Recording while a playback run owns the input/chord slots
            // would capture the engine's own injected input — the symmetric
            // gate to `start_playback`'s `is_recording` check (C# never
            // arms the record hotkey during playback: `Replay` unregisters
            // ALL hotkeys, so this is unreachable there). Covers both a
            // live engine and the finished-but-strip-open state that keeps
            // the playback chords armed for restart.
            if self.playback_blocks_recording() {
                return self.record_vetoed_by_playback();
            }
            // `InsertAtCursor` without a cursor index collapses to Replace in
            // `merge_recorded` — normalize up front so `RecordMergeInfo.mode`
            // and the selection remap see the same mode the merge used.
            let (mode, at_index) = if mode == RecordMergeMode::InsertAtCursor && at_index.is_none()
            {
                (RecordMergeMode::Replace, None)
            } else {
                (mode, at_index)
            };
            // Specified Record(): the overwrite prompt applies to Replace only.
            if mode == RecordMergeMode::Replace
                && at_index.is_none()
                && !self.settings().hide_recording_confirmation
                && self.with_collection(|c| !c.is_empty())
            {
                *lock(&self.pending_record_confirm) = Some((mode, at_index, gen));
                self.notify();
                lock(&self.ui_requests).push(UiRequest::ConfirmRecordOverwrite { gen });
                return RecordStartOutcome::AwaitingConfirmation;
            }
            self.begin_recording_locked(mode, at_index)
        })
    }

    /// Guarded entry for callers outside `record_start_pub`
    /// (`confirm_record_start`, `finish_playback`'s play-then-record
    /// chain). `record_start_pub` reaches `begin_recording_locked`
    /// directly while already holding the guard. `with_record_starting`
    /// nests harmlessly inside `begin_recording_locked`'s own scope
    /// (depth counter).
    fn begin_recording(
        &self,
        mode: RecordMergeMode,
        at_index: Option<usize>,
    ) -> RecordStartOutcome {
        self.with_record_starting(|| {
            let _lifecycle = lock(&self.record_lifecycle);
            self.begin_recording_locked(mode, at_index)
        })
    }

    /// `begin_recording` with `record_lifecycle` already held. Wraps
    /// the gated core in `record_starting` — `start_playback` doesn't
    /// hold the lifecycle mutex, so the flag is what closes the
    /// `is_recording()` check-then-store window for playback starts.
    fn begin_recording_locked(
        &self,
        mode: RecordMergeMode,
        at_index: Option<usize>,
    ) -> RecordStartOutcome {
        self.with_record_starting(|| {
            // `record_start_pub` guards this, but `confirm_record_start`
            // reaches here directly — a stale overwrite confirmation must
            // not start a second session over a live one (C#'s modal
            // MessageBox made the race unreachable).
            if self.is_recording() {
                lock(&self.pending_record_confirm).take();
                return RecordStartOutcome::AlreadyRecording;
            }
            // Re-check playback occupancy HERE, not only in
            // `record_start_pub`: an overwrite confirmation raised while
            // playback was stopped can be confirmed after a playback
            // started (PLAY hotkey / queued UiRequest / strip restart),
            // and `confirm_record_start` reaches this directly. Same
            // predicate as the `record_start_pub` gate.
            if self.playback_blocks_recording() {
                return self.record_vetoed_by_playback();
            }
            self.begin_recording_core(mode, at_index)
        })
    }

    /// `finish_playback`'s PlayAllThenRecord arm — the playback gate
    /// would veto its own just-finished run (the worker is still alive
    /// inside the `Finished` handler that calls this), so it goes
    /// straight to the core with only the recording guard. Takes
    /// `record_lifecycle` itself like [`Inner::begin_recording`].
    fn begin_recording_after_playback(&self) -> RecordStartOutcome {
        let _lifecycle = lock(&self.record_lifecycle);
        self.with_record_starting(|| {
            if self.is_recording() {
                return RecordStartOutcome::AlreadyRecording;
            }
            self.begin_recording_core(RecordMergeMode::Append, None)
        })
    }

    /// `begin_recording` past the recording/playback guards — session
    /// setup, hotkey hand-off, tap install, collection clear, window
    /// hide. Callers must hold `record_lifecycle` and have passed
    /// `is_recording()`/`playback_blocks_recording()` (or deliberately
    /// skipped the playback gate like `begin_recording_after_playback`).
    fn begin_recording_core(
        &self,
        mode: RecordMergeMode,
        at_index: Option<usize>,
    ) -> RecordStartOutcome {
        let mut recorder = Recorder::new();
        // `CommandsChanged` — the specified `RefreshRecording` live-count hook;
        // here it just wakes the UI (the grid refreshes on stop anyway).
        let weak = self.weak();
        recorder.set_commands_changed(Some(Box::new(move || {
            if let Some(inner) = weak.upgrade() {
                inner.notify();
            }
        })));
        if self.fail_next_recorder_start.swap(false, Ordering::SeqCst)
            || !recorder.start(&*self.host)
        {
            // Same status + titled-dialog pairing as the tap-failure
            // path below: `status` has no production consumer, so a
            // bare `set_status` would leave RECORD looking dead.
            let text = "Could not start input recording.\n\
                 On macOS grant Accessibility permission in System Settings → \
                 Privacy & Security → Accessibility."
                .to_string();
            self.set_status(text.clone());
            lock(&self.ui_requests).push(UiRequest::ShowMessageTitled {
                text,
                title: "Error".to_string(),
            });
            self.notify();
            return RecordStartOutcome::Failed;
        }

        // Windows/Linux: clone the session Recorder's hook-time gate
        // flag BEFORE moving it into the slot — the capture procs/
        // thread poll it to drop paused/stopped input. The Recorder
        // keeps it in sync on every pause/resume/stop, so no further
        // plumbing is needed.
        #[cfg(any(windows, target_os = "linux"))]
        let accepting = recorder.accepting_flag();

        // Specified `RecordForm_Load` order: `UnregisterHotKeys()` (ALL
        // main hotkeys) -> `SystemHook.InstallHooks` ->
        // `WinApi.TimeBeginPeriod(2)` -> `_timeHolder = TimeGetTime()`
        //. Unregistering first also closes the
        // window where a RECORD/PLAY chord could fire against a
        // half-installed session — and invalidates the main
        // generations before the session slot below makes
        // `is_recording()` true, so a queued main press cannot
        // dispatch against the newborn session.
        // By action, not by settings chord: a snapshot pushed
        // without the hotkey cycle can name chords that differ
        // from the armed entries, and the armed entries are what
        // must come down (see `take_armed_hotkey`).
        for action in [
            HotkeyAction::PlayAll,
            HotkeyAction::StepPlayback,
            HotkeyAction::RecordToggle,
        ] {
            if let Some((vk, m)) = self.take_armed_hotkey(action) {
                self.host.unregister_hotkey(vk, m);
            }
        }

        *lock(&self.recorder) = Some(recorder);
        *lock(&self.record_mode) = mode;
        *lock(&self.pending_record_at) = at_index;
        lock(&self.record_state).paused = false;

        // RecordForm_Load: `WinApi.TimeBeginPeriod(2)` — raised timer
        // resolution for the recording session (no-op off Windows).
        // BEFORE the tap install so the delay clock re-stamp inside
        // `note_input_source_ready` samples at 2 ms resolution.
        self.host.time_begin_period(2);

        // The stop/pause pair arms abort-first, pause silently after
        // (see `register_recording_hotkeys`) — re-arming RecordToggle
        // after abort also restores the pause hotkey when RecordKey
        // lost idle registration to PLAY. Under a modal suspend the
        // pair stays down until the last resume arms it.
        //
        // macOS ordering constraint: the hotkey `CGEventTap` is created
        // lazily on first registration and `HeadInsertEventTap` makes
        // the NEWEST tap see events first. Registering the recording
        // chords BEFORE `start_input_tap` keeps the hotkey tap older
        // than the recorder tap, so the recorder sees the hotkey's
        // keyDown/keyUp and records them — `RemoveLastKeyEvent` then
        // trims its own triggering events like the specified synchronous
        // hooks. With the tap created second it would swallow the
        // keyDown first and the trim would delete an unrelated command.
        self.register_recording_hotkeys();

        // Install the platform input tap (CGEventTap on macOS, LL hooks on
        // Windows) that feeds the recorder. A refusal rolls the session
        // back, like the specified `WinInputHook.Start` returning false.
        if self.use_platform_tap || self.fail_next_tap_start.load(Ordering::SeqCst) {
            #[cfg(any(windows, target_os = "linux"))]
            let tap_result = if self.fail_next_tap_start.swap(false, Ordering::SeqCst) {
                Err("injected tap failure (test seam)".to_string())
            } else {
                record_tap::start_input_tap(self.weak(), accepting)
            };
            #[cfg(not(any(windows, target_os = "linux")))]
            let tap_result = if self.fail_next_tap_start.swap(false, Ordering::SeqCst) {
                Err("injected tap failure (test seam)".to_string())
            } else {
                record_tap::start_input_tap(self.weak())
            };
            match tap_result {
                Ok(tap) => *lock(&self.input_tap) = Some(tap),
                Err(e) => {
                    // Invalidate the recording generations BEFORE
                    // the session slot is taken below: a queued
                    // pause-toggle press dispatching in between
                    // would find no session and start a new one
                    // once the lifecycle frees. Both recording
                    // chords come down before `RegisterHotKeys`,
                    // exactly like the finish path: when PLAY and
                    // RECORD share a chord (hand-edited store; idle
                    // first-wins gives it to PLAY), leaving the
                    // pause registration armed makes the rollback's
                    // PLAY registration fail against it — spurious
                    // PLAY warning, and the chord silently
                    // dispatches RECORD until the next settings
                    // cycle.
                    self.unregister_recording_hotkeys();
                    lock(&self.recorder).take();
                    *lock(&self.record_mode) = RecordMergeMode::Replace;
                    *lock(&self.pending_record_at) = None;
                    self.host.time_end_period(2);
                    // Restore the idle hotkey set the unregister above
                    // removed (the session never started).
                    self.register_main_hotkeys();
                    // `status` (`StatusBarText`) has no production
                    // consumer yet, so a bare `set_status` would leave
                    // the failure invisible — queue the same
                    // `UiRequest` channel the hotkey-registration
                    // warnings use so the user gets a real dialog
                    // (audit W4-M5: Linux tap refusal must not record
                    // "successfully" into an empty macro).
                    let text = format!("Could not start input recording.\n{e}");
                    self.set_status(text.clone());
                    lock(&self.ui_requests).push(UiRequest::ShowMessageTitled {
                        text,
                        title: "Error".to_string(),
                    });
                    self.notify();
                    return RecordStartOutcome::Failed;
                }
            }
        }

        // `MainForm.Record` runs `listCommands.Items.Clear()` BEFORE
        // the RecordForm is shown on the Replace path — the grid is
        // empty for the whole session. The menu/confirm paths already
        // re-sync the document up front; this covers the hotkey and
        // no-confirm paths so `Inner.collection` isn't stale mid-record.
        // With no mid-record `LoadFile` the finish merge appends into an
        // empty collection, so clearing here IS the "replace" — the
        // finish path never clears (`BulkAddCommands` appends at
        // `Items.Count`; see `finish_recording_trimmed_inner`, W9-N1).
        // This runs AFTER the tap install: a tap
        // failure must leave the recorder-side collection untouched —
        // clearing it earlier desynced it from the Slint document,
        // which still showed the commands until a later sync.
        if mode == RecordMergeMode::Replace {
            self.with_collection_mut(|c| c.clear());
        }

        // C# BeginRecording: main window hides; RecordForm shows unless
        // SpyMode (visibility computed by `record_strip_visible`).
        self.main_window_visible.store(false, Ordering::SeqCst);
        self.set_status("Recording…");
        // A queued overwrite confirmation from an earlier Replace
        // request is stale now that a session started another way —
        // letting its dialog pop mid-recording would record the
        // dialog's own clicks (the confirm path already took it).
        lock(&self.pending_record_confirm).take();
        RecordStartOutcome::Started
    }

    /// `_hkAbort_Pressed` ordering: `UninstallHooks` FIRST, then
    /// `RemoveLastKeyEvent`, then `StopRecording` — events can no longer
    /// leak into the collection between the trim and the unhook.
    fn finish_recording_abort(&self, gen: Option<u64>) {
        self.finish_recording_trimmed(StopTrim::KeyEvent, gen);
    }

    fn finish_recording_trimmed(&self, trim: StopTrim, gen: Option<u64>) {
        // Strip Stop while the tap is still installing: the hotkey
        // dispatch guard (AL17) doesn't cover the strip buttons, and
        // entering here would block on `record_lifecycle` until the
        // start completes, then finish the newborn session. No-op
        // like the guarded hotkey path.
        if self.record_start_in_progress() {
            return;
        }
        // Panic recovery: a fault in the fallible tail must not strand
        // `main_window_visible` false — see `with_main_window_recovery`.
        self.with_main_window_recovery(|| self.finish_recording_trimmed_inner(trim, gen));
    }

    fn finish_recording_trimmed_inner(&self, trim: StopTrim, gen: Option<u64>) {
        // Serialize against `record_start_pub`/`record_pause_toggle` —
        // C# ran all of this on one UI thread; the hotkey-thread abort
        // and a UI-thread stop/pause could otherwise interleave into a
        // double trim or a torn-down mid-setup session.
        let _lifecycle = lock(&self.record_lifecycle);
        // Abort-hotkey re-validation under the lifecycle: a press
        // overtaken by the previous session's teardown (and a
        // successor's start) must not abort the successor.
        if gen.is_some_and(|g| !self.hotkey_dispatch_live(HotkeyAction::AbortRecording, g)) {
            return;
        }
        // Invalidate the recording chords BEFORE the session is
        // taken/merged below: a pause-toggle press queued during
        // the session dispatching anywhere in the teardown would
        // otherwise still see its generation live, find no session
        // (slot taken) and START a new recording once the
        // lifecycle frees. Only when a session actually exists —
        // an idle strip close must not disarm the main RECORD
        // chord. Taken by action, not by settings chord (a
        // mid-session settings push names chords that were never
        // armed — see `take_armed_hotkey`); the captured chords
        // are what the tail unregisters and what the key trim
        // identifies as the trigger. The OS unregisters stay at
        // the tail, before the mains re-register.
        let mut recording_chords: Vec<(i32, HotkeyModifiers)> = Vec::new();
        let mut abort_chord = None;
        if lock(&self.recorder).is_some() {
            abort_chord = self.take_armed_hotkey(HotkeyAction::AbortRecording);
            recording_chords.extend(abort_chord);
            recording_chords.extend(self.take_armed_hotkey(HotkeyAction::RecordToggle));
        }
        // `UninstallHooks` detaches the managed handlers BEFORE
        // unhooking, so input during teardown is dropped, not recorded.
        // Close the `accepting` gate first — procs stop enqueueing —
        // while already-queued events still drain through the trusted
        // feed and reach the trim below (they were "recorded" before
        // `UninstallHooks` in C# too).
        // Paused stop: the accepting gate was closed, so the abort
        // chord / strip Stop click never entered the command list —
        // trimming would eat the last genuine command instead of the
        // (absent) trigger event. Capture before `mark_stopped`.
        let was_paused = lock(&self.recorder)
            .as_ref()
            .map(|r| r.is_paused())
            .unwrap_or(false);
        if let Some(rec) = lock(&self.recorder).as_mut() {
            rec.mark_stopped();
        }
        // Stop the platform tap FIRST so no more events arrive while the
        // session drains/merges (`WinInputHook.Stop` unhooks before the
        // trim). `InputHook::drop` joins the pump BEFORE signalling the
        // dispatcher, so the dispatcher drains every event enqueued before
        // the unhook — the stop-triggering click/key is the command-list
        // tail the trims below are meant to remove (C# hook callbacks
        // record synchronously, so it was already recorded there too).
        if let Some(mut tap) = lock(&self.input_tap).take() {
            // Paused stop: input queued during the pause must drop,
            // not drain past the closed gate — no trim follows to
            // remove it (Linux X11; other taps gate at enqueue).
            if was_paused {
                tap.stop_discard_queued();
            } else {
                tap.stop();
            }
        }
        // The C# trims AFTER uninstalling the hooks — mirror that order.
        // Skipped when paused (see `was_paused` above): no trigger
        // event was recorded, so there is nothing to trim.
        if !was_paused {
            match trim {
                StopTrim::KeyEvent => self.trim_last_key_event(abort_chord),
                StopTrim::MouseClicks => self.trim_last_mouse_clicks(),
                StopTrim::WindowClose => self.trim_window_close_chord(),
            }
        }
        let recorded = {
            let mut slot = lock(&self.recorder);
            match slot.take() {
                Some(mut rec) => rec.stop(),
                None => return,
            }
        };
        // RecordForm_FormClosing: `WinApi.TimeEndPeriod(2)` — only when a
        // session actually ran (the early return above guards the
        // begin/end pairing).
        self.host.time_end_period(2);
        let recorded_len = recorded.len();

        let mode = *lock(&self.record_mode);
        let at = *lock(&self.pending_record_at);
        *lock(&self.record_mode) = RecordMergeMode::Replace;
        *lock(&self.pending_record_at) = None;

        // Undo payload (C# UndoEngine.LogAction) — computed on clones so
        // the collection mutation below stays minimal. The payload is
        // the RECORDED commands only (`item.ToString() + "\n"` each),
        // matching `BulkAddCommands`'s `commandCollection` loop.
        let existing: Vec<SharedCommand> = self.with_collection(|c| c.commands().to_vec());
        let selected: Vec<usize> = at.into_iter().collect();
        // `RecordForm.StopRecording` -> `BulkAddCommands(_cmdCollection,
        // RecordAt)`: the finish merge is ALWAYS an
        // insert — there is no Replace at stop. `RecordAt` -1 (plain
        // `Record()`) resolves to `Items.Count`, Append/PlayThenRecord
        // pass `Items.Count` explicitly, and only InsertAtCursor lands
        // mid-list. A `LoadFile` during the session (`ShowMe`/FSW —
        // ungated in the specified, the specification) repopulates `Items`,
        // so the recorded commands must be APPENDED after whatever rows
        // survived; treating Replace as clear+add here silently dropped
        // the loaded file (audit W9-N1). `merge_recorded` gets the
        // effective C# index semantics: append for every mode except a
        // selection-anchored InsertAtCursor.
        let merge_mode = match mode {
            RecordMergeMode::InsertAtCursor if !selected.is_empty() => {
                RecordMergeMode::InsertAtCursor
            }
            _ => RecordMergeMode::Append,
        };
        let outcome = merge_recorded(&existing, recorded.clone(), merge_mode, &selected);
        let undo_payload = recorded
            .iter()
            .map(|cmd| cmd.lock().unwrap_or_else(|e| e.into_inner()).to_line())
            .map(|line| format!("{line}\n"))
            .collect::<String>();
        // Merge into the live collection — mirrors the specified
        // `BulkAddCommands(_cmdCollection, RecordAt)` call, which is an
        // INSERT at `RecordAt` for every mode: -1/Items.Count append at
        // the end (Replace included — the "replace" already happened as
        // `Items.Clear()` at record START), only InsertAtCursor lands
        // mid-list. Appending — never clearing — is what preserves a
        // `LoadFile` that repopulated the list mid-recording (W9-N1);
        // with no mid-record load the collection is empty here anyway,
        // so the end state is identical to the old clear+add.
        match mode {
            RecordMergeMode::Replace
            | RecordMergeMode::Append
            | RecordMergeMode::PlayThenRecord => {
                self.with_collection_mut(|c| {
                    for cmd in recorded {
                        c.add(cmd);
                    }
                });
            }
            RecordMergeMode::InsertAtCursor if !selected.is_empty() => {
                // merge_recorded resolved the no-selection -> Replace
                // fallback; `at` is the raw pending index here.
                let insert_at = selected[0]
                    .saturating_add(1)
                    .min(self.with_collection(|c| c.len()));
                self.with_collection_mut(|c| c.insert_range_at(insert_at, recorded));
            }
            RecordMergeMode::InsertAtCursor => {
                // No selection -> `Record()` ran the Replace path with
                // `RecordAt == -1` — append at the end like every other
                // non-cursor mode.
                self.with_collection_mut(|c| {
                    for cmd in recorded {
                        c.add(cmd);
                    }
                });
            }
        }

        // Latch the merge AFTER the collection mutation, with a
        // snapshot of the result — the shell tick can interleave on
        // the UI thread while this finish runs on a hotkey thread,
        // and it must never adopt a pre-merge collection.
        let merged = self.with_collection(|c| c.commands().to_vec());
        lock(&self.last_record_merge).push(RecordMergeInfo {
            undo_index: outcome.undo_index,
            undo_description: outcome.undo_description,
            recorded_count: recorded_len,
            mode,
            undo_payload,
            merged,
        });

        lock(&self.record_state).paused = false;
        // Specified RecordForm_FormClosing order: `BulkAddCommands`
        // (the merge above) runs first, THEN `RegisterHotKeys()` +
        // `_mainForm.Show()` — no window exists where main hotkeys are
        // live but the collection is still unmerged. FormClosing also
        // unregisters `_hkPause` — the RecordKey chord armed as the
        // recording pause hotkey — before RegisterHotKeys; leaving it
        // armed would win chord collisions over PLAY where C# gives
        // PLAY the chord (RECORD then fails + warns).
        // The chords captured at teardown (the ones actually
        // armed for this session), not the current settings
        // chords — see `take_armed_hotkey`.
        for (vk, mods) in recording_chords {
            self.host.unregister_hotkey(vk, mods);
        }
        self.register_main_hotkeys();
        self.main_window_visible.store(true, Ordering::SeqCst);
        self.set_status(format!("Recorded {recorded_len} commands"));
    }

    fn record_pause_toggle(&self, hotkey_path: bool, gen: Option<u64>) {
        // Strip Pause during tap install — same AL17 guard as
        // `finish_recording_trimmed` (the strip bypasses hotkey
        // dispatch); no-op instead of blocking on the lifecycle mutex
        // and pausing the newborn session.
        if self.record_start_in_progress() {
            return;
        }
        // Same lifecycle mutex as start/finish — two toggles (hotkey +
        // strip button) racing could double-pause or pause mid-teardown.
        let _lifecycle = lock(&self.record_lifecycle);
        // Pause-toggle re-validation under the lifecycle, like
        // the start/abort paths: a press overtaken by teardown
        // must not pause/resume a successor session.
        if gen.is_some_and(|g| !self.hotkey_dispatch_live(HotkeyAction::RecordToggle, g)) {
            return;
        }
        if !self.is_recording() {
            return;
        }
        let settings = self.settings();
        let host = self.host.clone();
        // Resume arm — drain-discard first (Linux): input queued
        // while paused, above all the resume click's button-up,
        // must drop through the closed gate before it reopens.
        let paused = lock(&self.recorder)
            .as_ref()
            .map(|r| r.is_paused())
            .unwrap_or(false);
        if paused {
            self.drain_input_tap_discard();
            let _ = self.with_recorder(|rec| rec.resume(&*host));
            self.sync_record_state();
            return;
        }
        // Pause arm. `_hkPause_Pressed`/`TogglePause` ordering relies
        // on the hook callback having ALREADY recorded the triggering
        // event synchronously, so `PauseRecording` + `RemoveLast*` trim
        // sees it as the command-list tail. The LL-hook channel
        // decouples hook time from dispatch time, so reproduce the
        // ordering explicitly:
        //   1. `pause()` closes the `accepting` gate — no NEW event can
        //      be enqueued (procs check it under the slot lock).
        //   2. `drain_input_tap()` flushes every event accepted before
        //      the gate closed through the trusted hook feed — they
        //      record even though `paused` is now set.
        //   3. The trim removes the triggering event(s) off the tail.
        {
            let mut slot = lock(&self.recorder);
            if let Some(rec) = slot.as_mut() {
                rec.pause();
            }
        }
        self.drain_input_tap();
        let _ = self.with_recorder(|rec| {
            if hotkey_path {
                // `_hkPause_Pressed`: PauseRecording FIRST (bPause +
                // unhook), THEN RemoveLastKeyEvent — with the
                // record chord that fired identified, so a
                // genuine key queued after its press survives.
                // The chord that fired is the one armed for the
                // session, not the current settings chord: a
                // mid-session settings push moves `record_key`
                // without cycling the registration, so trimming
                // by settings left the real trigger keystrokes
                // in the macro (and could eat a genuine press
                // of the new chord instead). Falls back to the
                // settings chord when nothing was armed (the
                // pause path reached without a registration).
                let (key, modifiers) = self
                    .armed_hotkey(HotkeyAction::RecordToggle)
                    .unwrap_or((settings.record_key, settings.record_key_mod));
                let trigger = TriggerChord { key, modifiers };
                rec.trim_last_key_event_for_trigger(&settings, Some(trigger));
            } else {
                // `RecordForm.TogglePause` (button): PauseRecording,
                // then RemoveLastMouseClicks.
                rec.trim_last_mouse_clicks(&*host, &settings);
            }
        });
        self.sync_record_state();
    }

    fn play_all_inner(&self) {
        let commands = self.with_collection(|c| c.commands().to_vec());
        let plays = self.settings().number_of_playbacks;
        self.start_playback(PlayMode::All, plays, commands, 0);
    }

    fn play_x_times_inner(&self, plays: i32) {
        if plays < 0 {
            return;
        }
        let commands = self.with_collection(|c| c.commands().to_vec());
        self.start_playback(PlayMode::All, plays, commands, 0);
    }

    fn play_selection_inner(&self, selected: &[usize]) {
        let mut indices = selected.to_vec();
        indices.sort_unstable();
        // `ReplaySelected` has no selection guard: an empty selection
        // yields an empty `cmdCollection` -> degenerate `Finished(0)`
        // with `_startingListIndex = -1` -> no row re-selected. Passing
        // start_index 0 gives the same `idx = -1` tail outcome.
        let start_index = indices.first().copied().unwrap_or(0);
        let commands = self.with_collection(|c| c.select(&indices));
        let plays = self.settings().number_of_playbacks;
        self.start_playback(PlayMode::Selection, plays, commands, start_index);
    }

    /// `OnPlayFromCursorClick` — `Skip(first selected index, or 1)`.
    fn play_from_cursor_inner(&self, selected: &[usize]) {
        let len = self.with_collection(|c| c.len());
        // C#: idx = FirstSelectedCommandIndex() (-1 -> 1), then Skip(idx).
        // `idx >= len` yields an EMPTY collection in C# too — the
        // degenerate finish then selects item `idx - 1`.
        let idx = selected.iter().copied().min().unwrap_or(1);
        let commands = if idx < len {
            self.with_collection(|c| c.skip(idx))
        } else {
            Vec::new()
        };
        let plays = self.settings().number_of_playbacks;
        self.start_playback(PlayMode::FromPosition, plays, commands, idx);
    }

    /// `OnPlayToCursorClick` — `Take(cursor)` inclusive; cursor defaults
    /// to the last command.
    fn play_to_cursor_inner(&self, selected: &[usize]) {
        let len = self.with_collection(|c| c.len());
        // C# on an empty list computes idx = -1, fails neither guard and
        // StartPlayback no-ops on the empty slice — silent, no status.
        if len == 0 {
            return;
        }
        let idx = match selected.iter().copied().min() {
            Some(i) => i,
            None => len - 1,
        };
        // `_endingListIndex = PlaybackPosition` with no upper clamp —
        // a stale idx past the end takes EVERY item (`take` clamps).
        let commands = self.with_collection(|c| c.take(idx));
        let plays = self.settings().number_of_playbacks;
        self.start_playback(PlayMode::ToPosition, plays, commands, 0);
    }

    /// `OnPlayAtCursorClick` / step-by-step hotkey — plays ONLY the first
    /// selected command once (`PlaybackModes.Current`). With commands
    /// present but no valid selection `ReplayCurrent` still runs:
    /// `PrepareCollectionForPlayback` adds nothing → empty
    /// `cmdCollection` → `Finished(0)` → item 0 gets selected.
    fn play_at_cursor_inner(&self, selected: &[usize]) {
        let len = self.with_collection(|c| c.len());
        let idx = selected.iter().copied().min().filter(|&i| i < len);
        let (commands, start_index) = match idx {
            Some(i) => (self.with_collection(|c| c.at_cursor(i)), i),
            // `ReplayCurrent` runs unconditionally: `PrepareCollection
            // ForPlayback` adds nothing on empty selection → empty
            // `cmdCollection` → `Finished(0)` → `_startingListIndex`
            // stays 0 → `frmPlay_PlaybackFinished` selects item 0.
            None if len > 0 => (Vec::new(), 0),
            // len == 0: `Replay()`'s `IsListEmpty` guard returns
            // before touching anything — silent, status unchanged.
            None => return,
        };
        // `ReplayCurrent` does NOT override `NumberOfPlaybacks` —
        // `ProcessCommandChain` loops `_countPlaybacks < N` for Current
        // too, so step-by-step with X-times=N plays the command N times.
        let plays = self.settings().number_of_playbacks;
        self.start_playback(PlayMode::Current, plays, commands, start_index);
    }

    fn play_all_then_record_inner(&self) {
        if self.with_collection(|c| c.is_empty()) {
            return;
        }
        let commands = self.with_collection(|c| c.commands().to_vec());
        let plays = self.settings().number_of_playbacks;
        self.start_playback(PlayMode::PlayAllThenRecord, plays, commands, 0);
    }

    /// `StartPlayback` entry — the whole start runs inside a
    /// `playback_starting` scope so an OS close of the playback
    /// strip landing mid-start keeps the strip shown instead of
    /// stranding the newborn run (see the field docs).
    fn start_playback(
        &self,
        mode: PlayMode,
        plays: i32,
        commands: Vec<SharedCommand>,
        start_index: usize,
    ) {
        self.with_playback_starting(|| {
            self.start_playback_inner(mode, plays, commands, start_index)
        })
    }

    /// `StartPlayback` core: snapshot plays, build the engine, wire events,
    /// hand off hotkeys, start, hide the main window.
    fn start_playback_inner(
        &self,
        mode: PlayMode,
        plays: i32,
        commands: Vec<SharedCommand>,
        start_index: usize,
    ) {
        // C# unregisters every hotkey for the RecordForm session, so no
        // play path is reachable mid-recording; queued UiRequests could
        // still land here — gate at the single funnel.
        // `record_start_in_progress` closes the check-then-store window:
        // `begin_recording` holds `record_lifecycle` but this path
        // doesn't, so without the flag a PLAY hotkey could start an
        // engine while `recorder.start()` is still setting up.
        if self.is_recording() || self.record_start_in_progress() {
            return;
        }
        // Symmetric to `record_start_pub`'s engine-live gate: C# can't
        // reach this (hotkeys unregistered + window hidden during
        // playback) but queued `UiRequest`s can. Replacing the engine
        // slot would orphan the live worker — it keeps injecting input
        // and its `Finished` would run the tail against the NEW run's
        // settings. Drop the request instead. `worker_alive()` also
        // covers the stopped-but-still-finishing window (`stop()` sets
        // `is_stopped` synchronously while `finish()` runs on the
        // worker): `finished()` can't be used here because `is_stopped`
        // flips synchronously while `finish()` still runs on the
        // worker thread.
        if self
            .engine()
            .is_some_and(|e| !e.is_stopped() || e.worker_alive())
        {
            return;
        }
        // `Replay()` guards on `listCommands.Items.IsListEmpty()` —
        // the DOCUMENT list, not the play slice. Current mode with an
        // empty selection still runs a degenerate 0-command playback:
        // `Finished(0)` → `frmPlay_PlaybackFinished` selects item 0.
        if self.with_collection(|c| c.is_empty()) {
            return;
        }
        let slice_len = commands.len();
        *lock(&self.play_mode) = mode;
        *lock(&self.playback_start_index) = start_index;
        *lock(&self.plays_before_playback) = Some(self.settings().number_of_playbacks);
        lock(&self.settings).number_of_playbacks = plays;

        let settings = self.settings();
        let engine = Arc::new(PlaybackEngine::new_shared(
            self.host.clone(),
            Box::new(AppPlaybackHost { inner: self.weak() }),
            settings.clone(),
        ));
        // Specified Replay(): DontRestoreMousePosition when mode == Current
        // OR Settings.HidePlayWnd.
        engine.set_dont_restore_mouse_position(mode == PlayMode::Current || settings.hide_play_wnd);
        // The Finished handler decides the strip's fate (autoclose
        // vs stopped-open re-arm): invalidate the playback chords
        // at finish, before the emit, so a pause press queued
        // during the run cannot dispatch in between and restart
        // the completed macro. The stopped-open handler re-arms
        // them, keeping fresh-press Play-again.
        engine.set_invalidate_playback_chords_on_finish(true);
        // `PrepareCollectionForPlayback` + `MacroCommandsCollection(cmds)`:
        // a fresh collection that `Add`s each sliced command, inlining PLAY
        // MACRO children with `#ext` suffixes. The document collection keeps
        // PLAY MACRO as one row — expansion happens here, per play.
        // `MacroCommandsCollection.ShowMessage` fires ONLY inside the
        // playback collection (`Add` -> duplicate LABEL warning) — the
        // document `_commands` list never warns. Route through the UI
        // request queue like the other playback dialogs. The handler
        // must be attached BEFORE the playback collection's adds:
        // setting it on the built collection afterwards (the old code)
        // meant the warning fired into a handler-less collection and
        // was silently dropped.
        // The warning fires once per duplicate LABEL add, so a macro
        // with thousands of duplicates queued thousands of identical
        // modal dialogs the user had to dismiss one by one before
        // playback could proceed. Count during the build and queue
        // ONE dialog for the run, naming the duplicate count.
        let dup_warnings = Arc::new(AtomicU64::new(0));
        let dup_counter = Arc::clone(&dup_warnings);
        // Non-duplicate warnings (e.g. PLAY MACRO truncation) are
        // shown verbatim — counting them as duplicate LABELs would
        // mislabel the problem. The engine already caps those to
        // one per build.
        let other_warnings = Arc::new(Mutex::new(Vec::new()));
        let other_sink = Arc::clone(&other_warnings);
        let playback = self.with_collection(|c| {
            c.playback_collection_with_message_handler(&commands, move |msg| {
                if msg == openrecorder_engine::DUP_LABEL_WARNING {
                    dup_counter.fetch_add(1, Ordering::SeqCst);
                } else {
                    lock(&other_sink).push(msg.to_string());
                }
            })
        });
        let dup_count = dup_warnings.load(Ordering::SeqCst);
        let others = std::mem::take(&mut *lock(&other_warnings));
        if dup_count > 0 || !others.is_empty() {
            let mut requests = lock(&self.ui_requests);
            if let Some(text) = openrecorder_engine::duplicate_label_warning_text(dup_count) {
                requests.push(UiRequest::ShowMessageTitled {
                    text,
                    title: "Warning".to_string(),
                });
            }
            for text in others {
                requests.push(UiRequest::ShowMessageTitled {
                    text,
                    title: "Warning".to_string(),
                });
            }
            drop(requests);
            self.notify();
        }
        engine.load_collection(&playback);

        // Unique id for this run — the shell's finish dedup keys on it
        // so two identical fast playbacks finishing inside one tick are
        // both handled (autoplay chaining depends on it).
        let generation = self
            .playback_generation
            .fetch_add(1, Ordering::SeqCst)
            .wrapping_add(1);

        // Event handler — fires on the engine worker thread. Captures a
        // Weak<PlaybackEngine> so a replaced engine's stale events are
        // dropped and no Arc cycle forms (engine -> handler -> engine).
        let weak_engine = Arc::downgrade(&engine);
        let weak_inner = self.weak();
        engine.add_event_handler(move |event| {
            let (Some(engine), Some(inner)) = (weak_engine.upgrade(), weak_inner.upgrade()) else {
                return;
            };
            inner.on_playback_event(&engine, event, generation);
        });

        *lock(&self.engine) = Some(Arc::clone(&engine));
        // A playback started while a modal suspend is up (queued
        // request / external start behind a Settings or edit dialog)
        // inherits the full suspend depth: the fresh engine must not
        // arm abort/pause under the dialog at `start()` or in a WAIT
        // FOR USER resume tail. Each modal resume mirrors one
        // decrement, so seeding the whole depth keeps the counts in
        // lockstep.
        for _ in 0..self.main_hotkey_suspend.load(Ordering::SeqCst) {
            engine.suspend_playback_hotkeys();
        }
        self.close_playback_strip.store(false, Ordering::SeqCst);
        self.playback_strip_dismissed.store(false, Ordering::SeqCst);
        self.pending_playback_finish.store(false, Ordering::SeqCst);
        self.playback_tail_done.store(false, Ordering::SeqCst);

        // Specified Replay(): unregisters ALL main hotkeys; the engine
        // registers its own abort/pause inside Start().
        self.clear_armed_hotkeys();

        // PlaybackForm ctor state (NotifyStarted) — applied before Start()
        // emits its synchronous StatusChanged, which then re-asserts the
        // same values through apply_event.
        lock(&self.playback_state).notify_started(&engine.play_status(), settings.hide_play_wnd);
        // `Replay()` calls `Hide()` BEFORE `playbackForm.Show()` ->
        // `StartPlayback` — store it before `start()` so a degenerate
        // empty-slice worker (instant `Finished` -> finish tail ->
        // `main_window_visible.store(true)`) can't be clobbered back to
        // hidden afterwards.
        self.main_window_visible.store(false, Ordering::SeqCst);
        engine.start();
        // C# OnPlayThenRecordClick overrides the status AFTER
        // StartPlayback; folding it in here keeps the ordering deterministic
        // (the worker's Finished can land before a post-call set_status).
        if mode == PlayMode::PlayAllThenRecord {
            self.set_status("Playing, then recording…");
        } else {
            self.set_status(format!(
                "Playing {slice_len} commands × {}",
                if plays == 0 {
                    "∞".to_string()
                } else {
                    plays.to_string()
                }
            ));
        }
    }

    /// Playback strip pause/play button — `tbtnPlayPause_Click` ->
    /// `PauseResume` (restarts after finish, like the specified).
    fn play_pause_toggle_inner(&self) {
        // On a stopped engine this RESTARTS playback (strip
        // Play-again) — a start like any other for the strip
        // OS-close guard. But Play-again belongs only to the strip
        // that stays open in "Stopped.": once the user clicked
        // Close (`playback_strip_dismissed`) or an
        // AutoCloseAfterPlayback finish armed the strip's own
        // close (`close_playback_strip` — Current / HidePlayWnd /
        // autoplay / PlayAllThenRecord / shell-autoclose), the
        // form is disposed/closing and only hides on the next
        // shell tick. A Pause/Play click landing in that window
        // must not restart the macro invisibly under the restored
        // main window (whose finish tail already ran, so its
        // single-shot latch would also swallow the restarted
        // run's tail). A live run is unaffected: pause/resume
        // still toggles. The autoclose predicate is also checked
        // directly for a finished engine: `close_playback_strip`
        // is only armed inside the worker's `Finished` emit, and
        // a click landing between `finish()` flipping
        // stopped/finished and that handler running would
        // otherwise restart ahead of the flag.
        if let Some(engine) = self.engine() {
            if engine.is_stopped() {
                let settings = self.settings();
                let mode = *lock(&self.play_mode);
                let autoclose_finish = engine.finished()
                    && (self.autoplay_playback_armed.load(Ordering::SeqCst)
                        || settings.hide_play_wnd
                        || mode == PlayMode::Current
                        || mode == PlayMode::PlayAllThenRecord
                        || (settings.auto_close_shell_open
                            && self.launched_with_args.load(Ordering::SeqCst)));
                if self.playback_strip_dismissed.load(Ordering::SeqCst)
                    || self.close_playback_strip.load(Ordering::SeqCst)
                    || autoclose_finish
                {
                    return;
                }
            }
        }
        self.with_playback_starting(|| {
            if let Some(engine) = self.engine() {
                engine.pause_resume();
            }
        })
    }

    /// Playback strip abort button — `_engine.Stop()`.
    fn play_stop_inner(&self) {
        if let Some(engine) = self.engine() {
            engine.stop();
        }
    }

    /// Engine event entry point — called by the `add_event_handler`
    /// closure on the worker thread. `generation` is the
    /// `start_playback`-unique id captured by that closure.
    fn on_playback_event(&self, engine: &PlaybackEngine, event: PlaybackEvent, generation: u64) {
        let settings = engine.settings();
        let env = StripEnv {
            is_paused: engine.is_paused(),
            is_stopped: engine.is_stopped(),
            hide_play_wnd: settings.hide_play_wnd,
        };
        lock(&self.playback_state).apply_event(&event, &env);
        let finished = matches!(event, PlaybackEvent::Finished { .. });
        self.notify();
        if finished {
            self.playback_finished(engine, generation);
        }
    }

    /// `PlaybackForm.StopPlayback` — runs on every `Finished`. The strip
    /// shows "Stopped." and STAYS OPEN (main window stays hidden, playback
    /// hotkeys stay registered for restart) unless `AutoCloseAfterPlayback`
    /// or the shell-autoclose check fires `Close()`; only `FormClosed`
    /// (`playback_strip_close` / the autoclose paths) runs the
    /// `frmPlay_PlaybackFinished` tail.
    fn playback_finished(&self, engine: &PlaybackEngine, generation: u64) {
        // Latch the run id BEFORE either finish path so the deferred
        // FormClosed tail reports the same `PlaybackResult.generation`.
        self.playback_result_generation
            .store(generation, Ordering::SeqCst);
        let settings = self.settings();
        let mode = *lock(&self.play_mode);
        // `Replay()` arms AutoCloseAfterPlayback for Current / HidePlayWnd /
        // autoplay / PlayAllThenRecord; `StopPlayback` adds the independent
        // `AutoCloseShellOpen && args.Length > 1` check.
        let autoclose = self.autoplay_playback_armed.swap(false, Ordering::SeqCst)
            || settings.hide_play_wnd
            || mode == PlayMode::Current
            || mode == PlayMode::PlayAllThenRecord
            || (settings.auto_close_shell_open && self.launched_with_args.load(Ordering::SeqCst));
        if autoclose || self.playback_strip_dismissed.load(Ordering::SeqCst) {
            // `AutoCloseAfterPlayback`/shell-autoclose -> the form's
            // own `Close()`: `close_playback_strip` is what
            // `playback_strip_visible()` gates on, so the shell tick
            // hides the window. Without this the strip lingered in
            // "Stopped." state after autoplay finished — observed live.
            self.close_playback_strip.store(true, Ordering::SeqCst);
            // A deferred finish from an earlier run of this engine may
            // still be pending — this finish's tail supersedes it.
            self.pending_playback_finish.store(false, Ordering::SeqCst);
            // `run_pending_playback_finish` may already have run this
            // stop's tail (strip close raced the worker's `Finished`) —
            // `playback_tail_done` keeps the tail single-shot.
            if !self.playback_tail_done.swap(true, Ordering::SeqCst) {
                self.finish_playback(engine);
            }
            return;
        }
        // Stopped strip stays open: keep the playback abort/pause hotkeys
        // registered (`PlaybackForm._hkAbort`/`_hkPause` survive
        // `StopPlayback`; `PauseResumePlayback` restarts via
        // `StartPlayback`). The finished tail defers to FormClosed.
        self.pending_playback_finish.store(true, Ordering::SeqCst);
        // A strip close landing between the `dismissed` check above and
        // this store already ran `run_pending_playback_finish` with
        // `pending` still false — drain now so the tail can't strand
        // (single-shot via `playback_tail_done` either way).
        if self.playback_strip_dismissed.load(Ordering::SeqCst) {
            self.run_pending_playback_finish();
        }
        // If the drain above ran the finish tail, `finish_playback`
        // already cleared every chord and re-armed the mains —
        // re-registering playback chords now would steal them back
        // (both backends fail `try_register_hotkey` on a held chord).
        if !self.playback_tail_done.load(Ordering::SeqCst) {
            engine.register_playback_hotkeys();
        }
    }

    /// Run the deferred `frmPlay_PlaybackFinished` tail when the stopped
    /// strip is closed — `FormClosing` unregisters the playback
    /// hotkeys, then `PlaybackFinished` fires the tail.
    fn run_pending_playback_finish(&self) {
        // The pending flag belongs to the run that emitted `Finished`.
        // A strip Play restart (`pause_resume` -> `Shared::start`)
        // leaves it set while a NEW worker is live — running the tail
        // then would re-arm main hotkeys and restore settings while
        // worker #2 still injects input, and worker #2's own `Finished`
        // would run it AGAIN. Require a stopped engine; a live engine
        // means the pending is stale — drop it (the new run's own
        // `Finished` re-arms the deferred tail).
        let Some(engine) = self.engine() else {
            self.pending_playback_finish.store(false, Ordering::SeqCst);
            return;
        };
        // `is_stopped` alone is not enough: `playback_strip_close` calls
        // `play_stop()` first, so a strip-Play RESTART's worker reads
        // stopped while still mid-macro — draining then would run the
        // tail under live worker #2 and worker #2's own `Finished` would
        // be swallowed by `playback_tail_done`. `finished()` flips only
        // when the CURRENT generation's `finish()` ran, so a restarted
        // run correctly vetoes the stale pending (its own `Finished`
        // drives the tail via the `playback_strip_dismissed` path).
        if !engine.is_stopped() || !engine.finished() {
            return;
        }
        if self.pending_playback_finish.swap(false, Ordering::SeqCst)
            && !self.playback_tail_done.swap(true, Ordering::SeqCst)
        {
            self.finish_playback(&engine);
        }
    }

    /// `frmPlay_PlaybackFinished` / `PlaybackForm.OnEngineStopped` tail —
    /// hotkey restore, `NumberOfPlaybacks` restore, play-then-record chain,
    /// window re-show and the last-played snapshot.
    fn finish_playback(&self, engine: &PlaybackEngine) {
        // Panic recovery: a fault in the fallible tail must not strand
        // `main_window_visible` false — see `with_main_window_recovery`.
        self.with_main_window_recovery(|| self.finish_playback_inner(engine));
    }

    fn finish_playback_inner(&self, engine: &PlaybackEngine) {
        // Both callers single-shot via `playback_tail_done`; latch here
        // too so the tail can never run twice for one stop.
        self.playback_tail_done.store(true, Ordering::SeqCst);
        // `PlaybackForm_FormClosing` tail safety: engine `finish()`
        // already stops the PauseOnMouse poll and releases
        // `BlockInput`, but a WAIT FOR USER tail or a deferred
        // FormClosed path must never leave the poll suspended — the
        // public stop is idempotent.
        engine.stop_mouse_pause_polling();
        // Restore Settings.NumberOfPlaybacks (saved in start_playback).
        if let Some(plays) = lock(&self.plays_before_playback).take() {
            lock(&self.settings).number_of_playbacks = plays;
        }
        engine.set_settings(self.settings());

        let mode = *lock(&self.play_mode);
        *lock(&self.play_mode) = PlayMode::All;

        if mode == PlayMode::PlayAllThenRecord {
            // Specified early-returns BEFORE `RegisterHotKeys` — the main
            // chords are never re-armed in this window. C#
            // `PlaybackForm_FormClosing` unregisters `_hkAbort`/`_hkPause`
            // before `PlaybackFinished` -> `Record()`; do the same so the
            // abort-play chord can't squat a key the record set needs.
            // `clear_armed_hotkeys` is empty today (mains are never
            // re-armed mid-playback) but enforces the invariant — a
            // future path that arms a main hotkey before finish would
            // otherwise leak it into the recording session.
            engine.unregister_playback_hotkeys();
            self.clear_armed_hotkeys();
            self.close_playback_strip.store(true, Ordering::SeqCst);
            if self.begin_recording_after_playback() == RecordStartOutcome::Failed {
                // Tap refused (or the recorder itself wouldn't
                // start): no session owns the hidden main window
                // now — playback hid it and the successful chain
                // keeps it hidden until record stop, so a failed
                // chain must re-show it or the app strands invisible
                // with nothing running. Re-arm the mains too: the
                // tap-failure rollback inside `begin_recording_core`
                // already does, but the early `recorder.start`
                // failure returns before that, and this tail just
                // cleared every chord. `register_main_hotkeys`
                // skips already-armed actions, so this is safe on
                // both paths. AlreadyRecording keeps the window
                // hidden — the live session's stop restores it.
                self.register_main_hotkeys();
                self.main_window_visible.store(true, Ordering::SeqCst);
                self.notify();
            }
            return;
        }

        // C# order: FormClosing unregisters the playback hotkeys, then
        // PlaybackFinished re-registers the MAIN hotkeys. The deferred
        // path re-registered playback hotkeys for the stopped strip, so
        // clear everything first (no-op when engine.finish already did).
        self.clear_armed_hotkeys();
        self.register_main_hotkeys();
        self.set_status("Playback finished");

        // `_bAutoPlayAlreadyLaunched` was already consumed by
        // `playback_finished`'s autoclose computation before either tail
        // path can run — the strip-close for autoplay is armed there.

        // `Replay()` arms `AutoCloseAfterPlayback` for
        // `Settings.HidePlayWnd` too — the strip closes itself on finish
        // instead of lingering in "Stopped." state. `StopPlayback` adds
        // the independent `AutoCloseShellOpen && args.Length > 1` check.
        let settings = self.settings();
        if settings.hide_play_wnd
            || (settings.auto_close_shell_open && self.launched_with_args.load(Ordering::SeqCst))
        {
            self.close_playback_strip.store(true, Ordering::SeqCst);
        }

        let last_cmd_played = engine.last_cmd_played();
        let start_index = *lock(&self.playback_start_index);
        // `if (!IsVisible) Show();` — unconditional; `Activate()` only when
        // !HidePlayWnd (activation is a no-op for our flag). Stored BEFORE
        // `last_playback_result`: for autoclose finishes the tick's
        // `on_playback_finished` hides the window again, and a LATER
        // `store(true)` here would resurrect it — flag and result must
        // become visible to the tick atomically, flag first.
        self.main_window_visible.store(true, Ordering::SeqCst);
        lock(&self.last_playback_result).push(PlaybackResult {
            generation: self.playback_result_generation.load(Ordering::SeqCst),
            last_cmd_played,
            start_index,
            mode,
            close_playback_strip: mode == PlayMode::Current,
        });
        if mode == PlayMode::Current {
            // AutoCloseAfterPlayback — PlaybackForm closes itself.
            self.close_playback_strip.store(true, Ordering::SeqCst);
        }
    }
}

// ---------- RecorderApp ----------

/// The record/play orchestrator — owns settings, the command collection,
/// the platform host, the [`PlaybackEngine`] and the recording
/// [`Recorder`], and drives [`PlaybackStripState`] / [`RecordStripState`]
/// exactly like `MainWindow` drives `PlaybackWindow`/`RecordWindow`.
///
/// Cheap to clone: all state lives in `Arc<Inner>`.
#[derive(Clone)]
pub struct RecorderApp {
    inner: Arc<Inner>,
}

impl RecorderApp {
    /// Production constructor — real platform backend + persisted settings
    /// plus the platform input tap (CGEventTap / LL hooks) that captures
    /// recorded input. Panics on OSes without a backend yet (same as
    /// `create_host`).
    pub fn new() -> Self {
        // `MainForm` does not exist while `TrialForm.ShowDialog` is
        // up — `RegisterHotKeys` runs in `MainForm_Load`, so production
        // defers arming until the startup gate resolves
        // (`release_main_window`).
        Self::build(
            Arc::from(create_host()),
            openrecorder_engine::load_settings(),
            true,
            true,
        )
    }

    /// Test/custom-backend constructor — does NOT install the platform
    /// input tap, so a `MockHost` (or any custom host) never spawns a real
    /// OS hook; feed events through the `record_*_event` methods instead.
    /// Registers the main hotkeys immediately, like `MainForm`'s ctor
    /// calling `RegisterMainHotkeys`.
    pub fn with_host(host: Arc<dyn PlatformHost>, settings: Settings) -> Self {
        Self::build(host, settings, false, false)
    }

    /// Constructor with explicit control over the platform input tap —
    /// `platform_input_tap: true` makes `begin_recording` install the OS
    /// hook (same as [`RecorderApp::new`]); `false` matches
    /// [`RecorderApp::with_host`].
    pub fn with_host_and_input_tap(
        host: Arc<dyn PlatformHost>,
        settings: Settings,
        platform_input_tap: bool,
    ) -> Self {
        Self::build(host, settings, platform_input_tap, false)
    }

    fn build(
        host: Arc<dyn PlatformHost>,
        settings: Settings,
        use_platform_tap: bool,
        defer_main_hotkeys: bool,
    ) -> Self {
        let inner = Arc::new(Inner {
            host,
            me: Mutex::new(Weak::new()),
            settings: Mutex::new(settings),
            // This collection mirrors the document (`listCommands`),
            // so PLAY MACRO stays a single row — `playback_collection`
            // builds the inlining playback view per play. The parser is
            // required for that expansion (strict all-or-nothing like the
            // `ReadCommandsFromFile` throw).
            collection: Mutex::new({
                let mut c = MacroCommandsCollection::new();
                c.set_inline_play_macro(false);
                c.set_parser(FileMacroParser::new(|text: &str| {
                    mcr::parse_commands(text).unwrap_or_default()
                }));
                c
            }),
            engine: Mutex::new(None),
            recorder: Mutex::new(None),
            input_tap: Mutex::new(None),
            use_platform_tap,
            fail_next_tap_start: AtomicBool::new(false),
            fail_next_recorder_start: AtomicBool::new(false),
            // PlaybackForm only exists once playback starts — the
            // designer-default `visible: true` would pin the strip on
            // screen from launch (observed: strip visible at startup).
            playback_state: Mutex::new(PlaybackStripState {
                visible: false,
                ..PlaybackStripState::default()
            }),
            record_state: Mutex::new(RecordStripState::default()),
            status: Mutex::new("Ready".to_string()),
            ui_requests: Mutex::new(Vec::new()),
            seen_backend_warnings: Mutex::new(std::collections::HashSet::new()),
            portal_recording_warned: AtomicBool::new(false),
            record_lifecycle: Mutex::new(()),
            record_starting: AtomicU64::new(0),
            playback_starting: AtomicU64::new(0),
            pending_record_confirm: Mutex::new(None),
            record_mode: Mutex::new(RecordMergeMode::Replace),
            pending_record_at: Mutex::new(None),
            play_mode: Mutex::new(PlayMode::All),
            playback_start_index: Mutex::new(0),
            plays_before_playback: Mutex::new(None),
            main_window_visible: AtomicBool::new(true),
            dialog_hidden_main: AtomicBool::new(false),
            close_playback_strip: AtomicBool::new(false),
            autoplay_playback_armed: AtomicBool::new(false),
            launched_with_args: AtomicBool::new(false),
            playback_strip_dismissed: AtomicBool::new(false),
            pending_playback_finish: AtomicBool::new(false),
            playback_tail_done: AtomicBool::new(false),
            last_record_merge: Mutex::new(Vec::new()),
            last_playback_result: Mutex::new(Vec::new()),
            playback_generation: AtomicU64::new(0),
            playback_result_generation: AtomicU64::new(0),
            hotkey_warning: Mutex::new(None),
            armed_hotkeys: Mutex::new(Vec::new()),
            hotkey_gen: AtomicU64::new(0),
            hotkey_epoch: AtomicU64::new(0),
            hotkey_commit: Mutex::new(()),
            hotkeys_shutdown: AtomicBool::new(false),
            hotkey_conflicts_warned: Mutex::new(std::collections::HashSet::new()),
            main_hotkey_suspend: AtomicU64::new(0),
            state_listener: Mutex::new(None),
        });
        *lock(&inner.me) = Arc::downgrade(&inner);
        if !defer_main_hotkeys {
            inner.register_main_hotkeys();
        }
        Self { inner }
    }

    // ---------- state accessors (Slint glue) ----------

    pub fn host(&self) -> &Arc<dyn PlatformHost> {
        &self.inner.host
    }

    pub fn settings(&self) -> Settings {
        self.inner.settings()
    }

    /// Replace settings live (settings dialog Apply): pushes the new
    /// snapshot into a running engine and re-registers the main hotkeys
    /// (the specified settings dialog reloads hotkeys on OK). Does NOT persist —
    /// call [`RecorderApp::save_settings`] like the specified `Settings.Save`.
    pub fn set_settings(&self, settings: Settings) {
        *lock(&self.inner.settings) = settings;
        if let Some(engine) = self.inner.engine() {
            engine.set_settings(self.inner.settings());
        }
        // C# the specification: settings changes are
        // applied as UnregisterHotKeys() + RegisterHotKeys(). During
        // recording the armed set is the record chords (abort/pause) —
        // cycling mains here would unregister them; C# keeps every
        // hotkey dead for the whole RecordForm session and re-arms on
        // stop, which `finish_recording` already does.
        // A live playback owns the chord slots (abort/pause/step or a
        // WAIT FOR USER resume chord) — cycling mains here would
        // unregister the engine's hotkeys. Unreachable in C# (the
        // settings dialog is modal over a hidden main window) but
        // guard anyway for queued UiRequest paths.
        if !self.inner.is_recording()
            && !self.inner.record_start_in_progress()
            && !self.is_playing()
        {
            self.inner.clear_armed_hotkeys();
            self.inner.register_main_hotkeys();
        }
        self.inner.notify();
    }

    /// Push a settings snapshot WITHOUT the unregister/register hotkey
    /// cycle — for paths where the armed set is already correct (e.g.
    /// `playback_finished` restoring `NumberOfPlaybacks` right after
    /// `finish_playback` re-armed the mains; cycling again would needlessly
    /// respawn the macOS event tap).
    pub fn push_settings_no_hotkeys(&self, settings: Settings) {
        *lock(&self.inner.settings) = settings;
        if let Some(engine) = self.inner.engine() {
            engine.set_settings(self.inner.settings());
        }
        self.inner.notify();
    }

    /// Persist settings through `settings_store::save_settings`.
    /// U6: the error is returned (and logged) so dialog callers can
    /// tell the user and keep the dialog open instead of closing as
    /// if saved; the specified `Settings` setters throw on registry
    /// failure (w9-exceptions F2), and the port's never-crash policy
    /// keeps it non-fatal but visible.
    pub fn save_settings(&self) -> std::io::Result<()> {
        let result = openrecorder_engine::save_settings(&self.inner.settings());
        if let Err(e) = &result {
            openrecorder_engine::err_line!("openrecorder: cannot persist settings: {e}");
        }
        result
    }

    /// Run `f` against the command collection (read or mutate).
    pub fn with_collection<R>(&self, f: impl FnOnce(&MacroCommandsCollection) -> R) -> R {
        self.inner.with_collection(f)
    }

    pub fn with_collection_mut<R>(&self, f: impl FnOnce(&mut MacroCommandsCollection) -> R) -> R {
        self.inner.with_collection_mut(f)
    }

    pub fn command_count(&self) -> usize {
        self.inner.with_collection(|c| c.len())
    }

    pub fn playback_state(&self) -> PlaybackStripState {
        lock(&self.inner.playback_state).clone()
    }

    /// Whether the playback strip should be shown — mirrors the
    /// `!Settings.HidePlayWnd` gating plus the finished/`Current`-mode
    /// auto-close and a user-initiated Close.
    pub fn playback_strip_visible(&self) -> bool {
        let st = lock(&self.inner.playback_state);
        st.visible
            && !self.inner.close_playback_strip.load(Ordering::SeqCst)
            && !self.inner.playback_strip_dismissed.load(Ordering::SeqCst)
    }

    /// Take-and-clear the "close the playback strip" request
    /// (`AutoCloseAfterPlayback` for `PlayMode::Current` /
    /// `PlayAllThenRecord`).
    pub fn take_close_playback_strip(&self) -> bool {
        self.inner
            .close_playback_strip
            .swap(false, Ordering::SeqCst)
    }

    pub fn record_state(&self) -> RecordStripState {
        *lock(&self.inner.record_state)
    }

    /// `StatusBarText`.
    pub fn status_text(&self) -> String {
        lock(&self.inner.status).clone()
    }

    /// `IsVisible` — false while recording, playing, or while a
    /// capture picker holds the `HideMacroRecorder` state.
    pub fn main_window_visible(&self) -> bool {
        self.inner.main_window_visible.load(Ordering::SeqCst)
            && !self.inner.dialog_hidden_main.load(Ordering::SeqCst)
    }

    /// `UnregisterHotKeys()` — drops every registered hotkey. Public for
    /// the modal suspend the specified performs around
    /// `OpenSelectedItemForEditing` and `SettingsForm`
    ///. Prefer the depth-counted
    /// [`RecorderApp::suspend_main_hotkeys_pub`] for dialog pairing.
    pub fn unregister_all_hotkeys(&self) {
        self.inner.clear_armed_hotkeys();
    }

    /// `RegisterHotKeys()` — re-arms the main hotkeys (refused under
    /// a modal suspend or over a live recording, whose stop/pause
    /// pair owns the slots until the finish tail).
    pub fn register_main_hotkeys_pub(&self) {
        self.inner.register_main_hotkeys();
    }

    /// Depth-counted `UnregisterHotKeys()` for modal dialogs — pair
    /// with [`RecorderApp::resume_main_hotkeys_pub`] on EVERY close
    /// path. While the depth is >0 [`Inner::register_main_hotkeys`]
    /// refuses to re-arm, so playback/recording finish paths stay dead
    /// like the specified `ShowDialog` window.
    pub fn suspend_main_hotkeys_pub(&self) {
        self.inner.suspend_main_hotkeys();
    }

    /// `RegisterHotKeys()` counterpart — re-arms only when the last
    /// suspend resolves. Safe on paths that never suspended.
    pub fn resume_main_hotkeys_pub(&self) -> bool {
        self.inner.resume_main_hotkeys()
    }

    /// Force the suspend depth to 0 and arm the mains — the startup
    /// gate (`release_main_window`) runs before any dialog exists.
    pub fn reset_main_hotkey_suspend_pub(&self) {
        self.inner.reset_main_hotkey_suspend();
    }

    /// `true` while a modal suspend holds the main hotkeys down —
    /// `sync_settings` consults this to skip the
    /// unregister/register cycle mid-dialog.
    pub fn main_hotkeys_suspended_pub(&self) -> bool {
        self.inner.main_hotkeys_suspended()
    }

    /// Arm `AutoCloseAfterPlayback` for the startup autoplay
    /// (`_bAutoPlayAlreadyLaunched` seen by `Replay()`). One-shot —
    /// consumed by `finish_playback`.
    pub fn arm_autoplay_playback(&self) {
        self.inner
            .autoplay_playback_armed
            .store(true, Ordering::SeqCst);
    }

    /// `PlaybackForm.StopPlayback`: `(Settings.AutoCloseShellOpen &&
    /// Environment.GetCommandLineArgs().Length > 1) ||
    /// AutoCloseAfterPlayback` closes the strip. Only the args half is a
    /// startup constant — `Length > 1` is true when ANY command-line
    /// argument was passed; the setting is read live in `finish_playback`.
    pub fn set_launched_with_args(&self, launched: bool) {
        self.inner
            .launched_with_args
            .store(launched, Ordering::SeqCst);
    }

    /// Shell-side override for the `MainForm.Show()`/`Hide()` flag —
    /// the playback-finished tail needs it for the specified
    /// `if (!_bAutoClose) Show()` quirk where a manual play under `/c`
    /// leaves the main window hidden even though playback ended.
    pub fn set_main_window_visible(&self, visible: bool) {
        self.inner
            .main_window_visible
            .store(visible, Ordering::SeqCst);
    }

    /// `WinApi.HideMacroRecorder`/`ShowMacroRecorder` — toggles the
    /// dialog-capture hide independent of record/play visibility.
    pub fn set_dialog_main_hidden(&self, hidden: bool) {
        self.inner
            .dialog_hidden_main
            .store(hidden, Ordering::SeqCst);
    }

    /// Whether the record strip should be shown: recording && !SpyMode
    /// — except a SpyMode session whose abort-rec chord never armed
    /// (unbound in Settings, or registration refused because another
    /// app holds it; that failure is silent for this chord). SpyMode
    /// also hides the main window and the RECORD key only
    /// pause-toggles, so without the strip such a session would have
    /// no stop path at all. The strip returns as the fallback stop
    /// control; a normally-armed SpyMode session stays hidden.
    pub fn record_strip_visible(&self) -> bool {
        if !self.inner.is_recording() {
            return false;
        }
        if !self.inner.settings().spy_mode {
            return true;
        }
        // Mid-start the abort chord hasn't registered yet — don't
        // flash the strip for a session that is about to arm it.
        if self.inner.record_start_in_progress() {
            return false;
        }
        !lock(&self.inner.armed_hotkeys)
            .iter()
            .any(|(a, _, _, _)| *a == HotkeyAction::AbortRecording)
    }

    pub fn is_recording(&self) -> bool {
        self.inner.is_recording()
    }

    /// `_engine != null && !_engine.IsStopped` — playback in progress
    /// (paused counts as in progress, like the specified).
    pub fn is_playing(&self) -> bool {
        self.inner
            .engine()
            .map(|e| !e.is_stopped())
            .unwrap_or(false)
    }

    /// Merge mode of the live recording session, `None` when idle —
    /// the shell needs it to tell a Replace session (recorder
    /// collection intentionally cleared at start, document stale)
    /// from Append/InsertAtCursor (collection mirrors the document).
    pub fn recording_mode(&self) -> Option<RecordMergeMode> {
        if self.inner.is_recording() {
            Some(*lock(&self.inner.record_mode))
        } else {
            None
        }
    }

    /// Latest latched merge — tests/back-compat view; the shell tick
    /// drains the whole queue via [`RecorderApp::take_record_merges`].
    pub fn last_record_merge(&self) -> Option<RecordMergeInfo> {
        lock(&self.inner.last_record_merge).last().cloned()
    }

    /// Drain every latched record merge in finish order — the shell
    /// tick adopts each into the document (dirty + one undo entry
    /// per session), mirroring [`RecorderApp::take_playback_results`].
    pub fn take_record_merges(&self) -> Vec<RecordMergeInfo> {
        std::mem::take(&mut *lock(&self.inner.last_record_merge))
    }

    /// Latest latched finish — tests/back-compat view; the shell tick
    /// drains the whole queue via [`RecorderApp::take_playback_results`].
    pub fn last_playback_result(&self) -> Option<PlaybackResult> {
        lock(&self.inner.last_playback_result).last().copied()
    }

    /// Drain every latched finish in order — each is handled exactly
    /// once by the shell tick (take-and-clear like
    /// `take_record_merges`).
    pub fn take_playback_results(&self) -> Vec<PlaybackResult> {
        std::mem::take(&mut *lock(&self.inner.last_playback_result))
    }

    /// `RegisterHotkeyWarn` failure text, if any — take-and-clear.
    pub fn take_hotkey_warning(&self) -> Option<String> {
        lock(&self.inner.hotkey_warning).take()
    }

    /// Set/replace the state-change listener (Slint refresh hook).
    pub fn set_state_listener(&self, listener: impl Fn() + Send + Sync + 'static) {
        *lock(&self.inner.state_listener) = Some(Arc::new(listener));
    }

    /// Queue a [`UiRequest`] from a non-UI thread (handoff monitor).
    pub(crate) fn queue_ui_request(&self, request: UiRequest) {
        lock(&self.inner.ui_requests).push(request);
        self.inner.notify();
    }

    /// Drain pending [`UiRequest`]s — call from the UI event loop (e.g. a
    /// Slint timer). `RunOnUiThread` actions should be executed; the
    /// dialog requests answered via their `reply` sender.
    pub fn take_ui_requests(&self) -> Vec<UiRequest> {
        self.take_ui_requests_presented(true)
    }

    /// [`Self::take_ui_requests`] for a shell whose window is not
    /// currently presented: launched minimized or behind a startup
    /// gate, minimized/hidden again after having been shown, or
    /// covered by a modal dialog. While `window_presented` is
    /// false, backend warnings stay queued in the host instead of
    /// popping a floating dialog with no window context (or
    /// stacking over the modal): the stderr line was already
    /// logged when the warning was raised, and the first drain
    /// after the window is presented again surfaces the queued
    /// warnings once, in raise order, as bounded escaped lines
    /// (capped per drain with an omitted-count summary; the
    /// seen-set below is only touched on that drain). Playback UI
    /// requests and the live-recording portal error still drain —
    /// those belong to a run the user started.
    pub fn take_ui_requests_presented(&self, window_presented: bool) -> Vec<UiRequest> {
        // Surface one-time backend degradation warnings (Wayland
        // portal consent denial / session loss / hotkey bind
        // failure): stderr-only left GUI users with silently
        // no-op input/capture/hotkeys. Dialog + status, once per
        // distinct warning.
        let mut warnings = if window_presented {
            self.inner.host.take_backend_warnings()
        } else {
            Vec::new()
        };
        if self.inner.is_recording() {
            let tap_error = lock(&self.inner.input_tap)
                .as_ref()
                .and_then(|tap| tap.portal_recording_error());
            if let Some(text) = tap_error {
                if !self
                    .inner
                    .portal_recording_warned
                    .swap(true, Ordering::SeqCst)
                {
                    warnings.push(text);
                }
            }
        } else {
            self.inner
                .portal_recording_warned
                .store(false, Ordering::SeqCst);
        }
        if !warnings.is_empty() {
            let mut seen = lock(&self.inner.seen_backend_warnings);
            let mut requests = lock(&self.inner.ui_requests);
            // Bounded escaped lines only: the dialog and the status
            // line both show the rendered text, never the verbatim
            // warning (see `backend_warning_dialog_texts`).
            for text in backend_warning_dialog_texts(warnings, &mut seen) {
                self.inner.set_status(text.clone());
                requests.push(UiRequest::ShowMessageTitled {
                    text,
                    title: "Warning".to_string(),
                });
            }
        }
        std::mem::take(&mut *lock(&self.inner.ui_requests))
    }

    /// `FormClosing`: stop playback and any live input tap, release all
    /// hotkeys.
    pub fn shutdown(&self) {
        // Invalidate every arming generation FIRST: a queued
        // pause/record press dispatching during the stop below
        // must not restart playback or a recording session. The
        // second clear drops anything the finish handlers
        // re-armed while stopping. The shutdown latch lands
        // first so a registration still in flight rolls back
        // instead of arming a chord on the exiting app.
        self.inner.hotkeys_shutdown.store(true, Ordering::SeqCst);
        self.inner.clear_armed_hotkeys();
        if let Some(engine) = self.inner.engine() {
            engine.stop();
        }
        if let Some(mut tap) = lock(&self.inner.input_tap).take() {
            tap.stop();
        }
        self.inner.clear_armed_hotkeys();
        self.inner.notify();
    }

    // ================= recording =================

    /// Test seam — see `Inner::fail_next_tap_start`.
    #[cfg(test)]
    pub(crate) fn fail_next_record_tap_start(&self) {
        self.inner.fail_next_tap_start.store(true, Ordering::SeqCst);
    }

    /// Test seam — see `Inner::fail_next_recorder_start`.
    #[cfg(test)]
    pub(crate) fn fail_next_recorder_start(&self) {
        self.inner
            .fail_next_recorder_start
            .store(true, Ordering::SeqCst);
    }

    /// `BeginRecording(RecordMode.Replace)` — the RECORD button / hotkey.
    pub fn record_start_replace(&self) -> RecordStartOutcome {
        self.inner
            .record_start_pub(RecordMergeMode::Replace, None, None)
    }

    /// `record_start(mode, at_index)` — generic entry; `Replace` with
    /// `at_index: None` may return [`RecordStartOutcome::AwaitingConfirmation`].
    pub fn record_start(
        &self,
        mode: RecordMergeMode,
        at_index: Option<usize>,
    ) -> RecordStartOutcome {
        self.inner.record_start_pub(mode, at_index, None)
    }

    /// `OnRecordAtCursorClick`: no selection falls back to Replace;
    /// otherwise InsertAtCursor anchored at the first selected index.
    pub fn record_at_cursor(&self, selected: &[usize]) {
        match selected.iter().copied().min() {
            None => {
                self.inner
                    .record_start_pub(RecordMergeMode::Replace, None, None);
            }
            Some(idx) => {
                self.inner
                    .record_start_pub(RecordMergeMode::InsertAtCursor, Some(idx), None);
            }
        }
    }

    /// `OnRecordAtEndClick` — Append mode.
    pub fn record_append(&self) -> RecordStartOutcome {
        self.inner
            .record_start_pub(RecordMergeMode::Append, None, None)
    }

    /// User confirmed the overwrite prompt. Refused (pending
    /// cleared) while a modal suspend is up or the press's arming
    /// generation is stale: a suspending modal that opened after
    /// the press — or while the prompt itself was up — may have
    /// changed the document, so the Yes must not overwrite whatever
    /// it leaves behind. The user can press RECORD again once the
    /// modal closes.
    pub fn confirm_record_start(&self) -> RecordStartOutcome {
        let pending = lock(&self.inner.pending_record_confirm).take();
        match pending {
            Some((mode, at, gen)) => {
                if self.inner.main_hotkeys_suspended()
                    || gen.is_some_and(|g| {
                        !self
                            .inner
                            .hotkey_dispatch_live(HotkeyAction::RecordToggle, g)
                    })
                {
                    return RecordStartOutcome::Failed;
                }
                self.inner.begin_recording(mode, at)
            }
            None => RecordStartOutcome::AlreadyRecording,
        }
    }

    /// Whether a queued [`UiRequest::ConfirmRecordOverwrite`] may
    /// show its prompt now. The pending confirm must be the one this
    /// request raised (an inline-resolved or superseded request
    /// no-ops without touching a fresher press's pending), and its
    /// arming generation must still be live with no modal suspend
    /// up — otherwise the request drops and clears its own pending,
    /// exactly like a queued STEP request behind a suspend. A modal
    /// that opened and closed before the drain also drops it: the
    /// resume re-armed under a fresh generation, and the document
    /// may have changed behind the modal.
    pub fn record_confirm_request_live(&self, gen: Option<u64>) -> bool {
        let live = !self.inner.main_hotkeys_suspended()
            && gen.is_none_or(|g| {
                self.inner
                    .hotkey_dispatch_live(HotkeyAction::RecordToggle, g)
            });
        let mut pending = lock(&self.inner.pending_record_confirm);
        match &*pending {
            Some((_, _, pending_gen)) if *pending_gen == gen => {
                if !live {
                    pending.take();
                }
                live
            }
            _ => false,
        }
    }

    /// User cancelled the overwrite prompt.
    pub fn cancel_record_start(&self) {
        lock(&self.inner.pending_record_confirm).take();
        self.inner.notify();
    }

    /// Whether a Replace-mode overwrite confirm is still pending.
    pub fn has_pending_record_confirm(&self) -> bool {
        lock(&self.inner.pending_record_confirm).is_some()
    }

    /// Feed a recorded key event — what a platform input backend (e.g. the
    /// macOS `MacInputRecorder` tap) calls for each `Key` event.
    pub fn record_key_event(&self, vk: i32, event: KeyboardEventType) {
        self.inner.record_key_event(vk, event);
    }

    /// Feed a recorded mouse move (`Recorder::on_mouse_move`).
    pub fn record_mouse_move(&self, x: i32, y: i32) {
        self.inner.record_mouse_move(x, y);
    }

    /// Feed a recorded mouse button event (`Recorder::on_mouse_button`).
    pub fn record_mouse_button(&self, x: i32, y: i32, code: MouseEventCodes) {
        self.inner.record_mouse_button(x, y, code);
    }

    /// Feed a recorded wheel scroll (`Recorder::on_mouse_wheel`).
    pub fn record_mouse_wheel(&self, x: i32, y: i32, scroll: WheelScroll) {
        self.inner.record_mouse_wheel(x, y, scroll);
    }

    /// Live view of commands recorded so far this session.
    pub fn recorded_commands(&self) -> usize {
        lock(&self.inner.recorder)
            .as_ref()
            .map(|r| r.command_count())
            .unwrap_or(0)
    }

    /// Record strip "Pause recording" button — `RecordForm.TogglePause`:
    /// pause trims MOUSE clicks, resume does not.
    pub fn record_strip_pause_toggle(&self) {
        self.inner.record_pause_toggle(false, None);
    }

    /// RecordKey while recording — `_hkPause_Pressed` /
    /// `ToggleRecordingPause`: pause trims the KEY event instead.
    /// (Also reachable via the registered hotkey; exposed for UI glue.)
    pub fn record_pause_toggle_hotkey(&self) {
        self.inner.record_pause_toggle(true, None);
    }

    /// Record strip "Stop recording" button — `tbtnStop_MouseUp`:
    /// hooks off, `RemoveLastMouseClicks`, then `StopRecording`.
    pub fn record_stop_from_strip(&self) {
        self.inner
            .finish_recording_trimmed_pub(StopTrim::MouseClicks);
    }

    /// Abort-rec hotkey path (`_hkAbort_Pressed`): hooks off,
    /// `RemoveLastKeyEvent`, then `StopRecording`. The registered hotkey
    /// calls this internally; exposed for UI glue compatibility.
    pub fn record_stop_from_hotkey(&self) {
        self.inner.finish_recording_abort_pub(None);
    }

    /// OS close request on the record strip window (Alt+F4 / WM
    /// close — reachable once the strip holds focus, e.g. after a
    /// Pause click on Linux). The strip has no close button, but
    /// letting the window hide on its own would strand the session:
    /// recording continues with the main window hidden and the
    /// shell tick's shown-latch never re-shows the strip, leaving
    /// no stop control. Closing the strip is a stop path, so finish
    /// the session like Stop. Returns whether the window may hide —
    /// `false` while a session is live or still starting (a close
    /// landing mid-start is a no-op in the finish path, and hiding
    /// then would strand the newborn session the same way; the
    /// recorder slot is not stored yet at that point, so
    /// `is_recording` alone would wrongly allow the hide).
    pub fn record_strip_close_requested(&self) -> bool {
        self.inner
            .finish_recording_trimmed_pub(StopTrim::WindowClose);
        !self.inner.is_recording() && !self.inner.record_start_in_progress()
    }

    // ================= playback =================

    /// PLAY button / PLAY menu — `StartPlayback(_commands,
    /// Settings.NumberOfPlaybacks, PlayMode.All)`.
    pub fn play_all(&self) {
        self.inner.play_all_inner();
    }

    /// "Play X times..." — same as Play All with an explicit count
    /// (0 = infinite; negative rejected like the specified prompt).
    pub fn play_x_times(&self, plays: i32) {
        self.inner.play_x_times_inner(plays);
    }

    /// `OnPlaySelectionClick` — selected rows in ascending index order.
    pub fn play_selection(&self, selected: &[usize]) {
        self.inner.play_selection_inner(selected);
    }

    /// `OnPlayFromCursorClick` — `Skip(first selected index, or 1)`.
    pub fn play_from_cursor(&self, selected: &[usize]) {
        self.inner.play_from_cursor_inner(selected);
    }

    /// `OnPlayToCursorClick` — `Take(cursor)` inclusive; cursor defaults
    /// to the last command.
    pub fn play_to_cursor(&self, selected: &[usize]) {
        self.inner.play_to_cursor_inner(selected);
    }

    /// `OnPlayAtCursorClick` / step-by-step hotkey — plays ONLY the first
    /// selected command once (`PlaybackModes.Current`).
    pub fn play_at_cursor(&self, selected: &[usize]) {
        self.inner.play_at_cursor_inner(selected);
    }

    /// Service a queued [`UiRequest::StepPlayback`] on the UI thread.
    /// The press was validated at dispatch, but the queue drain can
    /// land after a modal suspend (or a recording/playback start, a
    /// settings re-arm, shutdown) tore that arming down — re-validate
    /// the generation at the act, like `play_hotkey` does, and drop
    /// the stale request instead of playing behind the dialog. A
    /// modal that opened AND closed before the drain also drops it:
    /// the resume re-armed under a fresh generation, matching a
    /// queued PLAY/RECORD dispatch that only runs after the re-arm.
    /// Returns whether the request was still live (and so played,
    /// subject to the usual empty-document/transport guards).
    pub fn play_at_cursor_from_step_request(&self, gen: u64, selected: &[usize]) -> bool {
        if !self
            .inner
            .hotkey_dispatch_live(HotkeyAction::StepPlayback, gen)
        {
            return false;
        }
        self.inner.play_at_cursor_inner(selected);
        true
    }

    /// Degenerate empty-slice playback — `PrepareCollectionForPlayback`
    /// yields an empty `cmdCollection` for empty selections and
    /// out-of-range cursor positions; `Replay()` still opens the
    /// `PlaybackForm`, `StartPlayback` runs the instant finish, and the
    /// strip stays in "Stopped." unless `AutoCloseAfterPlayback` armed
    /// (Current / HidePlayWnd / autoplay). `is_current` maps to
    /// `PlaybackModes.Current` (autoclose + the `+1` tail index).
    pub fn play_empty_slice(&self, start_index: usize, is_current: bool) {
        let mode = if is_current {
            PlayMode::Current
        } else {
            PlayMode::Selection
        };
        // C# never overrides `NumberOfPlaybacks` for these modes either.
        let plays = self.settings().number_of_playbacks;
        self.inner
            .start_playback(mode, plays, Vec::new(), start_index);
    }

    /// `OnPlayThenRecordClick` — play all, then record (Append) when
    /// playback finishes.
    pub fn play_all_then_record(&self) {
        self.inner.play_all_then_record_inner();
    }

    /// Playback strip pause/play button — `tbtnPlayPause_Click` ->
    /// `PauseResume` (restarts after finish, like the specified).
    pub fn play_pause_toggle(&self) {
        self.inner.play_pause_toggle_inner();
    }

    /// Playback strip abort button — `_engine.Stop()`.
    pub fn play_stop(&self) {
        self.inner.play_stop_inner();
    }

    /// Playback strip Close button — `tbtnExit_Click` -> `Owner.
    /// BringToFront()` + `Close()`. `PlaybackForm_FormClosing`
    /// unregisters the playback hotkeys and fires `PlaybackFinished`
    /// (the deferred tail when playback already finished); `play_stop`
    /// covers a still-running engine (its `Finished` event then sees
    /// `playback_strip_dismissed` and runs the tail immediately).
    ///
    /// Order matters: `play_stop` FIRST so a still-running worker's
    /// `Finished` sees `dismissed` and runs the tail directly, while an
    /// already-finished worker leaves `pending_playback_finish` for the
    /// drain. Running the drain before the stop would fire the tail
    /// while a restarted worker is still injecting input — and the
    /// worker's own `Finished` would run it again.
    pub fn playback_strip_close(&self) {
        self.inner
            .playback_strip_dismissed
            .store(true, Ordering::SeqCst);
        // Invalidate the playback chords BEFORE the stop: a pause
        // press queued in the backend while the strip was up must
        // not dispatch after the stop and restart the macro the
        // user just closed (the button guard above cannot see the
        // hotkey callback). The finish tail's own unregister is
        // then a no-op; a stopped strip that stays open keeps its
        // chords and Play-again.
        if let Some(engine) = self.inner.engine() {
            engine.unregister_playback_hotkeys();
        }
        self.play_stop();
        self.inner.run_pending_playback_finish();
    }

    /// OS close request on the playback strip window (Alt+F4 / WM
    /// close — reachable once the strip holds focus, e.g. after a
    /// Pause click on Linux). The strip's own Close button runs
    /// [`Self::playback_strip_close`], but letting the window hide
    /// on its own would strand the run: playback continues (or
    /// stays paused / in WAIT FOR USER) with the main window
    /// hidden and the shell tick's shown-latch never re-shows the
    /// strip, leaving no stop/pause control. Closing the strip is
    /// the Close button, so stop playback the same way. Returns
    /// whether the window may hide — `false` while a start is
    /// still in flight (stopping then is unreliable and hiding
    /// would strand the newborn run; the strip stays up and the
    /// user can close/stop again), including a start that began
    /// while this close was stopping the previous run.
    pub fn playback_strip_close_requested(&self) -> bool {
        if self.inner.playback_start_in_progress() {
            return false;
        }
        self.playback_strip_close();
        !self.inner.playback_start_in_progress()
    }
}

impl Default for RecorderApp {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openrecorder_engine::backends::MockHost;
    use openrecorder_engine::commands::input::{DelayCommand, KeyboardCommand};
    use openrecorder_engine::{MacroCommand, MouseEventCodes};
    use std::time::{Duration, Instant};

    fn shared(cmd: impl MacroCommand + 'static) -> SharedCommand {
        Arc::new(Mutex::new(cmd))
    }

    fn key_cmd(vk: i32) -> SharedCommand {
        shared(KeyboardCommand {
            key_code: vk,
            key_event_type: KeyboardEventType::KeyDown,
        })
    }

    fn delay_cmd(ms: i32) -> SharedCommand {
        shared(DelayCommand {
            pause_in_milliseconds: ms,
            randomize: false,
            randomize_milliseconds: 0,
        })
    }

    fn test_app() -> (RecorderApp, Arc<MockHost>) {
        let mut host = MockHost::new();
        host.hotkey_registration_ok = true;
        host.watch_supported = true;
        let host: Arc<MockHost> = Arc::new(host);
        let dyn_host: Arc<dyn PlatformHost> = host.clone();
        (RecorderApp::with_host(dyn_host, Settings::default()), host)
    }

    fn wait_for(mut cond: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if cond() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    }

    #[test]
    fn queued_step_request_drops_behind_modal_suspend() {
        // STEP is the one main hotkey whose dispatch only QUEUES a
        // UiRequest (the selection lives UI-side); PLAY/RECORD act
        // synchronously and re-validate their arming generation at
        // the act. A STEP press queued before a modal suspend
        // (Settings/edit/Welcome) must therefore re-validate when
        // the shell services it, or it plays the selected command
        // behind the dialog that opened after the press.
        let (app, host) = test_app();
        app.with_collection_mut(|c| {
            c.add(key_cmd(0x41));
            c.add(key_cmd(0x42));
        });
        let step_vk = Settings::default().step_by_step_play_key;
        let drain_step_gens = |app: &RecorderApp| -> Vec<u64> {
            app.take_ui_requests()
                .into_iter()
                .filter_map(|req| match req {
                    UiRequest::StepPlayback { gen } => Some(gen),
                    _ => None,
                })
                .collect()
        };
        let service_and_close = |app: &RecorderApp, gen: u64| {
            assert!(
                app.play_at_cursor_from_step_request(gen, &[0]),
                "live STEP request was dropped"
            );
            assert!(wait_for(|| app.playback_state().finished));
            app.playback_strip_close();
            assert!(wait_for(|| app.main_window_visible()));
            assert_eq!(app.take_playback_results().len(), 1);
        };

        // No modal: press -> drain -> service plays the one command.
        assert!(host.press_registered_hotkey(step_vk));
        let gens = drain_step_gens(&app);
        assert_eq!(gens.len(), 1);
        service_and_close(&app, gens[0]);

        // Press queued, then a (nested) modal suspend lands before
        // the drain: servicing behind the modal — or after only the
        // first resume — drops it; nothing plays.
        assert!(host.press_registered_hotkey(step_vk));
        app.suspend_main_hotkeys_pub();
        app.suspend_main_hotkeys_pub();
        let gens = drain_step_gens(&app);
        assert_eq!(gens.len(), 1);
        assert!(
            !app.play_at_cursor_from_step_request(gens[0], &[0]),
            "queued STEP serviced behind a modal suspend"
        );
        assert!(app.resume_main_hotkeys_pub());
        assert!(
            !app.play_at_cursor_from_step_request(gens[0], &[0]),
            "queued STEP serviced with a modal suspend still outstanding"
        );
        assert!(!app.is_playing());
        assert!(app.take_playback_results().is_empty());
        assert!(app.resume_main_hotkeys_pub());

        // A modal that opens AND closes before the service also
        // drops the queued press (the resume re-armed under a fresh
        // generation, like a queued PLAY dispatch after a re-arm) —
        // it must not fire late against a possibly-edited document.
        assert!(host.press_registered_hotkey(step_vk));
        app.suspend_main_hotkeys_pub();
        assert!(app.resume_main_hotkeys_pub());
        let gens = drain_step_gens(&app);
        assert_eq!(gens.len(), 1);
        assert!(
            !app.play_at_cursor_from_step_request(gens[0], &[0]),
            "queued STEP serviced after its arming was torn down and re-armed"
        );
        assert!(!app.is_playing());
        assert!(app.take_playback_results().is_empty());

        // A fresh press after the modal closes plays as before.
        assert!(host.press_registered_hotkey(step_vk));
        let gens = drain_step_gens(&app);
        assert_eq!(gens.len(), 1);
        service_and_close(&app, gens[0]);
    }

    #[test]
    fn queued_record_overwrite_confirm_drops_behind_modal_suspend() {
        // RECORD over a non-empty document only QUEUES the overwrite
        // prompt; a suspending modal (Settings/edit/Welcome) opening
        // before the shell drains it must not let the prompt show or
        // act behind the dialog — the document may change there, so
        // the queued press drops like a queued STEP request instead
        // of overwriting whatever the modal leaves behind.
        let (app, host) = test_app();
        app.with_collection_mut(|c| c.add(key_cmd(0x41)));
        let record_vk = Settings::default().record_key;
        let drain_confirm_gens = |app: &RecorderApp| -> Vec<Option<u64>> {
            app.take_ui_requests()
                .into_iter()
                .filter_map(|req| match req {
                    UiRequest::ConfirmRecordOverwrite { gen } => Some(gen),
                    _ => None,
                })
                .collect()
        };

        // Press queued, then a nested modal suspend lands before the
        // drain: the prompt must not show behind the modal, nor after
        // only the first resume; the pending confirm is dropped.
        assert!(host.press_registered_hotkey(record_vk));
        assert!(app.has_pending_record_confirm());
        app.suspend_main_hotkeys_pub();
        app.suspend_main_hotkeys_pub();
        let gens = drain_confirm_gens(&app);
        assert_eq!(gens.len(), 1);
        assert!(
            !app.record_confirm_request_live(gens[0]),
            "queued overwrite prompt serviced behind a modal suspend"
        );
        assert!(!app.has_pending_record_confirm());
        assert!(app.resume_main_hotkeys_pub());
        assert!(!app.record_confirm_request_live(gens[0]));
        assert_ne!(app.confirm_record_start(), RecordStartOutcome::Started);
        assert!(!app.is_recording());
        assert_eq!(app.command_count(), 1, "document overwritten behind modal");
        assert!(app.resume_main_hotkeys_pub());

        // A modal that opens AND closes before the drain also drops
        // the queued press (fresh arming generation on resume).
        assert!(host.press_registered_hotkey(record_vk));
        app.suspend_main_hotkeys_pub();
        assert!(app.resume_main_hotkeys_pub());
        let gens = drain_confirm_gens(&app);
        assert_eq!(gens.len(), 1);
        assert!(
            !app.record_confirm_request_live(gens[0]),
            "queued overwrite prompt serviced after its arming was re-armed"
        );
        assert!(!app.is_recording());
        assert_eq!(app.command_count(), 1);

        // A stale request draining alongside a fresh press must not
        // clear the fresh press's pending confirm.
        assert!(host.press_registered_hotkey(record_vk));
        app.suspend_main_hotkeys_pub();
        assert!(app.resume_main_hotkeys_pub());
        assert!(host.press_registered_hotkey(record_vk));
        let gens = drain_confirm_gens(&app);
        assert_eq!(gens.len(), 2);
        assert!(!app.record_confirm_request_live(gens[0]));
        assert!(
            app.record_confirm_request_live(gens[1]),
            "fresh overwrite prompt dropped with the stale one"
        );
        assert!(app.has_pending_record_confirm());

        // Reverse order: the prompt is up (request live) and a
        // suspending modal opens before the answer — a Yes then must
        // not start recording behind the modal.
        app.suspend_main_hotkeys_pub();
        assert_ne!(
            app.confirm_record_start(),
            RecordStartOutcome::Started,
            "overwrite confirm acted behind a modal suspend"
        );
        assert!(!app.is_recording());
        assert_eq!(app.command_count(), 1, "document overwritten behind modal");
        assert!(app.resume_main_hotkeys_pub());

        // A fresh press with no modal prompts and records as before.
        assert!(host.press_registered_hotkey(record_vk));
        let gens = drain_confirm_gens(&app);
        assert_eq!(gens.len(), 1);
        assert!(app.record_confirm_request_live(gens[0]));
        assert_eq!(app.confirm_record_start(), RecordStartOutcome::Started);
        assert!(app.is_recording());
        app.record_stop_from_strip();
        assert_eq!(app.command_count(), 0);
    }

    #[test]
    fn modal_suspend_depth_counts_and_blocks_rearm() {
        let (app, host) = test_app();
        // PLAY hotkey = Ctrl+P (vk 0x50) — armed by `with_host`.
        let play_vk = Settings::default().pause_play_key;
        assert!(host.press_registered_hotkey(play_vk));

        // Nested suspends (SettingsForm over an edit dialog) stack —
        // the mains must stay dead until the LAST resume.
        app.suspend_main_hotkeys_pub();
        app.suspend_main_hotkeys_pub();
        assert!(app.main_hotkeys_suspended_pub());
        // The unconditional re-arm sites (playback/recording finish,
        // `register_main_hotkeys_pub`) must not resurrect mid-dialog.
        app.register_main_hotkeys_pub();
        assert!(!host.press_registered_hotkey(play_vk));

        assert!(app.resume_main_hotkeys_pub());
        assert!(app.main_hotkeys_suspended_pub());
        assert!(!host.press_registered_hotkey(play_vk));

        assert!(app.resume_main_hotkeys_pub());
        assert!(!app.main_hotkeys_suspended_pub());
        assert!(host.press_registered_hotkey(play_vk));

        // A stray resume at depth 0 is a no-op — it can't steal a
        // suspend belonging to a still-open dialog.
        assert!(!app.resume_main_hotkeys_pub());
        assert!(!app.main_hotkeys_suspended_pub());
        app.suspend_main_hotkeys_pub();
        assert!(app.resume_main_hotkeys_pub());
        assert!(!app.main_hotkeys_suspended_pub());
    }

    #[test]
    fn modal_suspend_overtaking_in_flight_registration_rolls_it_back() {
        // Registration is not instantaneous on the real backends
        // (a queued pump/portal round-trip): a resume's PLAY grab
        // can still be in flight when the next modal suspends.
        // The suspend's unregister-all runs before that grab
        // lands, so without a rollback the late success arms
        // PLAY behind the dialog — pressing the chord the dialog
        // is capturing would play instead. The overtaken
        // registration must roll back, and the final resume must
        // still arm the mains.
        struct GateHost {
            inner: Arc<MockHost>,
            armed: AtomicBool,
            entered: Mutex<Option<mpsc::Sender<()>>>,
            release: Mutex<Option<mpsc::Receiver<()>>>,
        }
        impl PlatformHost for GateHost {
            fn try_register_hotkey(
                &self,
                vk: i32,
                mods: HotkeyModifiers,
                on_press: Box<dyn FnMut() + Send>,
            ) -> bool {
                // Grab first, then hold the reply: the OS chord is
                // ours while the caller still believes the
                // registration is undecided.
                let ok = self.inner.try_register_hotkey(vk, mods, on_press);
                if self.armed.swap(false, Ordering::SeqCst) {
                    if let Some(tx) = lock(&self.entered).take() {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = lock(&self.release).take() {
                        let _ = rx.recv();
                    }
                }
                ok
            }
            fn unregister_hotkey(&self, vk: i32, mods: HotkeyModifiers) {
                self.inner.unregister_hotkey(vk, mods);
            }
            fn unregister_hotkeys(&self) {
                self.inner.unregister_hotkeys();
            }
        }

        let mut platform = MockHost::new();
        platform.hotkey_registration_ok = true;
        let mock = Arc::new(platform);
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let gate = Arc::new(GateHost {
            inner: mock.clone(),
            armed: AtomicBool::new(false),
            entered: Mutex::new(Some(entered_tx)),
            release: Mutex::new(Some(release_rx)),
        });
        let dyn_host: Arc<dyn PlatformHost> = gate.clone();
        let app = RecorderApp::with_host(dyn_host, Settings::default());
        let play_vk = Settings::default().pause_play_key;

        app.suspend_main_hotkeys_pub();
        gate.armed.store(true, Ordering::SeqCst);
        let resume_app = app.clone();
        let resume = std::thread::spawn(move || resume_app.resume_main_hotkeys_pub());
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("resume registration must reach the gate");
        // The next modal suspends while PLAY's registration is
        // still in flight, then the grab's reply lands.
        app.suspend_main_hotkeys_pub();
        release_tx.send(()).unwrap();
        assert!(resume.join().unwrap());
        assert!(app.main_hotkeys_suspended_pub());
        assert!(
            !mock.press_registered_hotkey(play_vk),
            "overtaken registration armed PLAY behind the modal"
        );
        // The last resume arms the mains as usual.
        assert!(app.resume_main_hotkeys_pub());
        assert!(mock.press_registered_hotkey(play_vk));
    }

    #[test]
    fn modal_suspend_during_wait_blocks_tail_rearm_until_resume() {
        // A modal dialog (Settings / edit form) suspends every chord
        // while WAIT FOR USER holds playback: the wait bracket already
        // dropped the playback chords, and the modal suspend owns the
        // slots until it closes. The wait ending under the modal must
        // not re-arm the abort/pause chords in its resume tail — a
        // press there would pause/abort (or restart a stopped run)
        // from behind the modal, and the chord the dialog is capturing
        // would never reach it. The last modal resume re-arms the
        // playback chords for the still-live run (the mains stay down
        // while playback owns the slots; the finish tail restores
        // them).
        let (app, host) = test_app();
        let abort_vk = Settings::default().abort_play_key;
        app.with_collection_mut(|c| {
            // Hotkey-mode wait with a 1.5 s timeout: the modal suspend
            // drops the wait's own resume chord along with every other
            // OS chord, so the timeout is what ends the wait under it.
            for cmd in mcr::parse_commands("WAIT FOR USER : 88 : 3 : 0 : 1500\n").unwrap() {
                c.add(cmd);
            }
            c.add(delay_cmd(4000));
        });
        app.play_all();
        assert!(wait_for(|| {
            app.inner.engine().is_some_and(|e| e.waiting_for_user())
        }));
        // Modal opens mid-wait; the wait then times out under it
        // (the mock clock only moves when advanced).
        app.suspend_main_hotkeys_pub();
        host.advance_tick_ms(2000);
        assert!(wait_for(|| {
            app.inner
                .engine()
                .is_some_and(|e| !e.waiting_for_user() && !e.is_stopped())
        }));
        // Give the resume tail its chance to (wrongly) re-arm, then
        // prove the abort chord is still dead under the modal.
        std::thread::sleep(Duration::from_millis(300));
        assert!(
            !host.press_registered_hotkey(abort_vk),
            "playback abort chord re-armed under a modal suspend"
        );
        assert!(app.is_playing(), "run must survive the modal suspend");
        // Last modal resume: playback chords come back for the live
        // run — the abort chord now stops it.
        assert!(app.resume_main_hotkeys_pub());
        assert!(
            host.press_registered_hotkey(abort_vk),
            "playback abort chord not re-armed on modal resume"
        );
        assert!(wait_for(|| app.playback_state().finished));
        app.playback_strip_close();
        assert!(wait_for(|| app.main_window_visible()));
    }

    #[test]
    fn modal_suspend_during_recording_restores_record_chords_on_resume() {
        // A modal dialog suspending every chord mid-recording owns
        // the chord slots until it closes: the stop/pause chords stay
        // dead under it, and the LAST resume owes the RECORDING chords
        // back — not the mains. Arming the mains there would leave
        // the stop chord dead for the rest of the session while PLAY
        // / STEP sit live over the recording strip.
        let (app, host) = test_app();
        let s = Settings::default();
        assert_eq!(app.record_start_replace(), RecordStartOutcome::Started);
        // Nested modals open mid-recording.
        app.suspend_main_hotkeys_pub();
        app.suspend_main_hotkeys_pub();
        for vk in [
            s.abort_rec_key,
            s.record_key,
            s.pause_play_key,
            s.step_by_step_play_key,
        ] {
            assert!(
                !host.press_registered_hotkey(vk),
                "chord {vk:#x} live under a modal suspend during recording"
            );
        }
        assert!(app.is_recording(), "session must survive the suspend");
        // First resume: one suspend still outstanding, still dead.
        assert!(app.resume_main_hotkeys_pub());
        assert!(!host.press_registered_hotkey(s.abort_rec_key));
        assert!(!host.press_registered_hotkey(s.record_key));
        // Last resume: recording chords back, mains stay down.
        assert!(app.resume_main_hotkeys_pub());
        assert!(
            !host.press_registered_hotkey(s.pause_play_key),
            "PLAY armed mid-recording on modal resume"
        );
        assert!(
            !host.press_registered_hotkey(s.step_by_step_play_key),
            "STEP armed mid-recording on modal resume"
        );
        assert!(
            host.press_registered_hotkey(s.record_key),
            "pause chord not re-armed on modal resume"
        );
        assert!(app.record_state().paused);
        assert!(host.press_registered_hotkey(s.record_key));
        assert!(!app.record_state().paused);
        assert!(
            host.press_registered_hotkey(s.abort_rec_key),
            "stop chord not re-armed on modal resume"
        );
        assert!(!app.is_recording());
        // Finish tail restored the mains (empty collection: PLAY is
        // armed but starts nothing).
        assert!(host.press_registered_hotkey(s.pause_play_key));
        assert!(!app.is_playing());
    }

    #[test]
    fn recording_started_under_modal_suspend_arms_no_chords_until_resume() {
        // A recording started while a modal suspend is up (queued
        // request / confirmed overwrite behind a dialog) must not arm
        // its stop/pause chords under the dialog — a press there
        // would stop/pause from behind the modal and steal the chord
        // it is capturing. The last resume arms the recording chords
        // for the still-live session instead of the mains.
        let (app, host) = test_app();
        let s = Settings::default();
        app.suspend_main_hotkeys_pub();
        assert_eq!(app.record_start_replace(), RecordStartOutcome::Started);
        for vk in [
            s.abort_rec_key,
            s.record_key,
            s.pause_play_key,
            s.step_by_step_play_key,
        ] {
            assert!(
                !host.press_registered_hotkey(vk),
                "chord {vk:#x} armed under a modal suspend at record start"
            );
        }
        assert!(app.is_recording());
        assert!(app.resume_main_hotkeys_pub());
        assert!(
            !host.press_registered_hotkey(s.pause_play_key),
            "PLAY armed mid-recording on modal resume"
        );
        assert!(
            !host.press_registered_hotkey(s.step_by_step_play_key),
            "STEP armed mid-recording on modal resume"
        );
        assert!(
            host.press_registered_hotkey(s.abort_rec_key),
            "stop chord not armed on modal resume"
        );
        assert!(!app.is_recording());
        assert!(host.press_registered_hotkey(s.pause_play_key));
        assert!(!app.is_playing());
    }

    #[test]
    fn recording_stopped_under_modal_suspend_leaves_mains_to_resume() {
        // Pin: a session that ends under a modal suspend must not
        // resurrect anything — the finish tail's main re-arm is
        // refused, the stop chord stays dead after the resume (no
        // session to stop), and the last resume owes the mains.
        let (app, host) = test_app();
        let s = Settings::default();
        assert_eq!(app.record_start_replace(), RecordStartOutcome::Started);
        app.suspend_main_hotkeys_pub();
        app.record_stop_from_strip();
        assert!(!app.is_recording());
        for vk in [
            s.abort_rec_key,
            s.record_key,
            s.pause_play_key,
            s.step_by_step_play_key,
        ] {
            assert!(
                !host.press_registered_hotkey(vk),
                "chord {vk:#x} resurrected by a finish under a modal suspend"
            );
        }
        assert!(app.resume_main_hotkeys_pub());
        assert!(
            !host.press_registered_hotkey(s.abort_rec_key),
            "stop chord resurrected after the session already ended"
        );
        assert!(host.press_registered_hotkey(s.pause_play_key));
        assert!(!app.is_playing());
    }

    #[test]
    fn record_stop_merges_commands_into_collection() {
        let (app, _host) = test_app();
        assert_eq!(app.record_start_replace(), RecordStartOutcome::Started);
        assert!(app.is_recording());
        assert!(!app.main_window_visible());
        assert!(app.record_strip_visible());
        app.record_key_event(0x41, KeyboardEventType::KeyDown);
        app.record_key_event(0x41, KeyboardEventType::KeyUp);
        app.record_stop_from_strip();
        assert!(!app.is_recording());
        assert_eq!(app.command_count(), 2);
        assert_eq!(app.status_text(), "Recorded 2 commands");
        assert!(app.main_window_visible());
        assert!(!app.record_strip_visible());
        assert!(!app.record_state().paused);
    }

    #[test]
    fn record_strip_os_close_stops_recording_and_allows_hide() {
        // The strip has no close button, but the OS can still close
        // its window (Alt+F4 / WM close once the strip holds focus,
        // e.g. after clicking Pause on Linux). Without a close
        // handler the window hid while the session kept recording
        // with the main window hidden and no stop control left —
        // the shell tick's shown-latch never re-showed the strip.
        // Closing the strip must finish the session exactly like
        // Stop; a bare close keeps the recorded tail as-is.
        let (app, _host) = test_app();
        // A close landing while a start is still in flight (recorder
        // slot not stored yet) must keep the window shown.
        app.inner.with_record_starting(|| {
            assert!(!app.record_strip_close_requested());
        });
        assert!(app.take_record_merges().is_empty());
        assert_eq!(app.record_start_replace(), RecordStartOutcome::Started);
        app.record_key_event(0x41, KeyboardEventType::KeyDown);
        app.record_key_event(0x41, KeyboardEventType::KeyUp);
        assert!(app.record_strip_close_requested());
        assert!(!app.is_recording());
        assert!(app.main_window_visible());
        assert!(!app.record_strip_visible());
        assert_eq!(app.command_count(), 2);
        let merges = app.take_record_merges();
        assert_eq!(merges.len(), 1);
        assert_eq!(merges[0].recorded_count, 2);

        // A close request with no live session (stale, after Stop)
        // still allows the hide and latches no merge.
        assert!(app.record_strip_close_requested());
        assert!(app.take_record_merges().is_empty());

        // Paused sessions close-stop too.
        assert_eq!(app.record_append(), RecordStartOutcome::Started);
        app.record_strip_pause_toggle();
        assert!(app.record_state().paused);
        assert!(app.record_strip_close_requested());
        assert!(!app.is_recording());
        assert!(app.main_window_visible());
    }

    #[test]
    fn record_strip_alt_f4_close_trims_the_close_chord() {
        // Alt+F4 on the focused strip is recorded before the close
        // request arrives (the input tap sees it like any other
        // key). Merging it verbatim would end the macro with an
        // unmatched Alt+F4 press, closing the foreground window
        // at playback — the close path trims that identified
        // chord. A balanced Alt+F4 tap recorded earlier is
        // genuine content and survives a later bare close.
        let (app, _host) = test_app();
        assert_eq!(app.record_start_replace(), RecordStartOutcome::Started);
        app.record_key_event(0x41, KeyboardEventType::KeyDown);
        app.record_key_event(0x41, KeyboardEventType::KeyUp);
        // The close chord: presses recorded, releases gated by
        // the stop the close request triggers.
        app.record_key_event(0xA4, KeyboardEventType::KeyDown);
        app.record_key_event(0x73, KeyboardEventType::KeyDown);
        assert!(app.record_strip_close_requested());
        assert!(!app.is_recording());
        assert_eq!(app.command_count(), 2, "only the genuine A tap remains");
        let merges = app.take_record_merges();
        assert_eq!(merges.len(), 1);
        assert_eq!(merges[0].recorded_count, 2);

        // Balanced genuine Alt+F4 tap, then a bare close: kept.
        assert_eq!(app.record_append(), RecordStartOutcome::Started);
        app.record_key_event(0xA4, KeyboardEventType::KeyDown);
        app.record_key_event(0x73, KeyboardEventType::KeyDown);
        app.record_key_event(0x73, KeyboardEventType::KeyUp);
        app.record_key_event(0xA4, KeyboardEventType::KeyUp);
        assert!(app.record_strip_close_requested());
        assert_eq!(app.command_count(), 6, "balanced Alt+F4 tap is genuine");
    }

    #[test]
    fn hotkey_actions_ignored_while_record_start_in_progress() {
        // AL17 (DOC-17): the recording chords arm BEFORE the platform
        // input tap installs (macOS tap setup takes ~5 s). A chord
        // pressed in that window must be ignored, not queued against
        // the newborn session — an abort would merge 0 commands over
        // the cleared Replace doc, a RECORD press would pause-toggle a
        // session that hasn't recorded anything yet. `with_record_starting`
        // stands in for the start critical section here (tap install
        // included); the mock fires the chords synchronously.
        let (app, host) = test_app();
        assert_eq!(app.record_start_replace(), RecordStartOutcome::Started);
        assert!(app.is_recording());
        let abort_vk = Settings::default().abort_rec_key;
        let record_vk = Settings::default().record_key;
        app.inner.with_record_starting(|| {
            assert!(host.press_registered_hotkey(abort_vk));
            assert!(app.is_recording());
            assert_eq!(app.command_count(), 0);
            assert!(host.press_registered_hotkey(record_vk));
            assert!(app.is_recording());
            assert!(!app.record_state().paused);
        });
        // Control: once the start section has closed, the same chords
        // act — RECORD pauses/resumes, abort finishes the session.
        assert!(host.press_registered_hotkey(record_vk));
        assert!(app.record_state().paused);
        assert!(host.press_registered_hotkey(record_vk));
        assert!(!app.record_state().paused);
        assert!(host.press_registered_hotkey(abort_vk));
        assert!(!app.is_recording());
    }

    #[test]
    fn replace_record_appends_after_mid_record_load() {
        // W9-N1: `RecordForm.StopRecording` -> `BulkAddCommands(..,
        // RecordAt == -1)` appends the recorded commands at
        // `Items.Count` — a `LoadFile` during the session repopulates
        // `Items` and its rows must SURVIVE the stop merge. This implementation
        // used to clear+add for Replace, silently dropping them.
        let (app, _host) = test_app();
        assert_eq!(app.record_start_replace(), RecordStartOutcome::Started);
        // Simulate `ShowMe`/`LoadFile` mid-record: the document (and
        // `sync_recorder_collection`) pushes the loaded rows in while
        // the session is live.
        app.with_collection_mut(|c| {
            c.add(key_cmd(0x20)); // "loaded file" command
            c.add(delay_cmd(5));
        });
        app.record_key_event(0x41, KeyboardEventType::KeyDown);
        app.record_key_event(0x41, KeyboardEventType::KeyUp);
        app.record_stop_from_strip();
        // Loaded rows first, recorded commands appended after — never
        // dropped.
        assert_eq!(app.command_count(), 4);
        let vks: Vec<i32> = app.with_collection(|c| {
            c.commands()
                .iter()
                .map(|cmd| {
                    cmd.lock()
                        .unwrap()
                        .keyboard_key_info()
                        .map(|(vk, _)| vk)
                        .unwrap_or(-1)
                })
                .collect()
        });
        // key_cmd(0x20) -> 0x20, delay -> -1, recorded keydown/keyup ->
        // 0x41 each (keyup may be trimmed; assert prefix + tail).
        assert_eq!(vks[0], 0x20);
        assert_eq!(vks[1], -1);
        assert!(vks.iter().skip(2).all(|&v| v == 0x41 || v == -1));
        let merge = app.last_record_merge().unwrap();
        // `LogAction(AddCommands, index = Items.Count)` — the
        // append point, not 0.
        assert_eq!(merge.undo_index, 2);
        assert_eq!(merge.recorded_count, 2);
    }

    #[test]
    fn two_record_finishes_before_one_tick_queue_both_merges() {
        // Residual #6: `last_record_merge` was a single slot — a
        // second session finishing before the shell tick drained the
        // first merge overwrote it, losing the first session's undo
        // entry (playback results already queue for the same reason:
        // hotkey callbacks can restart inside a finish, C# couldn't
        // interleave on its UI thread).
        let (app, _host) = test_app();
        assert_eq!(app.record_start_replace(), RecordStartOutcome::Started);
        app.record_key_event(0x41, KeyboardEventType::KeyDown);
        app.record_key_event(0x41, KeyboardEventType::KeyUp);
        app.record_stop_from_strip();
        // No tick drains the first merge before session two finishes.
        assert_eq!(app.record_append(), RecordStartOutcome::Started);
        app.record_key_event(0x42, KeyboardEventType::KeyDown);
        app.record_key_event(0x42, KeyboardEventType::KeyUp);
        app.record_stop_from_strip();

        let merges = app.take_record_merges();
        assert_eq!(merges.len(), 2, "both sessions' undo entries survive");
        assert_eq!(merges[0].mode, RecordMergeMode::Replace);
        assert_eq!(merges[0].undo_index, 0);
        assert_eq!(merges[0].recorded_count, 2);
        // First snapshot is the collection as session one left it —
        // adopting the live collection here would double-apply
        // session two.
        assert_eq!(merges[0].merged.len(), 2);
        assert_eq!(merges[1].mode, RecordMergeMode::Append);
        assert_eq!(merges[1].undo_index, 2);
        assert_eq!(merges[1].recorded_count, 2);
        assert_eq!(merges[1].merged.len(), 4);
        assert!(app.take_record_merges().is_empty());
    }

    #[test]
    fn record_replace_over_nonempty_awaits_confirmation() {
        let (app, _host) = test_app();
        app.with_collection_mut(|c| {
            c.add(key_cmd(0x20));
        });
        assert_eq!(
            app.record_start_replace(),
            RecordStartOutcome::AwaitingConfirmation
        );
        assert!(!app.is_recording());
        assert_eq!(app.confirm_record_start(), RecordStartOutcome::Started);
        assert!(app.is_recording());
        app.record_stop_from_strip();
        // Replace mode: old command gone even with an empty recording.
        assert_eq!(app.command_count(), 0);
    }

    #[test]
    fn cancel_record_start_aborts_prompt() {
        let (app, _host) = test_app();
        app.with_collection_mut(|c| {
            c.add(key_cmd(0x20));
        });
        assert_eq!(
            app.record_start_replace(),
            RecordStartOutcome::AwaitingConfirmation
        );
        app.cancel_record_start();
        assert!(!app.is_recording());
        // Confirm after cancel is a no-op.
        assert_eq!(
            app.confirm_record_start(),
            RecordStartOutcome::AlreadyRecording
        );
    }

    #[test]
    fn hide_recording_confirmation_skips_prompt() {
        let mut host = MockHost::new();
        host.hotkey_registration_ok = true;
        let host: Arc<MockHost> = Arc::new(host);
        let dyn_host: Arc<dyn PlatformHost> = host.clone();
        let settings = Settings {
            hide_recording_confirmation: true,
            ..Default::default()
        };
        let app = RecorderApp::with_host(dyn_host, settings);
        app.with_collection_mut(|c| {
            c.add(key_cmd(0x20));
        });
        assert_eq!(app.record_start_replace(), RecordStartOutcome::Started);
        app.record_stop_from_strip();
    }

    #[test]
    fn append_mode_adds_to_existing() {
        let (app, _host) = test_app();
        app.with_collection_mut(|c| {
            c.add(key_cmd(0x20));
        });
        assert_eq!(app.record_append(), RecordStartOutcome::Started);
        app.record_key_event(0x41, KeyboardEventType::KeyDown);
        app.record_stop_from_strip();
        assert_eq!(app.command_count(), 2);
        let merge = app.last_record_merge().unwrap();
        assert!(merge.undo_description.contains("append"));
        assert_eq!(merge.undo_index, 1);
    }

    #[test]
    fn record_at_cursor_inserts_after_selection() {
        let (app, _host) = test_app();
        app.with_collection_mut(|c| {
            c.add(key_cmd(0x20));
            c.add(key_cmd(0x21));
        });
        // No selection -> Replace fallback (clears the list) — and Replace
        // over a non-empty list asks for confirmation first.
        app.record_at_cursor(&[]);
        assert_eq!(app.confirm_record_start(), RecordStartOutcome::Started);
        assert!(app.is_recording());
        app.record_stop_from_strip();
        assert_eq!(app.command_count(), 0);

        app.with_collection_mut(|c| {
            c.add(key_cmd(0x20));
            c.add(key_cmd(0x21));
        });
        app.record_at_cursor(&[0]);
        assert!(app.is_recording());
        app.record_key_event(0x41, KeyboardEventType::KeyDown);
        app.record_stop_from_strip();
        assert_eq!(app.command_count(), 3);
        // Inserted after index 0 -> the new key event (vk 0x41) sits at 1.
        let info = app.with_collection(|c| {
            c.get(1)
                .unwrap()
                .lock()
                .unwrap()
                .keyboard_key_info()
                .unwrap()
        });
        assert_eq!(info, (0x41, KeyboardEventType::KeyDown));
    }

    #[test]
    fn pause_toggle_hotkey_trims_key_event() {
        let (app, _host) = test_app();
        app.record_start_replace();
        // Genuine pair first: with only the trigger chord in the
        // list the trimmer's specified `len <= 2` guard leaves it
        // whole, so the chord alone never exercised the trim.
        app.record_key_event(0x41, KeyboardEventType::KeyDown);
        app.record_key_event(0x41, KeyboardEventType::KeyUp);
        app.record_key_event(0x11, KeyboardEventType::KeyDown); // Ctrl-ish
        app.record_key_event(0x52, KeyboardEventType::KeyDown); // R-ish
        app.record_pause_toggle_hotkey();
        assert!(app.record_state().paused);
        assert_eq!(app.record_state().pause_button_text(), "Resume recording");
        // Events while paused are dropped.
        app.record_key_event(0x42, KeyboardEventType::KeyDown);
        app.record_pause_toggle_hotkey();
        assert!(!app.record_state().paused);
        app.record_stop_from_strip();
        // The pause hotkey's own chord was trimmed whole (key and
        // modifier down), the paused event never landed, and no
        // holder was left unmatched for stop to pair: exactly the
        // genuine pair remains.
        let keys = app.with_collection(|c| {
            c.commands()
                .iter()
                .filter_map(|cmd| cmd.lock().unwrap().keyboard_key_info())
                .collect::<Vec<_>>()
        });
        assert_eq!(
            keys,
            vec![
                (0x41, KeyboardEventType::KeyDown),
                (0x41, KeyboardEventType::KeyUp),
            ]
        );
        assert_eq!(app.command_count(), 2);
    }

    #[test]
    fn pause_toggle_trim_uses_armed_chord_after_settings_change() {
        // `set_settings` mid-recording swaps the snapshot without
        // cycling the session's chords, so the pause chord that
        // actually fires (and whose keystrokes were recorded) is
        // the one armed at session start. The pause trim must key
        // on that armed chord, not the new settings chord:
        // trimming by the new value left the real trigger
        // keystrokes in the macro (and could eat a genuine press
        // of the new chord instead).
        let (app, _host) = test_app();
        app.record_start_replace();
        app.record_key_event(0x41, KeyboardEventType::KeyDown);
        app.record_key_event(0x41, KeyboardEventType::KeyUp);
        // Move the RECORD chord (default Ctrl+R) to Ctrl+T while
        // the session is live; Ctrl+R stays the armed pause chord.
        let mut settings = Settings::default();
        settings.record_key = 0x54; // T
        app.set_settings(settings);
        // The armed chord fires: its keystrokes land in the list,
        // then the pause toggle trims them.
        app.record_key_event(0x11, KeyboardEventType::KeyDown); // Ctrl
        app.record_key_event(0x52, KeyboardEventType::KeyDown); // R
        app.record_pause_toggle_hotkey();
        assert!(app.record_state().paused);
        app.record_pause_toggle_hotkey();
        assert!(!app.record_state().paused);
        app.record_stop_from_strip();
        let keys = app.with_collection(|c| {
            c.commands()
                .iter()
                .filter_map(|cmd| cmd.lock().unwrap().keyboard_key_info())
                .collect::<Vec<_>>()
        });
        assert_eq!(
            keys,
            vec![
                (0x41, KeyboardEventType::KeyDown),
                (0x41, KeyboardEventType::KeyUp),
            ],
            "armed pause chord keystrokes survived the trim"
        );
    }

    #[test]
    fn strip_pause_toggle_trims_mouse_clicks() {
        let (app, _host) = test_app();
        app.record_start_replace();
        app.record_mouse_button(5, 5, MouseEventCodes::LeftButtonDown);
        app.record_mouse_button(5, 5, MouseEventCodes::LeftButtonUp);
        app.record_strip_pause_toggle();
        assert!(app.record_state().paused);
        app.record_strip_pause_toggle();
        assert!(!app.record_state().paused);
        app.record_stop_from_strip();
        // The trailing click pair was trimmed on pause; count is small.
        assert!(app.command_count() <= 2);
    }

    #[test]
    fn abort_rec_hotkey_stops_and_trims() {
        let (app, host) = test_app();
        app.record_start_replace();
        app.record_key_event(0x41, KeyboardEventType::KeyDown);
        // AbortRecKey default: Ctrl+Q (vk 0x51).
        assert!(host.press_registered_hotkey(0x51));
        assert!(!app.is_recording());
        assert!(app.main_window_visible());
        // Hotkey's own key event trimmed -> the fed keydown may remain.
        assert!(app.command_count() <= 1);
    }

    #[test]
    fn record_hotkey_toggles_pause_and_stop_recording() {
        let (app, host) = test_app();
        // RecordKey default: Ctrl+R (vk 0x52) — registered at build.
        app.with_collection_mut(|c| {
            c.add(delay_cmd(50));
        });
        // Not recording -> hotkey starts Replace recording; non-empty list
        // + no HideRecordingConfirmation -> AwaitingConfirmation instead.
        // Use an empty collection for the toggle test.
        let (app2, host2) = test_app();
        let _ = (app, host);
        assert!(host2.press_registered_hotkey(0x52));
        assert!(app2.is_recording());
        // Second press would toggle pause — but MockHost hotkeys are
        // one-shot (removed on fire), so drive the same path directly.
        app2.record_key_event(0x41, KeyboardEventType::KeyDown);
        app2.record_pause_toggle_hotkey();
        assert!(app2.record_state().paused);
        app2.record_stop_from_hotkey();
        assert!(!app2.is_recording());
    }

    #[test]
    fn queued_record_hotkey_dispatch_after_stop_does_not_start_new_session() {
        // The RecordKey chord is re-armed with a different meaning
        // across the session boundary (main RECORD vs recording
        // pause-toggle). A pause-toggle press accepted while
        // recording whose dispatch was queued past the stop
        // teardown reached `record_hotkey` with no session live
        // and STARTED a new recording. Same for a queued PLAY /
        // abort-recording press dispatching after its arming was
        // torn down (modal suspend, playback start).
        let (app, host) = test_app();
        // Start directly: the mock keeps a chord in-flight during
        // its own dispatch, so starting via the RECORD press would
        // block re-arming RecordKey as the pause chord (a real
        // backend unregisters it first inside the same callback).
        app.record_start_replace();
        assert!(app.is_recording());
        let mut queued = host
            .take_queued_hotkey_callback(0x52)
            .expect("record pause chord armed");
        app.record_stop_from_hotkey();
        assert!(!app.is_recording());
        queued();
        assert!(
            !app.is_recording(),
            "queued record pause-toggle started a new session after stop"
        );
        // Positive control: the freshly re-armed main RECORD chord
        // still starts a session.
        assert!(host.press_registered_hotkey(0x52));
        assert!(app.is_recording());
        app.record_stop_from_hotkey();
        assert!(!app.is_recording());
    }

    #[test]
    fn queued_pause_hotkey_dispatch_after_finish_does_not_restart() {
        // A pause press accepted while the macro was running whose
        // dispatch was queued past the natural finish must not
        // restart the completed run: the press meant "pause", and
        // on an autoclose finish (Current mode) the strip is
        // already closing, so the restart would replay invisibly
        // under the restored main window. The finish therefore
        // invalidates the playback chords before the Finished
        // handlers run; the stopped strip that stays open re-arms
        // them in its handler, so a FRESH press after the finish
        // keeps the specified Play-again restart.
        // Arm 1: stopped strip stays open (Play All).
        let (app, host) = test_app();
        app.with_collection_mut(|c| {
            c.add(delay_cmd(300));
            c.add(key_cmd(0x41));
        });
        app.play_all();
        std::thread::sleep(Duration::from_millis(60)); // inside the delay
        let mut queued_pause = host
            .take_queued_hotkey_callback(0x50)
            .expect("pause chord armed");
        assert!(wait_for(|| app.playback_state().finished));
        assert!(app.playback_strip_visible());
        queued_pause();
        std::thread::sleep(Duration::from_millis(150));
        let restarted_by_queued = app.is_playing();
        app.playback_strip_close();
        assert!(
            !restarted_by_queued,
            "queued pause press restarted the finished macro"
        );

        // Arm 2: autoclose finish (Current mode).
        let (app, host) = test_app();
        app.with_collection_mut(|c| {
            c.add(delay_cmd(300));
            c.add(key_cmd(0x41));
        });
        app.play_at_cursor(&[0]);
        std::thread::sleep(Duration::from_millis(60));
        let mut queued_pause = host
            .take_queued_hotkey_callback(0x50)
            .expect("pause chord armed");
        assert!(wait_for(|| app.playback_state().finished));
        assert!(wait_for(|| app.main_window_visible()));
        queued_pause();
        std::thread::sleep(Duration::from_millis(150));
        let restarted_after_autoclose = app.is_playing();
        app.play_stop();
        assert!(
            !restarted_after_autoclose,
            "queued pause press restarted after autoclose finish"
        );

        // Positive control: a fresh pause press on the stopped
        // strip that stays open still restarts (Play-again).
        let (app, host) = test_app();
        app.with_collection_mut(|c| {
            c.add(delay_cmd(300));
            c.add(key_cmd(0x41));
        });
        app.play_all();
        assert!(wait_for(|| app.playback_state().finished));
        assert!(app.playback_strip_visible());
        assert!(host.press_registered_hotkey(0x50));
        assert!(
            wait_for(|| app.is_playing()),
            "fresh pause press no longer restarts the stopped strip"
        );
        app.playback_strip_close();
        assert!(wait_for(|| !app.is_playing()));
    }

    #[test]
    fn stop_while_paused_keeps_last_recorded_commands() {
        // Abort hotkey while paused: the gate is closed, so the abort
        // chord never entered the list — the finish trim must not eat
        // the last genuine key event instead. The 0x41 holder was
        // still down when the pause landed, so stop pairs it with a
        // synthesized release rather than ending the macro on an
        // orphan down; nothing genuine is removed.
        let (app, _host) = test_app();
        app.record_start_replace();
        app.record_key_event(0x41, KeyboardEventType::KeyDown);
        app.record_key_event(0x42, KeyboardEventType::KeyDown);
        app.record_key_event(0x42, KeyboardEventType::KeyUp);
        app.record_strip_pause_toggle();
        assert!(app.record_state().paused);
        app.record_stop_from_hotkey();
        assert!(!app.is_recording());
        let keys = app.with_collection(|c| {
            c.commands()
                .iter()
                .filter_map(|cmd| cmd.lock().unwrap().keyboard_key_info())
                .collect::<Vec<_>>()
        });
        assert_eq!(
            keys,
            vec![
                (0x41, KeyboardEventType::KeyDown),
                (0x42, KeyboardEventType::KeyDown),
                (0x42, KeyboardEventType::KeyUp),
                (0x41, KeyboardEventType::KeyUp),
            ]
        );
        assert_eq!(app.command_count(), 4);

        // Strip Stop while paused: same for the mouse-click trim —
        // the stop click was gated off, the recorded click pair
        // stays, and the pause-held 0x41 pairs at stop as above.
        let (app, _host) = test_app();
        app.record_start_replace();
        app.record_key_event(0x41, KeyboardEventType::KeyDown);
        app.record_mouse_button(5, 5, MouseEventCodes::LeftButtonDown);
        app.record_mouse_button(5, 5, MouseEventCodes::LeftButtonUp);
        app.record_pause_toggle_hotkey();
        assert!(app.record_state().paused);
        app.record_stop_from_strip();
        assert!(!app.is_recording());
        let (keys, codes) = app.with_collection(|c| {
            let mut keys = Vec::new();
            let mut codes = Vec::new();
            for cmd in c.commands() {
                let g = cmd.lock().unwrap();
                if let Some(k) = g.keyboard_key_info() {
                    keys.push(k);
                }
                if let Some(code) = g.mouse_event_code() {
                    codes.push(code);
                }
            }
            (keys, codes)
        });
        assert_eq!(
            keys,
            vec![
                (0x41, KeyboardEventType::KeyDown),
                (0x41, KeyboardEventType::KeyUp),
            ]
        );
        assert_eq!(
            codes,
            vec![
                MouseEventCodes::LeftButtonDown,
                MouseEventCodes::LeftButtonUp,
            ]
        );
        assert_eq!(app.command_count(), 4);
    }

    #[test]
    fn pending_overwrite_confirm_cleared_when_recording_starts() {
        // A queued overwrite prompt must not survive into a session
        // started another way — the dialog would pop mid-recording /
        // mid-playback and its own clicks would be recorded.
        let (app, _host) = test_app();
        app.with_collection_mut(|c| c.add(delay_cmd(10)));
        assert_eq!(
            app.record_start_replace(),
            RecordStartOutcome::AwaitingConfirmation
        );
        assert!(app.has_pending_record_confirm());
        assert_eq!(app.record_append(), RecordStartOutcome::Started);
        assert!(!app.has_pending_record_confirm());
        app.record_stop_from_strip();
        // Playback deliberately does NOT clear it: confirming during
        // playback must reach the veto (D1, pinned by
        // `confirm_record_start_blocked_by_live_playback`).
    }

    #[test]
    fn strip_stop_pause_ignored_while_record_start_in_progress() {
        // Strip buttons bypass the hotkey dispatch guard: while the
        // tap is still installing (portal consent / CGEventTap), a
        // Stop/Pause click must no-op instead of blocking on the
        // lifecycle mutex and then finishing the newborn session.
        let (app, _host) = test_app();
        app.record_start_replace();
        app.record_key_event(0x41, KeyboardEventType::KeyDown);
        app.inner.record_starting.store(1, Ordering::SeqCst);
        app.record_strip_pause_toggle();
        assert!(!app.record_state().paused);
        app.record_stop_from_strip();
        assert!(app.is_recording());
        app.inner.record_starting.store(0, Ordering::SeqCst);
        app.record_stop_from_strip();
        assert!(!app.is_recording());
    }

    #[test]
    fn play_emits_events_into_strip_state() {
        let (app, _host) = test_app();
        app.with_collection_mut(|c| {
            c.add(delay_cmd(30));
            c.add(key_cmd(0x41));
            c.add(key_cmd(0x42));
        });
        app.play_all();
        assert!(app.is_playing());
        assert!(!app.main_window_visible());
        let st = app.playback_state();
        assert!(st.status_text.starts_with("Playing..."));
        assert!(st.pause_enabled && st.abort_enabled);
        assert!(!st.exit_enabled);
        assert_eq!(st.play_count, "-");
        assert!(wait_for(|| app.playback_state().finished));
        let st = app.playback_state();
        assert_eq!(st.status_text, "Stopped.");
        assert!(st.finished && st.exit_enabled);
        assert!(!st.abort_enabled);
        // C# StopPlayback does NOT recompute lblPlayCount — it keeps the
        // last IterationChanged text ("1" for a single playback pass).
        assert_eq!(st.play_count, "1");
        // Progress: last in-range value was cur=1,total=3 -> 1*50/3+1 = 17;
        // cur=2 -> 34; cur=3 -> 51 > 50 -> unchanged.
        assert_eq!(st.progress_value, 34);
        // C# keeps the stopped strip open: the frmPlay_PlaybackFinished
        // tail (window re-show, hotkey restore, last-played snapshot) is
        // deferred to FormClosed — i.e. the strip's Close button.
        assert!(app.last_playback_result().is_none());
        assert!(!app.main_window_visible());
        app.playback_strip_close();
        assert!(app.last_playback_result().is_some());
        assert!(app.main_window_visible());
        assert_eq!(app.status_text(), "Playback finished");
        assert!(!app.is_playing());
    }

    #[test]
    fn play_pause_resume_via_strip() {
        let (app, _host) = test_app();
        app.with_collection_mut(|c| {
            c.add(delay_cmd(400));
            c.add(key_cmd(0x41));
        });
        app.play_all();
        std::thread::sleep(Duration::from_millis(60)); // inside the delay
        app.play_pause_toggle();
        assert!(app.inner.engine().unwrap().is_paused());
        // StatusChanged(PauseStatus) flowed into the strip.
        let st = app.playback_state();
        assert!(st.status_text.starts_with("Paused."));
        assert!(st.paused);
        app.play_pause_toggle();
        assert!(!app.inner.engine().unwrap().is_paused());
        app.play_stop();
        assert!(wait_for(|| app.playback_state().finished));
    }

    #[test]
    fn pause_play_hotkey_pauses_and_aborts() {
        let (app, host) = test_app();
        app.with_collection_mut(|c| {
            c.add(delay_cmd(400));
            c.add(key_cmd(0x41));
        });
        app.play_all();
        std::thread::sleep(Duration::from_millis(60));
        // PausePlayKey default: Ctrl+P (vk 0x50) — engine-registered.
        assert!(host.press_registered_hotkey(0x50));
        assert!(app.inner.engine().unwrap().is_paused());
        // MockHost hotkeys are one-shot; resume via the strip path.
        app.play_pause_toggle();
        assert!(!app.inner.engine().unwrap().is_paused());
        // AbortPlayKey default: Ctrl+Q (vk 0x51).
        assert!(host.press_registered_hotkey(0x51));
        assert!(wait_for(|| app.playback_state().finished));
    }

    #[test]
    fn playback_strip_close_stops_and_stays_hidden() {
        let (app, _host) = test_app();
        app.with_collection_mut(|c| {
            c.add(delay_cmd(400));
            c.add(key_cmd(0x41));
        });
        app.play_all();
        assert!(app.playback_strip_visible());
        app.playback_strip_close();
        // Engine stop -> Finished -> state.visible re-asserts true, but the
        // dismissed flag keeps the strip hidden (C# FormClosed disposes).
        assert!(wait_for(|| app.playback_state().finished));
        assert!(app.playback_state().visible);
        assert!(!app.playback_strip_visible());
        assert!(!app.is_playing());
        // The next playback clears the dismissal and shows the strip again.
        app.play_all();
        assert!(app.playback_strip_visible());
        assert!(wait_for(|| app.playback_state().finished));
    }

    #[test]
    fn playback_strip_pause_click_after_close_or_autoclose_does_not_restart() {
        // The strip window only hides on the next shell tick, so its
        // Pause/Play button stays clickable briefly after the Close
        // button (dismissed) or an AutoCloseAfterPlayback finish
        // (Current mode). A click in that window reached
        // `engine.pause_resume()` on the stopped engine and RESTARTED
        // the macro — with the strip already dismissed/auto-closed,
        // so it replayed invisibly under the restored main window
        // and main hotkeys, and the finish tail's single-shot latch
        // swallowed the restarted run's own tail. The specified
        // Play-again restart belongs only to the strip that stays
        // open in "Stopped.".
        // Arm 1: Close button during a live run.
        let (app, _host) = test_app();
        app.with_collection_mut(|c| {
            c.add(delay_cmd(400));
            c.add(key_cmd(0x41));
        });
        app.play_all();
        assert!(app.playback_strip_visible());
        app.playback_strip_close();
        assert!(wait_for(|| app.playback_state().finished));
        assert!(wait_for(|| app.main_window_visible()));
        assert!(!app.playback_strip_visible());
        app.play_pause_toggle();
        std::thread::sleep(Duration::from_millis(150));
        let restarted_after_close = app.is_playing();
        app.play_stop();
        assert!(wait_for(|| !app.is_playing()));
        assert!(
            !restarted_after_close,
            "pause click after strip Close restarted the macro"
        );
        assert!(!app.playback_strip_visible());
        assert!(app.main_window_visible());

        // Arm 2: AutoCloseAfterPlayback finish (Current mode).
        let (app, _host) = test_app();
        app.with_collection_mut(|c| {
            c.add(delay_cmd(400));
            c.add(key_cmd(0x41));
        });
        app.play_at_cursor(&[0]);
        assert!(wait_for(|| app.playback_state().finished));
        assert!(wait_for(|| app.main_window_visible()));
        assert!(!app.playback_strip_visible());
        app.play_pause_toggle();
        std::thread::sleep(Duration::from_millis(150));
        let restarted_after_autoclose = app.is_playing();
        app.play_stop();
        assert!(wait_for(|| !app.is_playing()));
        assert!(
            !restarted_after_autoclose,
            "pause click after autoclose finish restarted the macro"
        );
        assert!(!app.playback_strip_visible());

        // Positive control: the stopped strip that stays open keeps
        // its specified Play-again restart.
        let (app, _host) = test_app();
        app.with_collection_mut(|c| {
            c.add(delay_cmd(400));
            c.add(key_cmd(0x41));
        });
        app.play_all();
        app.play_stop();
        assert!(wait_for(|| app.playback_state().finished));
        assert!(app.playback_strip_visible());
        app.play_pause_toggle();
        assert!(
            wait_for(|| app.is_playing()),
            "stopped-open strip Play-again no longer restarts"
        );
        app.playback_strip_close();
        assert!(wait_for(|| !app.is_playing()));
    }

    #[test]
    fn playback_strip_os_close_stops_playback_and_allows_hide() {
        // The strip's Close button stops playback, but an OS close
        // (Alt+F4 / WM close once the strip holds focus, e.g.
        // after clicking Pause on Linux) had no handler: the
        // window hid while the run continued — or stayed paused /
        // in WAIT FOR USER — with the main window hidden and no
        // stop control left, because the shell tick's shown-latch
        // never re-shows the strip. Closing the strip must stop
        // playback exactly like the Close button.
        let (app, _host) = test_app();
        app.with_collection_mut(|c| {
            c.add(delay_cmd(400));
            c.add(key_cmd(0x41));
        });
        // A close landing while a start is still in flight must
        // keep the window shown and stop nothing.
        app.inner.with_playback_starting(|| {
            assert!(!app.playback_strip_close_requested());
        });
        assert!(!app.is_playing());

        // Live run: close stops it and may hide at once; the
        // finish tail restores the main window.
        app.play_all();
        assert!(app.playback_strip_visible());
        assert!(app.playback_strip_close_requested());
        assert!(!app.playback_strip_visible());
        assert!(wait_for(|| app.playback_state().finished));
        assert!(wait_for(|| app.main_window_visible()));
        assert!(app.last_playback_result().is_some());
        assert!(!app.is_playing());

        // A close request with no live run (stale, after the
        // finish) still allows the hide.
        assert!(app.playback_strip_close_requested());

        // Paused run: close-stop finishes it too (the parked
        // worker must not strand the strip/main window).
        app.play_all();
        std::thread::sleep(Duration::from_millis(60)); // inside the delay
        app.play_pause_toggle();
        assert!(app.inner.engine().unwrap().is_paused());
        assert!(app.playback_strip_close_requested());
        assert!(wait_for(|| app.playback_state().finished));
        assert!(wait_for(|| app.main_window_visible()));
        assert!(!app.is_playing());

        // WAIT FOR USER: pause is disabled in the wait, so the
        // OS close is a real exit path — it must end the wait.
        app.with_collection_mut(|c| {
            c.clear();
            for cmd in mcr::parse_commands("WAIT FOR USER : 88 : 3 : 1 : 0\n").unwrap() {
                c.add(cmd);
            }
        });
        app.play_all();
        assert!(wait_for(|| {
            app.inner.engine().is_some_and(|e| e.waiting_for_user())
        }));
        assert!(app.playback_strip_close_requested());
        assert!(wait_for(|| app.playback_state().finished));
        assert!(wait_for(|| app.main_window_visible()));
        assert!(!app.is_playing());
    }

    #[test]
    fn play_at_cursor_plays_single_command() {
        let (app, _host) = test_app();
        app.with_collection_mut(|c| {
            c.add(key_cmd(0x41));
            c.add(key_cmd(0x42));
            c.add(key_cmd(0x43));
        });
        app.play_at_cursor(&[1]);
        assert!(wait_for(|| app.playback_state().finished));
        let result = app.last_playback_result().unwrap();
        assert_eq!(result.mode, PlayMode::Current);
        assert!(result.close_playback_strip);
        assert!(app.take_close_playback_strip());
        assert!(!app.take_close_playback_strip());
        // DontRestoreMousePosition was set for Current mode.
    }

    #[test]
    fn play_at_cursor_honors_number_of_playbacks() {
        let (app, _host) = test_app();
        app.with_collection_mut(|c| {
            c.add(key_cmd(0x41));
            c.add(key_cmd(0x42));
        });
        // `ReplayCurrent` never overrides `Settings.NumberOfPlaybacks`
        // — step playback with X-times=N runs the command N times.
        let mut settings = app.settings();
        settings.number_of_playbacks = 3;
        app.set_settings(settings);
        app.play_at_cursor(&[0]);
        assert!(wait_for(|| app.playback_state().finished));
        assert_eq!(app.playback_state().play_count, "3 of 3");
        app.playback_strip_close();
        let result = app.last_playback_result().unwrap();
        assert_eq!(result.mode, PlayMode::Current);
    }

    #[test]
    fn play_selection_and_cursor_guards() {
        let (app, _host) = test_app();
        // Empty document: every play entry is `Replay()`'s
        // `IsListEmpty` guard — silent, status unchanged, nothing plays.
        let status_before = app.status_text().to_string();
        app.play_selection(&[]);
        app.play_at_cursor(&[]);
        app.play_all();
        assert_eq!(app.status_text(), status_before);
        assert!(!app.is_playing());

        app.with_collection_mut(|c| {
            c.add(key_cmd(0x41));
        });
        // One command + default start index 1 -> `Skip(1)` is empty in
        // C# too: degenerate `Finished(0)` selects item `1 + 0 - 1 = 0`.
        app.play_from_cursor(&[]);
        assert!(wait_for(|| app.playback_state().finished));
        app.playback_strip_close();
        let result = app.last_playback_result().unwrap();
        assert_eq!(result.mode, PlayMode::FromPosition);
        assert_eq!(result.last_cmd_played, 0);
        assert_eq!(result.start_index, 1);

        app.with_collection_mut(|c| {
            c.add(key_cmd(0x42));
        });
        app.play_from_cursor(&[]);
        assert!(wait_for(|| app.playback_state().finished));
        // The finished tail defers to the strip's Close (FormClosed).
        app.playback_strip_close();
        assert_eq!(
            app.last_playback_result().unwrap().mode,
            PlayMode::FromPosition
        );
    }

    #[test]
    fn play_selection_empty_runs_degenerate_playback() {
        // `ReplaySelected` has no selection guard: empty selection ->
        // empty cmdCollection -> `Finished(0)` -> `_startingListIndex`
        // stays -1 -> `num = -2` fails the bounds check -> no reselect.
        let (app, _host) = test_app();
        app.with_collection_mut(|c| {
            c.add(key_cmd(0x41));
            c.add(key_cmd(0x42));
        });
        app.play_selection(&[]);
        assert!(wait_for(|| app.playback_state().finished));
        app.playback_strip_close();
        let result = app.last_playback_result().unwrap();
        assert_eq!(result.mode, PlayMode::Selection);
        assert_eq!(result.last_cmd_played, 0);
        // start_index 0 -> tail idx = 0 + 0 - 1 = -1 -> out of bounds,
        // same no-reselect outcome as C#'s -1 start.
        assert_eq!(result.start_index, 0);
    }

    #[test]
    fn play_at_cursor_empty_selection_runs_degenerate_playback() {
        // `ReplayCurrent` with no selection: empty cmdCollection →
        // Finished(0) → `frmPlay_PlaybackFinished` selects item 0.
        let (app, _host) = test_app();
        app.with_collection_mut(|c| {
            c.add(key_cmd(0x41));
            c.add(key_cmd(0x42));
        });
        app.play_at_cursor(&[]);
        assert!(wait_for(|| app.playback_state().finished));
        app.playback_strip_close();
        let result = app.last_playback_result().unwrap();
        assert_eq!(result.mode, PlayMode::Current);
        // Degenerate run: no commands played, start index 0 — the
        // `playback_finished` tail then selects item 0 (C#
        // `frmPlay_PlaybackFinished` num = 0+0-1+1 = 0).
        assert_eq!(result.last_cmd_played, 0);
        assert_eq!(result.start_index, 0);
    }

    #[test]
    fn play_selection_uses_only_selected() {
        let (app, _host) = test_app();
        app.with_collection_mut(|c| {
            c.add(key_cmd(0x41));
            c.add(key_cmd(0x42));
            c.add(key_cmd(0x43));
        });
        app.play_selection(&[2, 0]); // sorted -> commands 0 and 2
        assert!(wait_for(|| app.playback_state().finished));
        let st = app.playback_state();
        // Finished keeps the last IterationChanged text — C#
        // StopPlayback never recomputes lblPlayCount.
        assert_eq!(st.play_count, "1");
    }

    /// Stepping row by row through flow structure: each step is a
    /// fresh one-command playback, so a REPEAT row, its body, the
    /// ENDREPEAT row and a stray ENDIF each run (or no-op) on their
    /// own and finish with `last_cmd_played == 1` at that row —
    /// no loop state leaks from one step into the next and nothing
    /// hangs waiting for a matching closer.
    #[test]
    fn step_through_flow_rows_finishes_each_row() {
        let (app, _host) = test_app();
        app.with_collection_mut(|c| {
            for cmd in mcr::parse_commands(
                "REPEAT : 2 : 0 : 0 :  : 0 : 0\nCOMMENT : body\nENDREPEAT\nENDIF\n",
            )
            .unwrap()
            {
                c.add(cmd);
            }
        });
        assert_eq!(app.command_count(), 4);
        for i in 0..4 {
            app.play_at_cursor(&[i]);
            assert!(
                wait_for(|| app.last_playback_result().is_some()),
                "step at row {i} never finished"
            );
            let results = app.take_playback_results();
            assert_eq!(results.len(), 1, "step at row {i}");
            assert_eq!(results[0].mode, PlayMode::Current);
            assert_eq!(results[0].start_index, i);
            assert_eq!(results[0].last_cmd_played, 1);
            assert!(app.main_window_visible(), "step at row {i}");
            assert!(!app.is_playing(), "step at row {i}");
        }
    }

    /// Pause/stop transitions around a step: a second step (or a
    /// selection play) while the step is running or paused is
    /// dropped instead of replacing the live engine, stop while
    /// paused finishes the run, and stepping the same row again
    /// afterwards starts cleanly from a reset state.
    #[test]
    fn step_pause_stop_then_step_again() {
        let (app, _host) = test_app();
        app.with_collection_mut(|c| {
            c.add(delay_cmd(500));
            c.add(key_cmd(0x41));
        });
        app.play_at_cursor(&[0]);
        std::thread::sleep(Duration::from_millis(60)); // inside the delay
        // Double-start attempts are dropped, not queued.
        app.play_at_cursor(&[1]);
        app.play_selection(&[1]);
        app.play_pause_toggle();
        assert!(app.inner.engine().unwrap().is_paused());
        // A step while paused must not replace the parked run.
        app.play_at_cursor(&[1]);
        app.play_stop();
        assert!(wait_for(|| app.playback_state().finished));
        app.playback_strip_close();
        assert!(wait_for(|| app.main_window_visible()));
        assert!(!app.is_playing());
        // Exactly one finish despite the extra start attempts.
        let results = app.take_playback_results();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].mode, PlayMode::Current);
        assert_eq!(results[0].start_index, 0);

        // Stepping again after pause+stop runs the row afresh.
        app.play_at_cursor(&[0]);
        assert!(wait_for(|| app.playback_state().finished));
        let results = app.take_playback_results();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].mode, PlayMode::Current);
        assert_eq!(results[0].start_index, 0);
        assert_eq!(results[0].last_cmd_played, 1);
        assert!(!app.inner.engine().unwrap().is_paused());
    }

    #[test]
    fn number_of_playbacks_saved_and_restored() {
        let (app, _host) = test_app();
        app.with_collection_mut(|c| {
            c.add(key_cmd(0x41));
        });
        let s = Settings {
            number_of_playbacks: 3,
            ..Default::default()
        };
        app.set_settings(s);
        app.play_x_times(1);
        assert!(wait_for(|| app.playback_state().finished));
        // C# restores Settings.NumberOfPlaybacks in frmPlay_PlaybackFinished
        // — which runs on FormClosed, not on StopPlayback.
        assert_eq!(app.settings().number_of_playbacks, 1);
        app.playback_strip_close();
        assert_eq!(app.settings().number_of_playbacks, 3);
    }

    #[test]
    fn dialog_hidden_main_composes_with_playback_visibility() {
        let (app, _host) = test_app();
        assert!(app.main_window_visible());
        // `HideMacroRecorder` hides without touching record/play state.
        app.set_dialog_main_hidden(true);
        assert!(!app.main_window_visible());
        app.set_dialog_main_hidden(false);
        assert!(app.main_window_visible());
        // And it does not mask an active playback hide either way.
        app.set_main_window_visible(false);
        app.set_dialog_main_hidden(true);
        app.set_dialog_main_hidden(false);
        assert!(!app.main_window_visible());
    }

    #[test]
    fn play_all_then_record_chains_into_append() {
        let (app, _host) = test_app();
        app.with_collection_mut(|c| {
            c.add(delay_cmd(300));
            c.add(key_cmd(0x41));
        });
        app.play_all_then_record();
        // Deterministic: playback is still inside the 300ms delay.
        assert_eq!(app.status_text(), "Playing, then recording…");
        assert!(wait_for(|| app.is_recording()));
        // Playback strip auto-close requested; main window still hidden.
        assert!(app.take_close_playback_strip() || app.record_strip_visible());
        app.record_key_event(0x42, KeyboardEventType::KeyDown);
        app.record_stop_from_strip();
        // Specified two commands + one recorded -> appended.
        assert_eq!(app.command_count(), 3);
        assert!(app.main_window_visible());
    }

    #[test]
    fn play_then_record_tap_failure_restores_main_window() {
        // PlayThenRecord + tap refusal: playback hid the main window,
        // the chained record start fails, and nothing else re-shows
        // it — the finish tail must restore visibility (and the main
        // hotkeys) instead of stranding a hidden window with no
        // session running.
        let (app, _host) = test_app();
        app.with_collection_mut(|c| {
            c.add(delay_cmd(50));
            c.add(key_cmd(0x41));
        });
        app.fail_next_record_tap_start();
        app.play_all_then_record();
        assert!(
            wait_for(|| app.main_window_visible() && !app.is_recording()),
            "main window stranded hidden after failed play-then-record chain"
        );
        assert!(app.status_text().contains("Could not start"));
        // The document survives — Append chain never cleared it.
        assert_eq!(app.command_count(), 2);
    }

    #[test]
    fn mouse_and_wheel_feed_record() {
        let (app, _host) = test_app();
        app.record_start_replace();
        app.record_mouse_move(10, 20);
        app.record_mouse_button(10, 20, MouseEventCodes::LeftButtonDown);
        app.record_mouse_wheel(
            10,
            20,
            WheelScroll {
                code: MouseEventCodes::Wheel,
                raw_delta: 240,
                units_per_notch: 120,
                use_current_position: false,
            },
        );
        app.record_stop_from_strip();
        assert!(app.command_count() > 0);
    }

    #[test]
    fn hotkey_warning_recorded_on_failure() {
        let mut host = MockHost::new();
        host.hotkey_registration_ok = false;
        let host: Arc<MockHost> = Arc::new(host);
        let dyn_host: Arc<dyn PlatformHost> = host.clone();
        let app = RecorderApp::with_host(dyn_host, Settings::default());
        assert!(app.take_hotkey_warning().is_some());
        assert!(app.take_hotkey_warning().is_none());
    }

    #[test]
    fn hotkey_failure_warning_not_duplicated_within_one_burst() {
        // A chord taken by another app: closing an edit dialog runs
        // resume (RegisterHotKeys -> warn) and then post_dialog's
        // sync_settings cycle (clear + register -> warn again) in the
        // SAME synchronous burst, before the shell tick drains the
        // UiRequest queue. The specified RegisterHotKeys runs once per
        // dialog close, so the user must see ONE warning per action —
        // not two identical modal boxes back to back. A later burst
        // (queue drained) warns again, like the specified behaviour.
        let mut host = MockHost::new();
        host.hotkey_registration_ok = false;
        let host: Arc<MockHost> = Arc::new(host);
        let dyn_host: Arc<dyn PlatformHost> = host.clone();
        let app = RecorderApp::with_host(dyn_host, Settings::default());
        let warnings = |app: &RecorderApp| {
            app.take_ui_requests()
                .iter()
                .filter(|r| matches!(r, UiRequest::ShowMessageTitled { .. }))
                .count()
        };
        // Startup arming: PLAY + RECORD + STEP all fail -> 3 warnings.
        assert_eq!(warnings(&app), 3);
        // Edit-dialog close burst: resume + sync_settings cycle.
        app.register_main_hotkeys_pub();
        app.set_settings(Settings::default());
        assert_eq!(warnings(&app), 3, "duplicate warnings in one burst");
        // Next burst warns again (no permanent latch).
        app.set_settings(Settings::default());
        assert_eq!(warnings(&app), 3);
    }

    #[test]
    fn win_key_vks_never_arm_main_or_recording_hotkeys() {
        // An in-memory settings snapshot pushed without the
        // load/store sanitize can carry LWin/RWin (91/92) as the
        // PLAY/RECORD/STEP or STOP RECORDING VK. The capture
        // control renders those as "None", so registration must
        // skip them like the unbind — never arm the Win key
        // itself, never warn — while Apps (93) still arms.
        let mut settings = Settings::default();
        settings.pause_play_key = 91;
        settings.pause_play_key_mod = HotkeyModifiers::CONTROL;
        settings.record_key = 92;
        settings.record_key_mod = HotkeyModifiers::ALT;
        settings.step_by_step_play_key = 93;
        settings.step_by_step_play_key_mod = HotkeyModifiers::NONE;
        settings.abort_rec_key = 91;
        settings.abort_rec_key_mod = HotkeyModifiers::NONE;
        settings.hide_recording_confirmation = true;
        let (app, host) = test_app();
        host.clear_calls();
        app.set_settings(settings);
        let attempts: Vec<String> = host
            .calls_named("try_register_hotkey")
            .iter()
            .map(|c| c.args.clone())
            .collect();
        assert!(
            attempts.iter().all(|a| !a.contains("vk=91") && !a.contains("vk=92")),
            "Win-key VKs must not reach the OS grab: {attempts:?}"
        );
        assert!(
            attempts.iter().any(|a| a.contains("vk=93")),
            "Apps must still arm: {attempts:?}"
        );
        assert!(app.take_hotkey_warning().is_none());

        // Recording chords (STOP RECORDING + RECORD pause) skip
        // 91/92 the same way.
        host.clear_calls();
        app.record_start_replace();
        assert!(app.is_recording());
        assert!(
            host.calls_named("try_register_hotkey")
                .iter()
                .all(|c| !c.args.contains("vk=91") && !c.args.contains("vk=92")),
            "recording Win-key VKs must not reach the OS grab"
        );
        assert!(app.take_hotkey_warning().is_none());
        app.record_stop_from_strip();
    }

    #[test]
    fn duplicate_main_hotkey_chords_first_wins() {
        // `RegisterHotKeys` order is PLAY, RECORD, STEP; a chord held
        // by an earlier registration makes the later `GetCanRegister`
        // probe fail -> warning, no unregister-first re-register.
        let mut settings = Settings::default();
        settings.record_key = settings.pause_play_key;
        settings.record_key_mod = settings.pause_play_key_mod;
        let chord_vk = settings.pause_play_key;
        let (app, host) = test_app();
        host.clear_calls();
        app.set_settings(settings);
        // RECORD's chord collides with PLAY's -> RECORD is refused
        // before any OS grab (first-wins decided here, not by grab
        // failure) with a diagnostic naming both; PLAY and STEP armed.
        let chord = format!("vk={chord_vk}");
        let attempts = host
            .calls_named("try_register_hotkey")
            .iter()
            .filter(|c| c.args.contains(&chord))
            .count();
        // PLAY re-register only — no RECORD probe reaches the OS.
        assert_eq!(attempts, 1);
        let warning = app.take_hotkey_warning().expect("conflict warning");
        assert!(warning.contains("RECORD"), "{warning}");
        assert!(warning.contains("triggers PLAY only"), "{warning}");
        // Exactly one live registration holds the chord (first-wins):
        // the mock is level-triggered like a real OS hotkey, so every
        // press re-fires PLAY's callback — RECORD's failed probe never
        // armed a second entry (the mock dedupes (vk, mods) anyway).
        assert!(host.press_registered_hotkey(chord_vk));
        assert!(host.press_registered_hotkey(chord_vk));
    }

    #[test]
    fn tap_failure_rollback_restores_play_over_record_chord_collision() {
        // PLAY and RECORD share one chord: idle first-wins gives it to
        // PLAY. Recording re-arms the chord as the pause hotkey (abort
        // first, then RECORD), so a tap-install failure must drop that
        // recording registration before `RegisterHotKeys` — otherwise
        // the rollback's PLAY registration fails against the squatted
        // chord (spurious PLAY warning) and the chord silently becomes
        // RECORD until the next settings cycle.
        let mut settings = Settings::default();
        settings.record_key = settings.pause_play_key;
        settings.record_key_mod = settings.pause_play_key_mod;
        settings.hide_recording_confirmation = true;
        let chord_vk = settings.pause_play_key;
        let (app, host) = test_app();
        app.set_settings(settings);
        app.with_collection_mut(|c| c.add(delay_cmd(300)));
        // Drain the idle collision warning (RECORD loses to PLAY).
        assert!(app
            .take_hotkey_warning()
            .is_some_and(|w| w.contains("RECORD")));
        let _ = app.take_ui_requests();

        app.fail_next_record_tap_start();
        assert_eq!(
            app.record_start_replace(),
            RecordStartOutcome::Failed,
            "tap failure must fail the record start"
        );
        assert!(!app.is_recording());
        // Rollback restores the idle outcome: PLAY holds the chord
        // and RECORD loses again — but that exact conflict subject
        // was already diagnosed above, so warn-once keeps the
        // rollback silent instead of repeating the modal.
        assert!(
            app.take_hotkey_warning().is_none(),
            "rollback must not repeat the already-shown conflict warning"
        );
        assert!(host.press_registered_hotkey(chord_vk));
        assert!(
            wait_for(|| app.is_playing()),
            "shared chord must dispatch PLAY after rollback, not RECORD"
        );
        assert!(!app.is_recording());
    }

    #[test]
    fn alias_main_hotkey_chords_first_wins_and_warns_once() {
        // Alias VK spellings + stray modifier bits are one effective
        // chord: RECORD (left Shift) must lose to PLAY (generic
        // Shift) deterministically without reaching the OS grab,
        // with one diagnostic per conflict subject across re-arms.
        let mut settings = Settings::default();
        settings.pause_play_key = 0x10;
        settings.pause_play_key_mod = HotkeyModifiers(0x4000 | 2);
        settings.record_key = 0xA0;
        settings.record_key_mod = HotkeyModifiers::CONTROL;
        let (app, host) = test_app();
        host.clear_calls();
        app.set_settings(settings.clone());
        assert!(
            !host
                .calls_named("try_register_hotkey")
                .iter()
                .any(|c| c.args.contains("vk=160")),
            "alias loser must not reach the OS grab"
        );
        let warning = app.take_hotkey_warning().expect("conflict warning");
        assert!(warning.contains("RECORD"), "{warning}");
        assert!(warning.contains("triggers PLAY only"), "{warning}");
        let dialogs = app
            .take_ui_requests()
            .iter()
            .filter(|r| matches!(r, UiRequest::ShowMessageTitled { .. }))
            .count();
        assert_eq!(dialogs, 1);
        // Same conflict subject on the next settings cycle: silent.
        app.set_settings(settings);
        assert!(app.take_hotkey_warning().is_none());
        assert!(app
            .take_ui_requests()
            .iter()
            .all(|r| !matches!(r, UiRequest::ShowMessageTitled { .. })));
    }

    #[test]
    fn abort_rec_alias_chord_wins_over_record_pause_and_warns() {
        // Recording arms STOP RECORDING before the RECORD pause
        // chord; an alias-spelling duplicate must keep abort,
        // refuse pause, and still diagnose (the recording paths are
        // otherwise silent on registration failure).
        let mut settings = Settings::default();
        settings.record_key = 0x2A; // Print
        settings.record_key_mod = HotkeyModifiers::CONTROL;
        settings.abort_rec_key = 0x2C; // Snapshot, same physical key
        settings.abort_rec_key_mod = HotkeyModifiers(0x4000 | 2);
        settings.hide_recording_confirmation = true;
        let (app, host) = test_app();
        app.set_settings(settings);
        let _ = app.take_hotkey_warning();
        let _ = app.take_ui_requests();
        host.clear_calls();
        app.record_start_replace();
        assert!(app.is_recording());
        assert!(
            !host
                .calls_named("try_register_hotkey")
                .iter()
                .any(|c| c.args.contains("vk=42")),
            "record-pause alias loser must not reach the OS grab"
        );
        let warning = app.take_hotkey_warning().expect("conflict warning");
        assert!(warning.contains("RECORD"), "{warning}");
        assert!(
            warning.contains("triggers STOP RECORDING only"),
            "{warning}"
        );
        app.record_stop_from_strip();
    }

    #[test]
    fn settings_change_mid_recording_rearms_new_chords_on_stop() {
        // `set_settings` during a recording swaps the snapshot
        // without cycling hotkeys (the session's stop/pause pair
        // stays armed until the finish tail re-arms the mains).
        // The finish tail must therefore drop the chords that
        // were actually armed at session start, not the new
        // settings chords: unregistering by the new values left
        // the old STOP RECORDING chord registered (and tracked
        // as armed) forever and kept the old RECORD entry armed,
        // so `register_main_hotkeys` skipped RECORD and the new
        // RECORD chord never fired.
        let mut settings = Settings::default();
        settings.hide_recording_confirmation = true;
        let (app, host) = test_app();
        app.set_settings(settings.clone());
        app.record_start_replace();
        assert!(app.is_recording());
        // Move both recording chords while the session is live.
        settings.record_key = 0x54; // T
        settings.abort_rec_key = 0x55; // U
        app.set_settings(settings);
        app.record_stop_from_strip();
        assert!(!app.is_recording());
        // The old stop chord (Ctrl+Q) is dead, not squatted.
        assert!(
            !host.press_registered_hotkey_chord(0x51, HotkeyModifiers::CONTROL),
            "old STOP RECORDING chord stayed registered after stop"
        );
        // The new RECORD chord (Ctrl+T) armed on stop and starts
        // a fresh session.
        assert!(
            host.press_registered_hotkey_chord(0x54, HotkeyModifiers::CONTROL),
            "new RECORD chord was never armed after stop"
        );
        assert!(app.is_recording());
        app.record_stop_from_strip();
    }

    #[test]
    fn ui_requests_drain() {
        let (app, _host) = test_app();
        let host_impl = AppPlaybackHost {
            inner: app.inner.weak(),
        };
        // Captioned playback messages block until dismissed, so call
        // from a worker thread and answer the queued request.
        let handle =
            std::thread::spawn(move || host_impl.show_message_captioned("hello", "Macro Recorder"));
        let deadline = Instant::now() + Duration::from_secs(5);
        let reply = loop {
            let reqs = app.take_ui_requests();
            if let Some(req) = reqs.into_iter().next() {
                match req {
                    UiRequest::ShowMessageTitledModal { text, title, reply } => {
                        assert_eq!(text, "hello");
                        assert_eq!(title, "Macro Recorder");
                        break reply;
                    }
                    _ => panic!("wrong request"),
                }
            }
            assert!(Instant::now() < deadline, "no titled request queued");
            std::thread::sleep(Duration::from_millis(5));
        };
        let _ = reply.send(());
        handle.join().unwrap();
        assert!(app.take_ui_requests().is_empty());
    }

    #[test]
    fn duplicate_label_warning_reaches_ui_on_play() {
        // The duplicate-LABEL warning fires inside the playback
        // collection's `add` — the handler must be attached BEFORE
        // those adds, or the warning is silently dropped and GOTO
        // silently targets the first label.
        use openrecorder_engine::commands::flow::LabelCommand;
        let (app, _host) = test_app();
        app.with_collection_mut(|c| {
            c.add(shared(LabelCommand {
                label_name: "x".to_string(),
            }));
            c.add(shared(LabelCommand {
                label_name: "x".to_string(),
            }));
        });
        let _ = app.take_ui_requests();
        app.play_all();
        assert!(wait_for(|| app.playback_state().finished));
        let reqs = app.take_ui_requests();
        assert!(
            reqs.iter().any(|r| matches!(
                r,
                UiRequest::ShowMessageTitled { text, title }
                    if title == "Warning" && text.contains("Multiple LABELS")
            )),
            "duplicate-LABEL warning never reached the UI ({} requests)",
            reqs.len()
        );
    }

    #[test]
    fn duplicate_label_warnings_coalesce_into_one_dialog_per_play() {
        // The warning fires per duplicate add during the playback
        // collection build — queueing one modal per duplicate trapped
        // the user dismissing identical boxes. One dialog per play,
        // naming the count; a single duplicate keeps the exact text.
        use openrecorder_engine::commands::flow::LabelCommand;
        let (app, _host) = test_app();
        app.with_collection_mut(|c| {
            for _ in 0..50 {
                c.add(shared(LabelCommand {
                    label_name: "x".to_string(),
                }));
            }
        });
        let _ = app.take_ui_requests();
        app.play_all();
        assert!(wait_for(|| app.playback_state().finished));
        let warnings: Vec<String> = app
            .take_ui_requests()
            .into_iter()
            .filter_map(|r| match r {
                UiRequest::ShowMessageTitled { text, title } if title == "Warning" => Some(text),
                _ => None,
            })
            .collect();
        assert_eq!(warnings.len(), 1, "warnings: {warnings:?}");
        assert!(
            warnings[0].contains("49 duplicate LABELs"),
            "{}",
            warnings[0]
        );
    }

    #[test]
    fn playback_dialog_text_is_bounded() {
        // Macro-authored / error-report text can embed an extreme
        // command line; the modal dialog body must stay bounded
        // while ordinary text passes through verbatim.
        assert_eq!(bounded_dialog_text("boom", 4096), "boom");
        let huge = "x".repeat(100_000);
        let bounded = bounded_dialog_text(&huge, 4096);
        assert!(bounded.chars().count() < 4200, "{}", bounded.len());
        assert!(bounded.contains("100000 chars total"), "{bounded:.80}");
        // A cut inside a grapheme cluster drops it whole rather
        // than leaving half of it against the ellipsis.
        for cluster in [
            "e\u{301}",
            "\u{1f1fb}\u{1f1f3}",
            "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}",
            "\u{1f3f4}\u{e0067}\u{e0062}\u{e0065}\u{e006e}\u{e0067}\u{e007f}",
        ] {
            let text = format!("ab{cluster}cd");
            assert_eq!(
                bounded_dialog_text(&text, 3),
                format!("ab\u{2026} ({} chars total)", text.chars().count()),
                "{cluster:?}"
            );
        }
        // Through the host queue, not just the helper.
        let (app, _host) = test_app();
        let host_impl = AppPlaybackHost {
            inner: app.inner.weak(),
        };
        let handle = std::thread::spawn(move || host_impl.show_message(&huge));
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let reqs = app.take_ui_requests();
            if let Some(UiRequest::ShowMessageModal { text, reply }) = reqs.into_iter().next() {
                assert!(text.chars().count() < 4200);
                let _ = reply.send(());
                break;
            }
            assert!(Instant::now() < deadline, "no modal request queued");
            std::thread::sleep(Duration::from_millis(5));
        }
        handle.join().unwrap();
    }

    #[test]
    fn insert_at_cursor_huge_index_appends_without_overflow() {
        // A stale/huge cursor index must clamp to append like
        // `merge_recorded` does — plain `index + 1` overflowed
        // (panic in debug, wrap-to-front in release).
        let (app, _host) = test_app();
        app.with_collection_mut(|c| c.add(key_cmd(0x20)));
        assert_eq!(
            app.record_start(RecordMergeMode::InsertAtCursor, Some(usize::MAX)),
            RecordStartOutcome::Started
        );
        app.record_key_event(0x41, KeyboardEventType::KeyDown);
        app.record_stop_from_strip();
        assert!(!app.is_recording());
        let vks: Vec<i32> = app.with_collection(|c| {
            c.commands()
                .iter()
                .map(|cmd| {
                    cmd.lock()
                        .unwrap()
                        .keyboard_key_info()
                        .map(|(vk, _)| vk)
                        .unwrap_or(-1)
                })
                .collect()
        });
        assert_eq!(
            vks.first(),
            Some(&0x20),
            "existing row stays first: {vks:?}"
        );
        assert!(vks.iter().skip(1).all(|&v| v == 0x41 || v == -1), "{vks:?}");
        assert_eq!(app.last_record_merge().unwrap().undo_index, 1);
    }

    #[test]
    fn show_message_blocks_worker_until_dismissed() {
        // Engine error reports go through `show_message`: the dialog
        // is modal (dialog_shell), so the worker must wait for the
        // dismissal — otherwise the macro keeps injecting behind the
        // error box, a REPEAT queues one box per iteration, and a
        // scheduled /a /c run can autoclose before it is read.
        let (app, _host) = test_app();
        let host_impl = AppPlaybackHost {
            inner: app.inner.weak(),
        };
        let handle = std::thread::spawn(move || host_impl.show_message("boom"));
        let deadline = Instant::now() + Duration::from_secs(5);
        let reply = loop {
            let reqs = app.take_ui_requests();
            if let Some(UiRequest::ShowMessageModal { text, reply }) = reqs.into_iter().next() {
                assert_eq!(text, "boom");
                break reply;
            }
            assert!(Instant::now() < deadline, "no modal request queued");
            std::thread::sleep(Duration::from_millis(5));
        };
        assert!(!handle.is_finished(), "worker did not block on the dialog");
        let _ = reply.send(());
        handle.join().unwrap();
    }

    #[test]
    fn show_message_captioned_blocks_worker_until_dismissed() {
        // RUN CSHARP error reports go through `show_message_captioned`
        // (`MessageBox.Show(text, caption)` — modal in the runner and
        // headless hosts): the GUI worker must likewise wait for the
        // dismissal instead of injecting the next commands behind the
        // error box or queueing one box per REPEAT iteration.
        let (app, _host) = test_app();
        let host_impl = AppPlaybackHost {
            inner: app.inner.weak(),
        };
        let handle =
            std::thread::spawn(move || host_impl.show_message_captioned("boom", "Macro Recorder"));
        let deadline = Instant::now() + Duration::from_secs(5);
        let reply = loop {
            let reqs = app.take_ui_requests();
            if let Some(req) = reqs.into_iter().next() {
                match req {
                    UiRequest::ShowMessageTitledModal { text, title, reply } => {
                        assert_eq!(text, "boom");
                        assert_eq!(title, "Macro Recorder");
                        break reply;
                    }
                    _ => panic!("wrong request"),
                }
            }
            assert!(Instant::now() < deadline, "no titled request queued");
            std::thread::sleep(Duration::from_millis(5));
        };
        assert!(!handle.is_finished(), "worker did not block on the dialog");
        let _ = reply.send(());
        handle.join().unwrap();
    }

    #[test]
    fn confirm_yes_no_blocks_until_answered() {
        let (app, _host) = test_app();
        let host_impl = AppPlaybackHost {
            inner: app.inner.weak(),
        };
        let handle = std::thread::spawn(move || host_impl.confirm_yes_no("ok?"));
        // Wait for the request to land, then answer Yes.
        let deadline = Instant::now() + Duration::from_secs(5);
        let reply = loop {
            let reqs = app.take_ui_requests();
            if let Some(UiRequest::ConfirmYesNo { reply, .. }) = reqs.into_iter().next() {
                break reply;
            }
            assert!(Instant::now() < deadline, "no ConfirmYesNo request");
            std::thread::sleep(Duration::from_millis(5));
        };
        reply.send(true).unwrap();
        assert!(handle.join().unwrap());
    }

    #[test]
    fn delay_command_records_and_plays() {
        let (app, _host) = test_app();
        app.with_collection_mut(|c| {
            c.add(delay_cmd(1));
            c.add(key_cmd(0x41));
        });
        app.play_all();
        assert!(wait_for(|| app.playback_state().finished));
        assert!(app.playback_state().finished);
    }

    #[test]
    fn listener_fires_on_state_changes() {
        let (app, _host) = test_app();
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count2 = count.clone();
        app.set_state_listener(move || {
            count2.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        });
        app.record_start_replace();
        assert!(count.load(std::sync::atomic::Ordering::Relaxed) > 0);
    }

    #[test]
    fn spy_mode_hides_record_strip() {
        let mut host = MockHost::new();
        host.hotkey_registration_ok = true;
        let host: Arc<MockHost> = Arc::new(host);
        let dyn_host: Arc<dyn PlatformHost> = host.clone();
        let settings = Settings {
            spy_mode: true,
            ..Default::default()
        };
        let app = RecorderApp::with_host(dyn_host, settings);
        app.record_start_replace();
        assert!(app.is_recording());
        assert!(!app.record_strip_visible());
        app.record_stop_from_strip();
    }

    #[test]
    fn spy_mode_without_armed_abort_shows_strip_as_stop_path() {
        // SpyMode hides the strip AND the main window, and the RECORD
        // key only pause-toggles — the abort-rec chord is the only
        // stop path. With it unbound (vk 0, allowed by Settings) or
        // unregistrable (taken by another app; registration failure
        // is silent for this chord), the session would be unstoppable
        // short of killing the app. The strip must come back as the
        // fallback stop path in exactly those cases.
        for (abort_rec_key, registration_ok) in [(0, true), (0x51, false)] {
            let mut host = MockHost::new();
            host.hotkey_registration_ok = registration_ok;
            let host: Arc<MockHost> = Arc::new(host);
            let dyn_host: Arc<dyn PlatformHost> = host.clone();
            let settings = Settings {
                spy_mode: true,
                abort_rec_key,
                ..Default::default()
            };
            let app = RecorderApp::with_host(dyn_host, settings);
            let _ = app.take_ui_requests();
            assert_eq!(app.record_start_replace(), RecordStartOutcome::Started);
            assert!(app.is_recording());
            assert!(!app.main_window_visible());
            assert!(
                app.record_strip_visible(),
                "abort_rec_key={abort_rec_key} registration_ok={registration_ok}: \
                 spy session has no stop path"
            );
            app.record_stop_from_strip();
            assert!(!app.is_recording());
            assert!(app.main_window_visible());
        }
    }

    #[test]
    fn recorder_start_failure_shows_dialog_not_just_status() {
        // Early `Recorder::start` failure: `status` has no production
        // consumer, so a bare `set_status` leaves RECORD looking
        // dead. The tap-failure path already queues a titled dialog;
        // the early path must do the same.
        let (app, _host) = test_app();
        let _ = app.take_ui_requests();
        app.fail_next_recorder_start();
        assert_eq!(app.record_start_replace(), RecordStartOutcome::Failed);
        assert!(!app.is_recording());
        assert!(app.main_window_visible());
        let requests = app.take_ui_requests();
        assert!(
            requests.iter().any(|r| matches!(
                r,
                UiRequest::ShowMessageTitled { text, title }
                    if text.contains("Could not start input recording") && title == "Error"
            )),
            "no error dialog queued ({} requests)",
            requests.len()
        );
    }

    #[test]
    fn backend_warning_surfaces_as_dialog_once() {
        // Wayland portal consent denial / session loss used to be
        // stderr-only: a GUI user saw input/capture/hotkeys silently
        // no-op. The host queues a one-time warning; the shell tick
        // (`take_ui_requests`) must turn it into a titled dialog +
        // status exactly once — not per tick, not never.
        let (app, host) = test_app();
        let _ = app.take_ui_requests();
        host.push_backend_warning(
            "Wayland portal input injection unavailable (consent denied) — \
             input commands will be no-ops",
        );
        let requests = app.take_ui_requests();
        assert!(
            requests.iter().any(|r| matches!(
                r,
                UiRequest::ShowMessageTitled { text, title }
                    if text.contains("portal input injection unavailable")
                        && title == "Warning"
            )),
            "no warning dialog queued ({} requests)",
            requests.len()
        );
        assert!(app.status_text().contains("portal input injection"));
        // Drained: the next tick must not re-show it.
        let requests = app.take_ui_requests();
        assert!(
            !requests
                .iter()
                .any(|r| matches!(r, UiRequest::ShowMessageTitled { .. })),
            "warning dialog repeated on next tick"
        );
    }

    #[test]
    fn backend_warning_defers_while_window_not_presented() {
        // Launched minimized (or still behind a startup gate): the
        // session diagnostic raised at host creation must not pop
        // a dialog before the main window is seen, must not be
        // consumed while deferring, and must surface exactly once
        // (dialog + status) on the first presented drain. The same
        // deferral applies when the window is minimized/hidden
        // again after having been shown.
        let (app, host) = test_app();
        let _ = app.take_ui_requests_presented(false);
        host.push_backend_warning("Wayland-native session: hotkeys are no-ops");

        let requests = app.take_ui_requests_presented(false);
        assert!(
            !requests
                .iter()
                .any(|r| matches!(r, UiRequest::ShowMessageTitled { .. })),
            "warning dialog queued before first presentation"
        );
        assert!(app.take_ui_requests_presented(false).is_empty());

        let requests = app.take_ui_requests_presented(true);
        assert_eq!(
            requests
                .iter()
                .filter(|r| matches!(
                    r,
                    UiRequest::ShowMessageTitled { text, title }
                        if text.contains("Wayland-native session") && title == "Warning"
                ))
                .count(),
            1,
            "deferred warning must surface exactly once on presentation"
        );
        assert!(app.status_text().contains("Wayland-native session"));
        assert!(
            !app.take_ui_requests_presented(true)
                .iter()
                .any(|r| matches!(r, UiRequest::ShowMessageTitled { .. })),
            "warning dialog repeated after presentation"
        );

        // Minimized/hidden again after presentation: new warnings
        // defer instead of floating a dialog with no window
        // context, while playback requests still drain; the
        // restore drain surfaces them once, in raise order.
        host.push_backend_warning("portal session lost");
        host.push_backend_warning("hotkey bind failed");
        app.queue_ui_request(UiRequest::PlaybackWaitUser { waiting: true });
        let requests = app.take_ui_requests_presented(false);
        assert!(
            !requests
                .iter()
                .any(|r| matches!(r, UiRequest::ShowMessageTitled { .. })),
            "warning dialog queued while minimized after presentation"
        );
        assert!(
            requests
                .iter()
                .any(|r| matches!(r, UiRequest::PlaybackWaitUser { waiting: true })),
            "playback request must still drain while minimized"
        );
        assert!(app.take_ui_requests_presented(false).is_empty());

        let requests = app.take_ui_requests_presented(true);
        let warnings: Vec<&str> = requests
            .iter()
            .filter_map(|r| match r {
                UiRequest::ShowMessageTitled { text, title } if title == "Warning" => {
                    Some(text.as_str())
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            warnings,
            vec!["portal session lost", "hotkey bind failed"],
            "warnings deferred while minimized must surface once, in order, on restore"
        );
        assert!(
            app.take_ui_requests_presented(true).is_empty(),
            "warning dialog repeated after restore"
        );
    }

    #[test]
    fn backend_warning_drain_shows_bounded_escaped_line() {
        // Wiring pin: the presented drain surfaces the rendered
        // line, not the verbatim warning text, in both the dialog
        // and the status line.
        let (app, host) = test_app();
        let _ = app.take_ui_requests();
        host.push_backend_warning("bind failed\nWarning: forged\u{202e}");
        let requests = app.take_ui_requests();
        let warnings: Vec<&str> = requests
            .iter()
            .filter_map(|r| match r {
                UiRequest::ShowMessageTitled { text, title } if title == "Warning" => {
                    Some(text.as_str())
                }
                _ => None,
            })
            .collect();
        assert_eq!(warnings, vec!["bind failed\\nWarning: forged\\u{202e}"]);
        assert_eq!(app.status_text(), "bind failed\\nWarning: forged\\u{202e}");
    }

    /// The platform-tap drain path (Bug 2): `Inner::feed_recorded_event`
    /// is exactly what the macOS `CGEventTap` handler invokes per
    /// `RecordedInputEvent` — feed synthetic events and verify they land
    /// in the merged command list.
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_tap_events_drain_into_recording() {
        use openrecorder_engine::{RecordedInputEvent, RecordedMouseButton};

        let (app, _host) = test_app();
        assert_eq!(app.record_start_replace(), RecordStartOutcome::Started);
        app.inner
            .feed_recorded_event(RecordedInputEvent::MouseMove { x: 10, y: 20 });
        app.inner
            .feed_recorded_event(RecordedInputEvent::MouseButton {
                button: RecordedMouseButton::Left,
                down: true,
                x: 10,
                y: 20,
            });
        app.inner
            .feed_recorded_event(RecordedInputEvent::MouseButton {
                button: RecordedMouseButton::Left,
                down: false,
                x: 10,
                y: 20,
            });
        app.inner.feed_recorded_event(RecordedInputEvent::Key {
            vk: 0x41,
            down: true,
        });
        app.inner.feed_recorded_event(RecordedInputEvent::Key {
            vk: 0x41,
            down: false,
        });
        app.inner.feed_recorded_event(RecordedInputEvent::Modifier {
            vk: 0xA0,
            down: true,
        });
        app.inner.feed_recorded_event(RecordedInputEvent::Scroll {
            delta_y: 6,
            delta_x: 0,
        });
        // Hotkey stop trims the trailing KEY event (the pause/stop chord),
        // not mouse clicks — the strip stop would trim the two clicks.
        app.record_stop_from_hotkey();

        // MockHost::tick_count is constant -> no DELAY commands inserted.
        let (codes, keys, lines) = app.with_collection(|c| {
            let mut codes = Vec::new();
            let mut keys = Vec::new();
            let mut lines = Vec::new();
            for cmd in c.commands() {
                let g = cmd.lock().unwrap();
                if let Some(code) = g.mouse_event_code() {
                    codes.push(code);
                }
                if let Some(k) = g.keyboard_key_info() {
                    keys.push(k);
                }
                lines.push(g.to_line());
            }
            (codes, keys, lines)
        });
        // 5 commands: the stop hotkey's own trailing key events (the
        // Modifier down + the 'A' KeyUp) were trimmed by
        // `trim_last_key_event`.
        assert_eq!(lines.len(), 5);
        assert_eq!(
            codes,
            vec![
                MouseEventCodes::Move,
                MouseEventCodes::LeftButtonDown,
                MouseEventCodes::LeftButtonUp,
                MouseEventCodes::Wheel,
            ]
        );
        assert_eq!(keys, vec![(0x41, KeyboardEventType::KeyDown)]);
        // Scroll{delta_y:6} -> round(6/3) = 2 notches, UseCurrentPosition.
        assert!(lines.iter().any(|l| l.contains(": Wheel : 2 : 1")));
    }

    /// Windows ordering fix: an event delivered through the hook channel
    /// after the pause mark (accepted at enqueue time, like the specified
    /// synchronous hook callback) must still record so the trim removes
    /// IT — not an earlier legitimate command. The hook feed helpers are
    /// not cfg-gated so this runs on every OS.
    #[test]
    fn pause_hotkey_trims_hook_feed_tail_event() {
        let (app, _host) = test_app();
        assert_eq!(app.record_start_replace(), RecordStartOutcome::Started);
        app.record_key_event(0x41, KeyboardEventType::KeyDown); // legit earlier key
                                                                // The pause chord's own keydown — enqueued before the mark.
        app.inner
            .record_key_event_hook(0x52, KeyboardEventType::KeyDown, false, 1000);
        app.record_pause_toggle_hotkey();
        assert!(app.record_state().paused);
        // While paused a DIRECT feed drops; a hook feed still records
        // (it was accepted before its own mark).
        app.record_key_event(0x43, KeyboardEventType::KeyDown);
        app.inner
            .record_key_event_hook(0x44, KeyboardEventType::KeyDown, false, 1010);
        app.record_stop_from_strip();
        let vks: Vec<i32> = app.with_collection(|c| {
            c.commands()
                .iter()
                .filter_map(|cmd| {
                    cmd.lock()
                        .ok()
                        .and_then(|g| g.keyboard_key_info())
                        .map(|(vk, _)| vk)
                })
                .collect()
        });
        assert!(vks.contains(&0x41), "earlier key kept: {vks:?}");
        assert!(!vks.contains(&0x52), "pause chord trimmed: {vks:?}");
        assert!(!vks.contains(&0x43), "paused direct feed dropped: {vks:?}");
        assert!(vks.contains(&0x44), "pre-mark hook feed kept: {vks:?}");
    }

    /// Linux ordering: the capture thread is async, so the
    /// pause/stop trigger reaches the recorder through the
    /// flush/stop drain AFTER the pause/stop mark — the trusted
    /// feed must still record it so the trim removes the trigger,
    /// not an earlier legitimate click. Simulates the drain
    /// delivery order: trigger fed, then pause toggle trims.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_feed_pause_trim_removes_trigger_not_legit_click() {
        let (app, _host) = test_app();
        assert_eq!(app.record_start_replace(), RecordStartOutcome::Started);
        let click =
            |x: i32, code: MouseEventCodes| LinuxRecordedEvent::MouseButton { code, x, y: 10 };
        // Legitimate click at x=100, then the strip pause click at
        // x=20 delivered by the drain.
        app.inner
            .feed_linux_event(click(100, MouseEventCodes::LeftButtonDown), 1000);
        app.inner
            .feed_linux_event(click(100, MouseEventCodes::LeftButtonUp), 1010);
        app.inner
            .feed_linux_event(click(20, MouseEventCodes::LeftButtonDown), 1020);
        app.inner
            .feed_linux_event(click(20, MouseEventCodes::LeftButtonUp), 1030);
        app.record_strip_pause_toggle();
        assert!(app.record_state().paused);
        app.record_strip_pause_toggle(); // resume
        assert!(!app.record_state().paused);
        // Strip stop click delivered by the stop drain, then stop.
        app.inner
            .feed_linux_event(click(30, MouseEventCodes::LeftButtonDown), 1040);
        app.inner
            .feed_linux_event(click(30, MouseEventCodes::LeftButtonUp), 1050);
        app.record_stop_from_strip();
        let xs: Vec<i32> = app.with_collection(|c| {
            c.commands()
                .iter()
                .filter_map(|cmd| {
                    let g = cmd.lock().ok()?;
                    g.mouse_event_code()?;
                    // describe()[2] is "X = <n>" for absolute coords.
                    g.describe()
                        .get(2)
                        .and_then(|s| s.strip_prefix("X = "))
                        .and_then(|s| s.parse().ok())
                })
                .collect()
        });
        assert_eq!(xs, vec![100, 100], "only the legit click survives");
    }

    /// `record_lifecycle`: two concurrent record-start calls (the specified
    /// single-UI-thread race is unreachable there) must not both pass
    /// the `is_recording` check — exactly one session starts.
    #[test]
    fn record_start_serialized_across_threads() {
        let (app, _host) = test_app();
        let app2 = app.clone();
        let other = std::thread::spawn(move || app2.record_start_replace());
        let r1 = app.record_start_replace();
        let r2 = other.join().unwrap();
        let started = [r1, r2]
            .iter()
            .filter(|o| **o == RecordStartOutcome::Started)
            .count();
        assert_eq!(started, 1, "outcomes: {r1:?} {r2:?}");
        assert!(app.is_recording());
        app.record_stop_from_strip();
        assert!(!app.is_recording());
    }

    /// D1: a Replace-mode overwrite confirmation raised while playback
    /// was stopped must NOT start recording after a playback began —
    /// `confirm_record_start` reaches `begin_recording_locked`, which
    /// re-checks the playback gate (same predicate as `record_start_pub`).
    #[test]
    fn confirm_record_start_blocked_by_live_playback() {
        let (app, _host) = test_app();
        app.with_collection_mut(|c| {
            c.add(delay_cmd(400));
        });
        assert_eq!(
            app.record_start_replace(),
            RecordStartOutcome::AwaitingConfirmation
        );
        // Playback starts while the overwrite confirm is still pending.
        app.play_all();
        assert!(app.is_playing());
        let _ = app.take_ui_requests();
        assert_eq!(app.confirm_record_start(), RecordStartOutcome::Failed);
        assert!(!app.is_recording());
        // UI-8: the veto is surfaced, not silent — exactly one titled
        // message is queued for the shell to show.
        let reqs = app.take_ui_requests();
        assert_eq!(reqs.len(), 1, "exactly one veto request queued");
        assert!(
            matches!(&reqs[0], UiRequest::ShowMessageTitled { text, .. }
                if text.contains("Cannot start recording while playback")),
            "veto request is the titled playback message"
        );
        // The pending confirm was consumed — a second confirm is a no-op.
        assert_eq!(
            app.confirm_record_start(),
            RecordStartOutcome::AlreadyRecording
        );
        app.playback_strip_close();
        assert!(wait_for(|| app.main_window_visible()));
    }

    /// D3: a finished playback whose strip stays open keeps the playback
    /// abort/pause chords armed for strip restart — recording there
    /// would collide with them, and the deferred `finish_playback` ->
    /// `clear_armed_hotkeys` tail would drop the recording session's
    /// chords. The record-start gate treats that state as live.
    #[test]
    fn record_start_blocked_while_stopped_playback_strip_open() {
        let (app, _host) = test_app();
        app.with_collection_mut(|c| {
            c.add(delay_cmd(30));
        });
        app.play_all();
        assert!(wait_for(|| app.playback_state().finished));
        // Strip stays open in "Stopped." — engine reads dead but the
        // playback chords are still armed (`pending_playback_finish`).
        assert!(!app.is_playing());
        assert_eq!(app.record_append(), RecordStartOutcome::Failed);
        assert!(!app.is_recording());
        // Closing the strip runs the deferred finish tail; recording
        // works again once the worker has fully exited.
        app.playback_strip_close();
        assert!(wait_for(|| app.main_window_visible()));
        assert!(wait_for(|| {
            app.inner
                .engine()
                .map(|e| !e.worker_alive())
                .unwrap_or(true)
        }));
        assert_eq!(app.record_append(), RecordStartOutcome::Started);
        app.record_stop_from_strip();
    }

    /// D2: `record_start_in_progress` covers the `begin_recording`
    /// check-then-store window — `start_playback` doesn't hold
    /// `record_lifecycle`, so a playback start landing while the
    /// recorder slot isn't stored yet must be dropped.
    #[test]
    fn playback_blocked_while_record_start_in_progress() {
        let (app, _host) = test_app();
        app.with_collection_mut(|c| {
            c.add(delay_cmd(200));
        });
        app.inner.record_starting.store(1, Ordering::SeqCst);
        app.play_all();
        assert!(app.inner.engine().is_none());
        assert!(!app.is_playing());
        app.inner.record_starting.store(0, Ordering::SeqCst);
        app.play_all();
        assert!(app.is_playing());
        app.playback_strip_close();
        assert!(wait_for(|| app.main_window_visible()));
    }

    /// Finish-tail panic recovery: `with_main_window_recovery` restores
    /// `main_window_visible` before resuming the unwind so a fault in
    /// `finish_recording_trimmed`/`finish_playback` can't strand the
    /// flag false (transport_live stuck + hidden main window).
    #[test]
    fn main_window_recovery_restores_visibility_on_panic() {
        let (app, _host) = test_app();
        app.inner
            .main_window_visible
            .store(false, Ordering::SeqCst);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            app.inner.with_main_window_recovery(|| panic!("boom"));
        }));
        assert!(result.is_err());
        assert!(app.inner.main_window_visible.load(Ordering::SeqCst));
    }
}
