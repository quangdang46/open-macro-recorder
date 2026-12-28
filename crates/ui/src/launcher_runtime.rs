//! Runtime for the Hotkey Macro Launcher — implementation of the launcher's
//! `MainForm` hotkey plumbing (`MacroHotkeyCollection.RegisterAllHotkeys` /
//! `UnregisterAllHotkeys`, `MacroHotkey.Replay`, `Program.Main` mutex +
//! `WM_SHOWME2`).
//!
//! Threading model (mirrors the specified `Hotkey`/`IMessageFilter` design):
//! - OS hotkey callbacks arrive on the backend's input thread
//!   (`PlatformHost::try_register_hotkey`'s `FnMut`). They only touch
//!   `Arc`/`Mutex` state and spawn the playback worker via
//!   `PlaybackEngine::start` — no UI thread needed, like C# where
//!   `PreFilterMessage` runs `Replay` synchronously on the message loop.
//!   DIVERGENCE: C# runs `Replay` on the UI thread; here it runs on the
//!   hotkey thread. `PlaybackEngine` is `Send + Sync` so this is safe,
//!   but UI-bound `PlaybackHost` prompts must marshal themselves.
//! - `PlaybackFinished` -> `register_all()` re-arms every enabled
//!   hotkey, exactly like `frmPlay_PlaybackFinished`.
//!
//! Playback host: the specified `PlaybackForm` supplies `IPlaybackHost` UI
//! callbacks (message boxes, prompts, the playback window itself).
//! [`LauncherPlaybackHost`] below is that implementation: it loads
//! commands straight into `PlaybackEngine` — the visible
//! `PlaybackForm` strip is driven by the
//! launcher binary from [`LauncherRuntime::drain_playback_events`] /
//! [`playback_env`] / [`playback_strip_visible`] (same
//! `PlaybackStripState` glue as the recorder's `main.rs`).
//!
//! Single instance: [`try_acquire_instance`] takes the launcher mutex
//! equivalent (`InstanceKind::Launcher` -> `{41758B52-...}` lock file);
//! a second instance should call [`forward_show_me`] and exit — the
//! first instance's [`InstanceServer`] delivers a [`ShowMeRequest`] to
//! [`LauncherRuntime::request_show`] (the launcher's `ShowMe()` only
//! restores the window; it never loads a file, so `path`/flags are
//! ignored — recorder-only semantics).
//!
//! TRAY DIVERGENCE: Slint has no `NotifyIcon`. The "Minimize to tray"
//! button hides the window (`LauncherWindow.hidden`); the tray icon +
//! "Show Hotkey Macro Launcher tool"/"Exit" menu are exposed as
//! [`LauncherRuntime::set_show_handler`] / [`set_exit_handler`] callbacks
//! plus [`request_show`] / [`request_exit`]. A future tray integration
//! (e.g. the `tray-icon` crate) calls `request_show`/`request_exit`;
//! until then the window simply hides and the callbacks are the contract.

use std::io;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::thread::ThreadId;

use openrecorder_engine::backends;
use openrecorder_engine::collection::{FileMacroParser, MacroCommandsCollection};
use openrecorder_engine::host::{PlatformHost, PlaybackHost};
use openrecorder_engine::mcr;
use openrecorder_engine::playback::{PlaybackEngine, PlaybackEvent};
use openrecorder_engine::primitives::{
    canonical_hotkey_vk, hotkey_chords_collide, HotkeyModifiers,
};
use openrecorder_engine::settings::Settings;
use openrecorder_engine::settings_store;
use openrecorder_engine::single_instance::{
    forward_to_instance, AcquireError, InstanceKind, InstanceServer, ShowMeRequest,
    SingleInstanceGuard,
};

#[cfg(test)]
use crate::launcher::rows_from_entries;
use crate::dialog_text::{
    backend_warning_dialog_texts, bounded_display_line, bounded_error_line,
};
use crate::launcher::{main_hotkey_conflict, LauncherStore};
use crate::record_play::UiRequest;
#[cfg(test)]
use crate::LauncherRow;

/// Row-id space shared with the launcher bin (`openrecorder-launcher.rs`).
/// Live list rows use the store entry index; GHOST rows — the sorted-
/// delete orphans whose `ListViewItem.Tag` `MacroHotkey` was removed from
/// `HotkeyCollection` but whose item stays visible/replayable until
/// restart (`Items.Remove(val)` only drops the clicked item) — use
/// ids at or above this base into the bin's ghost snapshot table.
/// `playing_index`/`last_replay_index` store these ids as `i64` so a
/// ghost row can carry the play-again tint like a live row.
pub const GHOST_ROW_ID_BASE: usize = usize::MAX / 4;

/// `on_fatal` sink — `Program.Main`'s `ExceptionForm` path.
type FatalCallback = dyn Fn(String) + Send + Sync;

/// Reentrant mutex serializing launcher hotkey dispatch against
/// entry/ghost mutation. A press dispatch holds it across its
/// arming-generation check, revalidation and the replay start, so
/// a disable/delete/edit on another thread cannot slip between
/// the check and the start (the press would replay a macro the
/// user just disabled, deleted or edited). Mutation and
/// registration paths take it before touching entry/ghost state
/// and invalidate the chord's generation inside it. Reentrant
/// because dispatch re-enters through `replay`'s unregister-all /
/// ghost suspend, and mutations nest through duplicate promotion.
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

/// The fatal text for a macro file that could not be read/parsed,
/// shown in the exception dialog. Both halves are bounded escaped
/// lines (see [`bounded_display_line`]); an ordinary path and error
/// render exactly as the plain interpolation did.
fn macro_file_error_text(
    action: &str,
    path: &std::path::Path,
    error: &dyn std::fmt::Display,
) -> String {
    format!(
        "cannot {action} macro '{}': {}",
        crate::file_drop::path_notice_line(path),
        bounded_error_line(error)
    )
}

/// Body of the stored-duplicate-chord warning: one line per chord
/// group naming the entries that share it. Stored paths are
/// untrusted display text, so each renders as a bounded escaped
/// line, and both the paths per group and the groups listed are
/// capped (with the omitted count stated) — a hand-edited store
/// can hold thousands of enabled duplicates, and naming every one
/// would hand the dialog an unbounded body. An ordinary store
/// renders exactly as the plain join did.
fn duplicate_chord_warning_text(groups: &[(String, Vec<String>)]) -> String {
    const MAX_GROUPS_SHOWN: usize = 8;
    const MAX_PATHS_SHOWN: usize = 8;
    let mut lines: Vec<String> = groups
        .iter()
        .take(MAX_GROUPS_SHOWN)
        .map(|(display, paths)| {
            let mut shown: Vec<String> = paths
                .iter()
                .take(MAX_PATHS_SHOWN)
                .map(|path| bounded_display_line(path))
                .collect();
            if paths.len() > MAX_PATHS_SHOWN {
                shown.push(format!(
                    "\u{2026}and {} more",
                    paths.len() - MAX_PATHS_SHOWN
                ));
            }
            format!("{display}: {}", shown.join(", "))
        })
        .collect();
    if groups.len() > MAX_GROUPS_SHOWN {
        lines.push(format!(
            "\u{2026}and {} more hotkey group(s) with duplicate entries were not listed.",
            groups.len() - MAX_GROUPS_SHOWN
        ));
    }
    format!(
        "Warning: multiple enabled launcher entries share the same \
         hotkey, so only the first of each group will respond:\n\n{}\n\n\
         Disable or remove the first entry and the next enabled entry \
         with that hotkey takes over automatically. To use both \
         macros, give one of them a different hotkey.",
        lines.join("\n")
    )
}

/// Shared runtime state — everything behind `Arc` so hotkey callbacks,
/// the playback worker and the UI thread can all reach it (same pattern
/// as `PlaybackEngine`'s `Shared`).
struct Inner {
    store: Mutex<LauncherStore>,
    /// ONE backend instance shared between hotkey registration and the
    /// playback engine — required because the macOS backend keeps
    /// per-instance hotkey dispatch state (`GlobalHotKeyEvent` handler +
    /// callback map). See `PlaybackEngine::new_shared`.
    host: Arc<dyn PlatformHost>,
    engine: PlaybackEngine,
    /// C# effectively serialises replay by unregistering all hotkeys
    /// during playback; the `Play` toolbar button can still fire, so we
    /// keep an explicit re-entrancy guard (documented divergence: C#'s
    /// second `Replay` would open a second `PlaybackForm`). Ghost chords
    /// are the exception — C# has NO guard for them at all (a deleted
    /// `MacroHotkey` keeps its OS registration during playback and a
    /// press spawns a concurrent `PlaybackForm`), so presses landing
    /// while `playing` are queued in `pending_ghost_replays` and
    /// replayed FIFO from `playback_finished` — the closest semantic a
    /// single-engine port can offer (see `hotkey_pressed`).
    playing: AtomicBool,
    /// Ghost-chord presses that arrived while `playing` — C# would run
    /// each as its own concurrent `PlaybackForm`; this implementation's single
    /// `PlaybackEngine` can't, so they replay sequentially after the
    /// current run finishes (drained in `playback_finished`).
    /// Queued presses carry the ghost ROW id so deleting that ghost
    /// row can purge its not-yet-run presses (`remove_ghost`), plus
    /// the arming generation (and its chord) the press was accepted
    /// under: disabling, deleting or editing the ghost while the
    /// press waits invalidates that generation, and the drain
    /// drops the press instead of replaying the current snapshot.
    pending_ghost_replays: Mutex<
        std::collections::VecDeque<(Option<usize>, crate::launcher::HotkeyEntry, (i32, i32), u64)>,
    >,
    /// Serializes hotkey dispatch (generation check + revalidation
    /// + replay start) against every entry/ghost mutation and
    /// (un)registration — see [`ReentrantMutex`].
    hotkey_ops: ReentrantMutex,
    /// Live arming generation per registered chord. Each OS
    /// registration installs a fresh generation and its callback
    /// captures it; unregistering (disable/delete/edit/unregister-
    /// all/suspend) removes it, so a press the backend accepted
    /// under an older arming but that dispatches after a
    /// disable/delete/edit — even one followed by a re-arm of the
    /// same chord — is dropped instead of replaying. Keyed by the
    /// exact registered `(vk, modifier)`; `chord_held` guarantees
    /// at most one holder per effective chord.
    arming_generations: Mutex<std::collections::HashMap<(i32, i32), u64>>,
    next_arming_generation: AtomicU64,
    /// Row id currently playing (-1 = none) — UI status tint. Holds a
    /// store index for live rows or a [`GHOST_ROW_ID_BASE`] id for a
    /// ghost row (see that const); `i64` because ghost ids exceed `i32`.
    playing_index: AtomicI64,
    /// Row id of the last `replay()` — `playback_finished` clears
    /// `playing_index`, but the strip's Play-again (`pause_resume` on a
    /// stopped engine -> `StartPlayback`) restarts the SAME loaded macro
    /// and needs the row tint back (C# keeps one PlaybackForm whose
    /// Play-again never loses the entry association).
    last_replay_index: AtomicI64,
    /// Monotonic id of the current/last `Replay()` run — incremented
    /// once per fresh `MacroHotkey.Replay` (a NEW `PlaybackForm` in C#),
    /// NOT on Play-again restarts (`StartPlayback` on the same form).
    /// The strip glue keys `NotifyStarted` off this so a restarted run
    /// keeps the stale `lblPlayCount`/`tbtnPlayPause` text like C#.
    playback_run: AtomicU64,
    /// The strip's Close button (or an OS close) dismissed the
    /// current run's strip. The window only hides on the next shell
    /// tick after `Finished`, so its Pause/Play button stays
    /// clickable in that window; a click there must not restart the
    /// macro the user just closed (the recorder strip's
    /// `playback_strip_dismissed`). Cleared by the next fresh
    /// `replay()` — a new session's strip is not dismissed.
    playback_strip_dismissed: AtomicBool,
    /// Depth counter for playback-start critical sections
    /// (`replay` and the strip Play-again restart). An OS close
    /// of the playback strip landing inside one must keep the
    /// strip shown: `replay` arms `playing` before the file load
    /// / `engine.start()`, so the strip can already be up while
    /// a stop would still be overtaken by the start, and hiding
    /// would strand the newborn run with no stop/pause control
    /// (the tick's shown-latch never re-shows the strip).
    playback_starting: AtomicU64,
    /// Weak self-ref for hotkey/Finished callbacks (installed post-`Arc`).
    me: Mutex<Weak<Inner>>,
    /// Fatal-error sink — `Program.Main`'s catch shows `ExceptionForm`
    /// (`ex.ToString()`) then the process exits. Fired for `.mcr` parse
    /// failures inside `Replay`, which propagate out of the hotkey/UI
    /// callback in the specified behaviour.
    on_fatal: Mutex<Option<Arc<FatalCallback>>>,
    on_show: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    on_exit: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// Engine events queued for the UI thread (the PlaybackForm strip
    /// consumes them like `RecorderApp::on_playback_event` does).
    playback_events: Mutex<Vec<PlaybackEvent>>,
    /// `IPlaybackHost` UI requests (message boxes, Yes/No, prompts) queued
    /// by [`LauncherPlaybackHost`] for the launcher binary to drain and
    /// service with real dialogs — the launcher's `PlaybackForm`.
    ui_requests: Mutex<Vec<UiRequest>>,
    /// Backend warnings already surfaced, as rendered dialog lines
    /// (see [`backend_warning_dialog_texts`]).
    seen_backend_warnings: Mutex<std::collections::HashSet<String>>,
    /// One-shot latch for the no-hotkey-backend warning queued by
    /// [`Inner::register_entry_at`] on platforms where EVERY
    /// `try_register_hotkey` fails (the headless fallback host) — without
    /// it `register_all` would queue one dialog per entry.
    #[cfg(all(not(target_os = "macos"), not(windows)))]
    hotkey_registration_warned: AtomicBool,
    /// Chords already surfaced by the stored-duplicate warning (see
    /// [`Inner::warn_stored_duplicates`]) — `register_all` runs at
    /// startup, after every playback and around dialogs, so without
    /// this latch a stored duplicate pair would queue a modal
    /// warning on every pass.
    duplicate_chords_warned: Mutex<std::collections::HashSet<(i32, i32)>>,
    /// Chords already surfaced by the stored main-hotkey-conflict
    /// warning (see [`Inner::warn_main_hotkey_conflicts`]) — same
    /// once-per-runtime latch as `duplicate_chords_warned`.
    main_conflicts_warned: Mutex<std::collections::HashSet<(i32, i32)>>,
    /// Deleted entries whose orphaned `MacroHotkey` is still alive. C#
    /// `HotkeyCollection.RemoveAt` never calls `UnregisterHotkey`, so a
    /// registered entry's OS hotkey keeps firing the removed
    /// `MacroHotkey` (and squats the chord against re-registration)
    /// until process exit — and ANY deleted entry whose `ListViewItem`
    /// survives as a ghost row keeps a live orphan whose checkbox can
    /// re-arm the chord via `IsEnabled` -> `RegisterHotkey`, registered
    /// or not.
    ghosts: Mutex<Vec<GhostHotkey>>,
    /// Depth of modal launcher dialogs (EditHotkey / Settings)
    /// currently capturing a chord — see
    /// [`Inner::suspend_hotkeys_for_dialog`]. While non-zero no
    /// launcher chord (live entry, ghost, or the engine's
    /// abort/pause pair) may arm: a press of an existing chord is
    /// the user capturing it, not invoking it. Mirrored into the
    /// engine's own playback-chord suspend so engine re-arms
    /// (playback start, WAIT FOR USER resume, Settings apply)
    /// refuse the same way.
    dialog_hotkey_suspend: AtomicU64,
    /// Live-entry chords parked while a wait owns the same
    /// chord as its resume key: the entry was armed (or a
    /// dialog resume / enable / add tried to arm it) while
    /// the wait held the chord, so its registration would
    /// fail as a duplicate and the claim would be lost. The
    /// wait tail re-arms the first still-enabled claimant
    /// per chord exactly once; a claimant disabled, deleted
    /// or edited meanwhile is revalidated there and drops.
    wait_deferred_entry_chords: Mutex<Vec<(i32, i32)>>,
}

/// A deleted entry's orphaned `MacroHotkey` — see [`Inner::ghosts`].
#[derive(Clone)]
struct GhostHotkey {
    /// The bin's ghost ROW id (`GHOST_ROW_ID_BASE` + snapshot slot) —
    /// the `ListViewItem.Tag` identity [`Inner::set_ghost_enabled`] /
    /// [`Inner::ghost_update`] key on. NOT the chord: two deleted
    /// entries can share a display chord (one armed, one not) and C#'s
    /// per-row `Tag` never aliases. `None` for registered-squat ghosts
    /// whose `ListViewItem` did NOT survive the delete — no row means
    /// no checkbox/edit path; only `chord_held`/`hotkey_pressed` see it.
    ghost_row: Option<usize>,
    /// The entry snapshot: the fields the ghost ROW displays, kept in
    /// sync with the bin's `ghosts` slot by [`Inner::ghost_update`].
    /// `vk`/`modifier` can diverge from `armed` after a hotkey edit —
    /// see `armed`. NOTE: the snapshot's `registered` field is
    /// vestigial — `HotkeyEntry.registered` models the LIVE store
    /// entries' `Hotkey.Registered` flag; for ghosts `armed` is the
    /// source of truth and nothing reads `entry.registered`.
    entry: crate::launcher::HotkeyEntry,
    /// The chord actually armed at the OS — the `RegisterHotKey`
    /// arguments — `Some` while the ghost holds an OS registration;
    /// `None` while C#'s `_hotkey.Registered` is false (never
    /// registered, disabled, or a failed `GetCanRegister` probe). Differs from
    /// `(entry.vk, entry.modifier)` in the window
    /// `EditHotkeyForm.btnOK_Click` creates by assigning `KeyCode`
    /// FIRST — firing `Hotkey.Reregister` while `Modifiers` still holds
    /// the pre-edit value — and `Modifiers` SECOND, an auto-property
    /// that never re-registers (the specification field order;
    /// the specification `KeyCode` setter vs `Modifiers` auto-property).
    armed: Option<(i32, i32)>,
    /// `armed` chord temporarily yielded to playback: a ghost whose
    /// chord equals the abort/pause chord is unregistered for the
    /// run (ghosts survive `UnregisterAllHotkeys`, so without this
    /// the engine's abort/pause registration fails on the taken
    /// chord and the ghost press queues a replay instead of
    /// aborting/pausing) and re-registered by `playback_finished`.
    /// While suspended the OS registration on `armed` — if any —
    /// belongs to the engine, so teardown paths must not unregister
    /// it. `armed` stays `Some` so `chord_held` keeps other entries
    /// from stealing the chord mid-run.
    suspended: bool,
    /// `armed` chord temporarily dropped while a modal launcher
    /// dialog captures a chord (EditHotkey / Settings): ghosts
    /// survive `UnregisterAllHotkeys`, so without this pressing
    /// the ghost chord to capture it would replay the deleted
    /// entry's macro instead. Unlike `suspended` nobody else
    /// owns the OS chord meanwhile; re-registered by the dialog
    /// resume. Can combine with `suspended` (edited onto the
    /// abort chord mid-run while a dialog is open) — the dialog
    /// resume then leaves the yield to `playback_finished`.
    dialog_suspended: bool,
    /// `armed` chord temporarily yielded to a wait whose
    /// resume key is the same chord: the wait owns the OS
    /// registration meanwhile, so teardown paths must not
    /// unregister it, and the wait tail (or playback finish)
    /// re-registers the ghost exactly once. Can combine with
    /// `dialog_suspended` (the wait claimed the chord while
    /// a dialog held it down); the dialog resume then leaves
    /// the yield to the wait tail.
    wait_suspended: bool,
}

impl Inner {
    fn store_lock(&self) -> std::sync::MutexGuard<'_, LauncherStore> {
        self.store.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Clone of the self weak-ref for `'static` callbacks.
    fn weak(&self) -> Weak<Inner> {
        self.me.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Install a fresh arming generation for `vk`/`mods` and build
    /// the press callback capturing it. Callers hold `hotkey_ops`
    /// and pass the callback to `try_register_hotkey`; on failure
    /// they call [`Self::disarm_generation_if`] so no generation
    /// outlives a registration that never happened.
    fn press_callback(&self, vk: i32, mods: i32) -> (u64, Box<dyn FnMut() + Send>) {
        let generation = self.next_arming_generation.fetch_add(1, Ordering::SeqCst) + 1;
        self.arming_generations
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert((vk, mods), generation);
        let weak = self.weak();
        let callback = Box::new(move || {
            if let Some(inner) = weak.upgrade() {
                inner.hotkey_pressed(vk, mods, generation);
            }
        });
        (generation, callback)
    }

    /// Invalidate the arming generation of `vk`/`mods`: a press
    /// accepted under it that has not dispatched yet (or a ghost
    /// press queued during playback) drops instead of replaying.
    /// Callers hold `hotkey_ops` and call this before/with the OS
    /// unregister or state change that ends the arming — never
    /// when another holder keeps the same OS registration.
    fn invalidate_generation(&self, vk: i32, mods: i32) {
        self.arming_generations
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&(vk, mods));
    }

    /// [`Self::invalidate_generation`] only if `generation` is
    /// still the installed one (failed-registration cleanup must
    /// not clear a successor arming).
    fn disarm_generation_if(&self, vk: i32, mods: i32, generation: u64) {
        let mut generations = self
            .arming_generations
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if generations.get(&(vk, mods)) == Some(&generation) {
            generations.remove(&(vk, mods));
        }
    }

    fn generation_current(&self, vk: i32, mods: i32, generation: u64) -> bool {
        self.arming_generations
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&(vk, mods))
            == Some(&generation)
    }

    /// `true` while a playback start (`replay` or a strip
    /// Play-again restart) is between entry and return.
    fn playback_start_in_progress(&self) -> bool {
        self.playback_starting.load(Ordering::SeqCst) > 0
    }

    /// Run `f` inside a `playback_starting` scope; the depth is
    /// dropped on every exit and a panic is resumed after the
    /// drop so it can't wedge strip closes forever. Scopes nest
    /// safely (counter).
    fn with_playback_starting<R>(&self, f: impl FnOnce() -> R) -> R {
        self.playback_starting.fetch_add(1, Ordering::SeqCst);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
        self.playback_starting.fetch_sub(1, Ordering::SeqCst);
        match result {
            Ok(r) => r,
            Err(payload) => std::panic::resume_unwind(payload),
        }
    }

    fn emit_fatal(&self, text: String) {
        // Clone the callback out and drop the lock before invoking —
        // a re-entrant emit_fatal would deadlock on the held guard, and
        // a panicking callback must not skip the caller's rearm tail.
        let f = self
            .on_fatal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(f) = f {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(text)));
        }
    }

    /// Queue a `MessageBox.Show(text, "Warning")` for the launcher
    /// binary's dialog drain — the duplicate-LABEL warning is modal in
    /// both references (specified `MacroCommandsCollection` + cross-platform design
    /// `PlaybackForm.ShowMessage`), not a stderr line.
    fn queue_warning_message(&self, text: &str) {
        self.ui_requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(UiRequest::ShowMessageTitled {
                text: text.to_string(),
                title: "Warning".to_string(),
            });
    }
}

/// Shared slot that lets [`LauncherPlaybackHost`] reach `Inner` (engine +
/// UI-request queue) without forming an `Arc` cycle. The engine — and thus
/// the host — is built BEFORE `Inner` exists, so the back-reference is a
/// `Weak` filled in by [`LauncherRuntime::new`] after `with_hosts` returns.
#[derive(Default)]
struct PlaybackLink {
    inner: Mutex<Option<Weak<Inner>>>,
}

/// `IPlaybackHost` for launcher playback — the implementation of the launcher's
/// `PlaybackForm`. Mirrors the recorder's `AppPlaybackHost`
/// (`record_play.rs`): engine control methods delegate to `inner.engine`,
/// and UI-bound prompts/messages are queued as [`UiRequest`]s for the
/// launcher binary to service with real dialogs.
///
/// This replaces the generic headless playback host, whose
/// `is_stopped()` defaulted to `true` — silently skipping every
/// DELAY/WAIT — and whose prompt callbacks returned empty defaults
/// instead of showing dialogs.
struct LauncherPlaybackHost {
    link: Arc<PlaybackLink>,
}

impl LauncherPlaybackHost {
    fn inner(&self) -> Option<Arc<Inner>> {
        self.link
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()?
            .upgrade()
    }

    fn push(&self, request: UiRequest) {
        if let Some(inner) = self.inner() {
            inner
                .ui_requests
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(request);
        }
    }
}

impl PlaybackHost for LauncherPlaybackHost {
    /// `PlaybackForm.IsStopped => _engine.IsStopped`.
    fn is_stopped(&self) -> bool {
        match self.inner() {
            Some(inner) => inner.engine.is_stopped(),
            None => true,
        }
    }

    /// `PauseRequested => _engine.Pause()`.
    fn pause_playback(&mut self) {
        if let Some(inner) = self.inner() {
            inner.engine.pause();
        }
    }

    /// `ResumeRequested => _engine.Resume()`.
    fn resume_playback(&mut self) {
        if let Some(inner) = self.inner() {
            inner.engine.resume();
        }
    }

    /// `StopRequested => _engine.Stop()`.
    fn stop_playback(&mut self) {
        if let Some(inner) = self.inner() {
            inner.engine.stop();
        }
    }

    /// `PausePlayWaitForUser`: the engine proxy already performs the
    /// guarded per-chord unregister (`PlaybackForm.PausePlayWaitForUser`
    /// unregisters `_hkAbort`/`_hkPause` by their `Registered` flags) —
    /// unregistering the *settings* chords here would kill a foreign
    /// hotkey when registration failed or the settings changed
    /// mid-playback. Only the mouse poll needs the host call.
    fn pause_play_wait_for_user(&mut self) {
        if let Some(inner) = self.inner() {
            inner.engine.stop_mouse_pause_polling();
            // `PlaybackForm.WaitForUser(true)` updates the strip the
            // launcher displays — queue it for the bin's strip state.
            self.push(UiRequest::PlaybackWaitUser { waiting: true });
        }
    }

    /// `ResumePlayWaitForUser`: `_engine.RegisterPlaybackHotkeys()`.
    /// The mouse-poll restart is engine-side — `PlaybackProxy::
    /// resume_play_wait_for_user` calls `Shared::restart_mouse_pause_polling`
    /// right after this host callback, so a host-side call here would
    /// spawn a second mouse-poll generation.
    fn suspend_hotkeys_for_wait_user(&mut self, resume_chord: Option<(i32, HotkeyModifiers)>) {
        let (Some(inner), Some((vk, mods))) = (self.inner(), resume_chord) else {
            return;
        };
        // Contain a backend fault in the yield: the wait then
        // arms (or warns and skips) as before, and the parked
        // claim still restores at the tail / playback finish.
        if let Err(e) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            inner.yield_hotkeys_for_wait_user(vk, mods);
        })) {
            inner.emit_fatal(crate::dialog_shell::panic_text(&*e));
        }
    }

    fn resume_play_wait_for_user(&mut self) {
        if let Some(inner) = self.inner() {
            // The wait chords already drained engine-side, so a
            // launcher claimant parked on the resume chord
            // re-arms now — before the abort/pause yield below,
            // so a claimant on one of those chords yields again
            // instead of shadowing the engine re-arm.
            inner.restore_wait_suspended_hotkeys();
            // Settings may have moved abort/pause onto an armed
            // ghost chord while WAIT FOR USER owned the chords.
            inner.suspend_ghosts_on_playback_chords();
            inner.engine.register_playback_hotkeys();
            self.push(UiRequest::PlaybackWaitUser { waiting: false });
        }
    }

    /// Engine error reports — modal like the recorder's
    /// `AppPlaybackHost::show_message`: the worker blocks until the
    /// error box is dismissed instead of injecting behind it or
    /// queueing one box per REPEAT iteration. A dropped queue
    /// (launcher exiting) releases the worker.
    fn show_message(&self, text: &str) {
        let (tx, rx) = std::sync::mpsc::channel();
        self.push(UiRequest::ShowMessageModal {
            text: text.to_string(),
            reply: tx,
        });
        let _ = rx.recv();
    }

    /// Modal like the recorder's host: block until the captioned
    /// error box (RUN CSHARP reports) is dismissed. A dropped queue
    /// (launcher exiting) releases the worker.
    fn show_message_captioned(&self, text: &str, caption: &str) {
        let (tx, rx) = std::sync::mpsc::channel();
        self.push(UiRequest::ShowMessageTitledModal {
            text: text.to_string(),
            title: caption.to_string(),
            reply: tx,
        });
        let _ = rx.recv();
    }

    /// `TopMostMessageBox` — modal OK; the worker blocks on `recv`.
    fn show_message_blocking(&self, text: &str) {
        let (tx, rx) = std::sync::mpsc::channel();
        self.push(UiRequest::ShowMessageModal {
            text: text.to_string(),
            reply: tx,
        });
        let _ = rx.recv();
    }

    /// `ConfirmRequested` — modal Yes/No; `false` when the UI never answers.
    fn confirm_yes_no(&self, text: &str) -> bool {
        let (tx, rx) = std::sync::mpsc::channel();
        self.push(UiRequest::ConfirmYesNo {
            text: text.to_string(),
            reply: tx,
        });
        rx.recv().unwrap_or(false)
    }

    fn prompt_string(&self, text: &str, multiline: bool) -> String {
        let (tx, rx) = std::sync::mpsc::channel();
        self.push(UiRequest::PromptString {
            text: text.to_string(),
            multiline,
            reply: tx,
        });
        rx.recv().unwrap_or_default()
    }

    fn prompt_int(&self, text: &str, default_value: i32) -> i32 {
        let (tx, rx) = std::sync::mpsc::channel();
        self.push(UiRequest::PromptInt {
            text: text.to_string(),
            default_value,
            reply: tx,
        });
        rx.recv().unwrap_or(default_value)
    }

    /// `RunOnUiThread` — the launcher binary drains and runs it.
    fn run_on_ui_thread(&self, action: Box<dyn FnOnce() + Send>) {
        self.push(UiRequest::RunOnUiThread(action));
    }
}

/// Cheap-cloneable handle to the launcher runtime (all state is `Arc`).
#[derive(Clone)]
pub struct LauncherRuntime {
    inner: Arc<Inner>,
}

impl LauncherRuntime {
    /// Production constructor: platform backend via
    /// [`backends::create_host`], playback host = [`LauncherPlaybackHost`]
    /// (the launcher's `PlaybackForm` port — real engine control + UI
    /// prompts), settings/hotkeys from the JSON stores. Panics on OSes
    /// without a backend (same as the recorder).
    pub fn new() -> Self {
        let host: Arc<dyn PlatformHost> = Arc::from(backends::create_host());
        let link = Arc::new(PlaybackLink::default());
        let playback = Box::new(LauncherPlaybackHost {
            link: Arc::clone(&link),
        });
        let settings = launcher_engine_settings(&settings_store::load_settings());
        let runtime = Self::with_hosts(LauncherStore::load(), host, playback, settings);
        // The engine (and its playback host) was built before `Inner`
        // existed — hand the host its `Weak<Inner>` back-reference now.
        *link.inner.lock().unwrap_or_else(|e| e.into_inner()) = Some(runtime.inner.weak());
        runtime
    }

    /// Test/injection constructor — same shape as `PlaybackEngine::new`
    /// but the platform host is shared (`Arc`) so hotkey registration and
    /// playback see one backend.
    pub fn with_hosts(
        store: LauncherStore,
        host: Arc<dyn PlatformHost>,
        playback: Box<dyn PlaybackHost>,
        settings: Settings,
    ) -> Self {
        let engine = PlaybackEngine::new_shared(Arc::clone(&host), playback, settings);
        // The strip form is disposed on finish (`playback_finished`
        // unregisters the chords and re-arms the entry hotkeys):
        // invalidate at finish, before the emit, so a pause press
        // queued during the run cannot dispatch in between and
        // restart the completed macro under the re-armed entries.
        engine.set_invalidate_playback_chords_on_finish(true);
        let inner = Arc::new(Inner {
            store: Mutex::new(store),
            host,
            engine,
            playing: AtomicBool::new(false),
            playing_index: AtomicI64::new(-1),
            last_replay_index: AtomicI64::new(-1),
            playback_run: AtomicU64::new(0),
            playback_strip_dismissed: AtomicBool::new(false),
            playback_starting: AtomicU64::new(0),
            me: Mutex::new(Weak::new()),
            on_fatal: Mutex::new(None),
            on_show: Mutex::new(None),
            on_exit: Mutex::new(None),
            playback_events: Mutex::new(Vec::new()),
            ui_requests: Mutex::new(Vec::new()),
            seen_backend_warnings: Mutex::new(std::collections::HashSet::new()),
            #[cfg(all(not(target_os = "macos"), not(windows)))]
            hotkey_registration_warned: AtomicBool::new(false),
            duplicate_chords_warned: Mutex::new(std::collections::HashSet::new()),
            main_conflicts_warned: Mutex::new(std::collections::HashSet::new()),
            ghosts: Mutex::new(Vec::new()),
            dialog_hotkey_suspend: AtomicU64::new(0),
            wait_deferred_entry_chords: Mutex::new(Vec::new()),
            pending_ghost_replays: Mutex::new(std::collections::VecDeque::new()),
            hotkey_ops: ReentrantMutex::new(),
            arming_generations: Mutex::new(std::collections::HashMap::new()),
            next_arming_generation: AtomicU64::new(0),
        });
        *inner.me.lock().unwrap_or_else(|e| e.into_inner()) = Arc::downgrade(&inner);

        // Queue every event for the strip UI FIRST (Finished is
        // forwarded too so the strip can flip to "Stopped."). Order
        // matters: `playback_finished` can start a fresh replay
        // (queued ghost chord) from inside the `Finished` emit, and
        // that replay clears the queue (see `replay`) — queueing
        // after it would append the OLD run's `Finished` behind the
        // new run's events, flipping the live strip to "Stopped.".
        let weak = Arc::downgrade(&inner);
        inner.engine.add_event_handler(move |event| {
            if let Some(inner) = weak.upgrade() {
                inner
                    .playback_events
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(event);
            }
        });
        // C# frmPlay_PlaybackFinished: dispose PlaybackForm +
        // MacroHotkeyCollection.RegisterAllHotkeys.
        let weak = Arc::downgrade(&inner);
        inner.engine.add_event_handler(move |event| {
            if let PlaybackEvent::Finished { .. } = event {
                if let Some(inner) = weak.upgrade() {
                    inner.playback_finished();
                }
            }
        });
        Self { inner }
    }

    // ---------------- store access --------------------------------------

    /// Snapshot of the persisted store (entries + `StartLauncherMinimized`).
    pub fn store(&self) -> LauncherStore {
        self.inner.store_lock().clone()
    }

    pub fn entries(&self) -> Vec<crate::launcher::HotkeyEntry> {
        self.inner.store_lock().entries.clone()
    }

    /// Entry count without cloning the `HotkeyEntry` vec — the launcher
    /// tick polls this every frame (`needs_refresh` signature check) and
    /// `entries()` would deep-clone every entry ~20x/s just for a `len()`.
    pub fn entries_len(&self) -> usize {
        self.inner.store_lock().entries.len()
    }

    /// [`LauncherRow`] model for `LauncherWindow.rows` (`playing` marks
    /// the row whose macro is currently replaying). Test-only: the
    /// launcher binary builds its row model itself in
    /// `refresh_rows` (it must interleave ghost rows), so nothing in
    /// production calls this.
    #[cfg(test)]
    pub fn rows(&self) -> Vec<LauncherRow> {
        let playing = self.playing_index();
        rows_from_entries(&self.entries(), playing)
    }

    /// `btnNew_Click` + `MacroHotkeyCollection.Add` — appends a blank
    /// entry (`Hotkey.Empty`, enabled, empty path). Uncapped, like C# —
    /// always succeeds, so the index is returned directly (the specified
    /// `Add` has no failure path; the old `Option`'s `None` arm was
    /// unreachable).
    pub fn add_entry(&self, entry: crate::launcher::HotkeyEntry) -> usize {
        let _ops = self.inner.hotkey_ops.lock();
        let index = {
            let mut store = self.inner.store_lock();
            store.entries.push(entry);
            store.entries.len() - 1
        };
        self.inner.register_entry_at(index);
        index
    }

    /// `btnDelete_Click` — removes the entry with NO surviving
    /// `ListViewItem` (hidden orphan). `HotkeyCollection.RemoveAt`
    /// does NOT unregister the OS hotkey: the removed `MacroHotkey`
    /// stays live until `~Hotkey`'s finalizer frees it at GC time —
    /// Rust has no finalizer, so [`Self::remove_entry_remap`] with
    /// `ghost_row: None` unregisters a registered entry's chord
    /// deterministically at delete (W2-L9). Playing/last-replay row
    /// ids shift down with the store compaction.
    pub fn remove_entry(&self, index: usize) -> Option<crate::launcher::HotkeyEntry> {
        self.remove_entry_remap(index, None)
    }

    /// [`Self::remove_entry`] plus the `playing_index`/`last_replay_index`
    /// remap for the store compaction. `ghost_row` is the launcher bin's
    /// ghost-row id ([`GHOST_ROW_ID_BASE`] + snapshot slot) when the
    /// deleted entry's `ListViewItem` survives as an orphan row — a row
    /// id pointing at `index` retargets to it so the play tint follows
    /// the orphan like C#'s `PlaybackForm` keeps running on the removed
    /// `MacroHotkey`. `None` means no `ListViewItem` survived — a
    /// hidden orphan, whose OS chord is freed at delete (the
    /// deterministic stand-in for C#'s `~Hotkey` finalizer; see the
    /// `entry.registered && ghost_row.is_none()` arm below).
    pub fn remove_entry_remap(
        &self,
        index: usize,
        ghost_row: Option<usize>,
    ) -> Option<crate::launcher::HotkeyEntry> {
        let _ops = self.inner.hotkey_ops.lock();
        let entry = {
            let mut store = self.inner.store_lock();
            if index >= store.entries.len() {
                return None;
            }
            store.entries.remove(index)
        };
        // `HotkeyCollection.RemoveAt` leaves the orphaned
        // `MacroHotkey` alive regardless of `Registered`: ANY entry
        // whose `ListViewItem` survived as a ghost row (`ghost_row`
        // Some) gets a runtime ghost — its checkbox drives `IsEnabled`
        // -> `RegisterHotkey`, so a deleted DISABLED or chord-conflicted
        // entry can still arm its chord. `armed` models
        // `_hotkey.Registered` (`None` = never armed). A registered
        // entry with NO surviving row is the hidden-orphan case handled
        // below (C# frees it via the `~Hotkey` finalizer; we unregister
        // deterministically — no finalizer exists).
        if entry.registered && ghost_row.is_none() {
            // Hidden orphan (no surviving `ListViewItem`): in C# the
            // orphaned `MacroHotkey`/`Hotkey` becomes GC-eligible and
            // `~Hotkey` calls `Unregister` at NONDETERMINISTIC GC time
            // — the chord keeps replaying until then.
            // Rust has no finalizer, so the deterministic approximation
            // of that end state is to free the chord NOW: it stops
            // replaying immediately instead of at some later GC point.
            // Residual divergence: C#'s orphan may keep firing for an
            // unbounded window; ours never does. (`armed` chords store
            // the RAW modifier — the `RegisterHotKey` fsModifiers value;
            // see `register_entry_at`.)
            // A press accepted before the delete must not dispatch
            // onto the duplicate promoted below.
            self.inner.invalidate_generation(entry.vk, entry.modifier);
            self.inner
                .host
                .unregister_hotkey(entry.vk, HotkeyModifiers(entry.modifier));
            // The freed chord goes to the next enabled duplicate
            // (stored pair) instead of staying dead until the next
            // `register_all`.
            self.inner.promote_duplicate(entry.vk, entry.modifier);
        } else if entry.registered || ghost_row.is_some() {
            // Deleted while a dialog suspend or a wait park
            // held its chord down: the entry reads unregistered
            // (the suspend/park cleared the flag), but its
            // claim was live before the park, so the ghost row
            // inherits the parked claim instead of losing the
            // chord at the resume. A shadowed duplicate does
            // not inherit — the surviving claimant keeps the
            // priority it already had.
            let dialog = self.inner.dialog_hotkeys_suspended();
            let wait = self
                .inner
                .wait_resume_chord_collides(entry.vk, entry.modifier);
            let deferred_claim = self
                .inner
                .wait_deferred_entry_chords
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .any(|(dvk, dmods)| {
                    hotkey_chords_collide(
                        entry.vk,
                        HotkeyModifiers(entry.modifier),
                        *dvk,
                        HotkeyModifiers(*dmods),
                    )
                });
            let other_claimant = self.inner.chord_held(entry.vk, entry.modifier)
                || self.inner.store_lock().entries.iter().any(|other| {
                    other.enabled
                        && hotkey_chords_collide(
                            other.vk,
                            HotkeyModifiers(other.modifier),
                            entry.vk,
                            HotkeyModifiers(entry.modifier),
                        )
                });
            let inherit = !entry.registered
                && entry.enabled
                && !entry.is_empty()
                && !matches!(entry.vk, 91 | 92)
                && (dialog || deferred_claim)
                && !other_claimant;
            if inherit && deferred_claim {
                self.inner
                    .wait_deferred_entry_chords
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .retain(|(dvk, dmods)| {
                        !hotkey_chords_collide(
                            entry.vk,
                            HotkeyModifiers(entry.modifier),
                            *dvk,
                            HotkeyModifiers(*dmods),
                        )
                    });
            }
            let armed = if entry.registered || inherit {
                Some((entry.vk, entry.modifier))
            } else {
                None
            };
            // Deleted mid-playback while armed on the abort/pause
            // chord (only reachable if it grabbed the chord in a
            // window where the engine had it unregistered): yield it
            // like `suspend_ghosts_on_playback_chords` so the
            // engine's re-arm is not shadowed.
            let suspended = armed.is_some_and(|(vk, mods)| {
                self.inner.playing.load(Ordering::SeqCst)
                    && self.inner.playback_chord_collides(vk, mods)
            });
            let wait_suspended = armed.is_some() && wait && !suspended;
            if (suspended || wait_suspended) && entry.registered {
                // The OS registration is the ghost's own (an
                // inherited park holds no OS chord): yield it.
                if let Some((vk, mods)) = armed {
                    self.inner.invalidate_generation(vk, mods);
                    self.inner.host.unregister_hotkey(vk, HotkeyModifiers(mods));
                }
            }
            // Unsuspended armed ghost: the OS registration (and its
            // arming generation) carries over unchanged — the ghost
            // row keeps replaying the same macro, so a press
            // accepted before the delete still belongs to it.
            self.inner
                .ghosts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(GhostHotkey {
                    ghost_row,
                    entry: entry.clone(),
                    armed,
                    suspended,
                    dialog_suspended: inherit && dialog,
                    wait_suspended,
                });
        }
        self.remap_playing_indices(index, ghost_row);
        Some(entry)
    }

    /// Shift `playing_index`/`last_replay_index` after `remove_entry`
    /// deleted store index `removed`: live row ids above it move down
    /// one; an id equal to it retargets to `ghost_row` or clears to -1
    /// (a deleted entry can't be "now playing" — but C# keeps the
    /// PlaybackForm running on the orphaned object, so the ghost row
    /// keeps the tint when one exists). Ghost row ids (>=
    /// [`GHOST_ROW_ID_BASE`]) and negative sentinels are untouched.
    fn remap_playing_indices(&self, removed: usize, ghost_row: Option<usize>) {
        for atomic in [&self.inner.playing_index, &self.inner.last_replay_index] {
            let cur = atomic.load(Ordering::SeqCst);
            let next = if cur < 0 {
                cur
            } else {
                match usize::try_from(cur) {
                    // Ghost row id or an unrepresentable value — the
                    // store compaction can't move it.
                    Ok(v) if v >= GHOST_ROW_ID_BASE => cur,
                    Ok(v) if v == removed => ghost_row.map(|g| g as i64).unwrap_or(-1),
                    Ok(v) if v > removed => cur - 1,
                    _ => cur,
                }
            };
            if next != cur {
                atomic.store(next, Ordering::SeqCst);
            }
        }
    }

    /// `EditHotkeyForm` OK path. `OpenForEditing` wraps the whole
    /// dialog in `UnregisterAllHotkeys`/`RegisterAllHotkeys` (the caller
    /// does that), so this only writes the entry — `registered` resets
    /// and the surrounding `register_all` re-arms it.
    pub fn update_entry(&self, index: usize, entry: crate::launcher::HotkeyEntry) {
        self.write_entry(index, entry);
    }

    /// Store-only write — no hotkey (un)registration of the NEW chord.
    /// Used by the `EditHotkeyForm` failed-OK path: `btnOK_Click`
    /// assigns `Macropath`/`KeyCode`/`Modifiers` even when the path is
    /// invalid (the close is cancelled but the mutation sticks), and
    /// hotkeys only re-register when the dialog finally closes.
    pub fn store_entry(&self, index: usize, entry: crate::launcher::HotkeyEntry) {
        self.write_entry(index, entry);
    }

    /// Shared body of [`Self::update_entry`]/[`Self::store_entry`].
    /// `OpenForEditing`'s UnregisterAll/RegisterAll contract already
    /// cleared every `registered` flag before the dialog opened, but
    /// the flag is forced off on the incoming entry anyway — a stale
    /// clone must not resurrect a chord claim the OS no longer honours
    /// — and a slot that still claims registration (contract violated)
    /// gets its OS chord dropped like `unregister_entry_at` would.
    fn write_entry(&self, index: usize, entry: crate::launcher::HotkeyEntry) {
        let _ops = self.inner.hotkey_ops.lock();
        let mut entry = entry;
        entry.registered = false;
        let stale = {
            let mut store = self.inner.store_lock();
            match store.entries.get_mut(index) {
                Some(slot) => {
                    let stale = if slot.registered {
                        Some((slot.vk, slot.modifier))
                    } else {
                        None
                    };
                    *slot = entry;
                    stale
                }
                None => return,
            }
        };
        if let Some((vk, mods)) = stale {
            self.inner.invalidate_generation(vk, mods);
            self.inner.host.unregister_hotkey(vk, HotkeyModifiers(mods));
            self.inner.promote_duplicate(vk, mods);
        }
    }

    /// `lstHotKeys_ItemChecked` -> `MacroHotkey.IsEnabled` setter:
    /// enabled registers the OS hotkey (`RegisterHotkey` ->
    /// `GetCanRegister` probe + `Register`), disabled unregisters it —
    /// but ONLY when `Hotkey.Registered` is set, so disabling a
    /// duplicate-chord entry that never registered is a no-op like C#.
    ///
    /// Returns `false` when enabling is refused because another
    /// enabled entry (or an armed ghost) already holds the exact
    /// chord: registration is first-wins, so the entry would stay
    /// checked but silently never fire. The entry stays disabled
    /// and the caller surfaces why. Only the disabled→enabled
    /// transition is refused — an already-enabled stored duplicate
    /// is never flipped off by a redundant enable.
    pub fn set_enabled(&self, index: usize, enabled: bool) -> bool {
        // Held across the enabled flip AND the (un)registration:
        // dispatch revalidation keys on `registered`, so flipping
        // `enabled` first must not leave a window where a queued
        // press still finds the entry armed.
        let _ops = self.inner.hotkey_ops.lock();
        let transition = {
            let store = self.inner.store_lock();
            let Some(e) = store.entries.get(index) else {
                return true;
            };
            if e.enabled == enabled {
                None
            } else {
                // Enabling onto the main window's Record /
                // Step-by-step chord refuses the same way (see
                // `main_hotkey_conflict`): first-wins against the
                // recorder process would leave one side silently
                // dead. The engine settings snapshot is the
                // backstop; the shell pre-checks the persisted
                // settings for the exact refusal text.
                let duplicate = enabled
                    && e.vk != 0
                    && (main_hotkey_conflict(e.vk, e.modifier, &self.inner.engine.settings())
                        .is_some()
                        || store.entries.iter().enumerate().any(|(i, other)| {
                            i != index
                                && other.enabled
                                && hotkey_chords_collide(
                                    other.vk,
                                    HotkeyModifiers(other.modifier),
                                    e.vk,
                                    HotkeyModifiers(e.modifier),
                                )
                        }));
                Some((e.vk, e.modifier, duplicate))
            }
        };
        if let Some((vk, modifier, duplicate)) = transition {
            if duplicate || (enabled && vk != 0 && self.inner.chord_held(vk, modifier)) {
                return false;
            }
            let mut store = self.inner.store_lock();
            if let Some(e) = store.entries.get_mut(index) {
                e.enabled = enabled;
            }
        }
        if enabled {
            self.inner.register_entry_at(index);
        } else {
            self.inner.unregister_entry_at(index);
        }
        true
    }

    /// Ghost-row checkbox (`lstHotKeys_ItemChecked` on an orphan row)
    /// — [`Inner::set_ghost_enabled`]. `ghost_row` is the row id
    /// (`GHOST_ROW_ID_BASE` + snapshot slot) — the `ListViewItem.Tag`
    /// identity, so ghosts sharing a display chord don't alias.
    /// Returns `false` when enabling is refused as a duplicate
    /// chord, like [`Self::set_enabled`].
    pub fn set_ghost_enabled(&self, ghost_row: usize, enabled: bool) -> bool {
        self.inner.set_ghost_enabled(ghost_row, enabled)
    }

    /// Enabled ghosts currently holding an OS chord, as entries
    /// carrying the ARMED chord — the holders an edit must not
    /// duplicate even though they are absent from the store.
    pub(crate) fn armed_ghost_entries(&self) -> Vec<crate::launcher::HotkeyEntry> {
        self.inner
            .ghosts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|g| g.entry.enabled)
            .filter_map(|g| {
                g.armed.map(|(vk, modifier)| crate::launcher::HotkeyEntry {
                    vk,
                    modifier,
                    enabled: true,
                    ..g.entry.clone()
                })
            })
            .collect()
    }

    /// Ghost-row hotkey-field commit — [`Inner::ghost_update`], the
    /// `Hotkey.Reregister` equivalent for orphan entries. `ghost_row`
    /// is the row id; `entry` is the committed snapshot.
    pub fn ghost_update(&self, ghost_row: usize, entry: &crate::launcher::HotkeyEntry) {
        self.inner.ghost_update(ghost_row, entry);
    }

    /// `btnDelete_Click` on a ghost ROW — [`Inner::remove_ghost`].
    /// `ghost_row` is the row id (`GHOST_ROW_ID_BASE` + snapshot slot).
    pub fn remove_ghost(&self, ghost_row: usize) {
        self.inner.remove_ghost(ghost_row);
    }

    /// `MainForm_FormClosing` -> `SaveHotkeysToRegistry`.
    pub fn save(&self) -> io::Result<()> {
        self.inner.store_lock().save()
    }

    /// `commit_settings` persistence — the JSON store plus the
    /// `StartLauncherMinimized` export, WITHOUT the HKCU `Hotkey{n}*`
    /// export. `SettingsForm.btnOk_Click` writes
    /// `StartLauncherMinimized` immediately but `SaveHotkeysToRegistry`
    /// (the only `Hotkey{n}*` writer) runs on `MainForm_FormClosing`, so
    /// the hotkey export is deferred to [`Self::save`] on the close
    /// path — see `LauncherStore::save_store`.
    pub fn save_store(&self) -> io::Result<()> {
        self.inner.store_lock().save_store().map(|_| ())
    }

    /// `Settings.StartMinimized && !_noMinimize` — see
    /// [`crate::launcher::starts_minimized`].
    pub fn starts_minimized(&self, args: &[String]) -> bool {
        crate::launcher::starts_minimized(&self.store(), args)
    }

    /// Persist `StartLauncherMinimized` (SettingsForm bead will own the
    /// UI; exposed now so the store round-trips).
    pub fn set_start_minimized(&self, value: bool) {
        self.inner.store_lock().start_minimized = value;
    }

    // ---------------- hotkey registration --------------------------------

    /// `MacroHotkeyCollection.RegisterAllHotkeys` — registers every
    /// non-empty enabled entry; registration failures (chord already
    /// taken) are ignored like `Hotkey.Register` returning false.
    pub fn register_all(&self) {
        self.inner.register_all();
    }

    /// `MacroHotkeyCollection.UnregisterAllHotkeys` — around edit and
    /// playback. Only entries whose `Hotkey.Registered` flag is set are
    /// unregistered; ghost hotkeys (deleted entries) keep their OS
    /// registration exactly like C#.
    pub fn unregister_all(&self) {
        self.inner.unregister_all_registered();
    }

    /// Modal-dialog suspend for the chord-capturing launcher
    /// dialogs (EditHotkey, Settings): drop EVERY launcher chord
    /// — live entries, deleted-entry ghosts (which survive
    /// [`Self::unregister_all`]), and the engine's abort/pause
    /// pair — so pressing an existing chord captures it instead
    /// of launching/aborting. Depth-counted; pair each call with
    /// [`Self::resume_hotkeys_after_dialog`]. While suspended,
    /// every arming path (playback finish, ghost enable/edit,
    /// duplicate promotion, Settings apply) parks or defers
    /// instead of registering, so nothing resurrects under the
    /// dialog.
    pub fn suspend_hotkeys_for_dialog(&self) {
        self.inner.suspend_hotkeys_for_dialog();
    }

    /// Counterpart of [`Self::suspend_hotkeys_for_dialog`]:
    /// re-arms ghosts, live entries and (for a still-live run)
    /// the abort/pause chords when the LAST suspend resolves.
    /// Safe no-op when no suspend is outstanding, so panic
    /// recovery may call it after an inner close already did.
    pub fn resume_hotkeys_after_dialog(&self) {
        self.inner.resume_hotkeys_after_dialog();
    }

    // ---------------- replay ----------------------------------------------

    /// `btnPlay_Click` / hotkey press — replay the
    /// entry at `index` (the selected row). Returns false when the entry
    /// is empty, its macro file is missing (`File.Exists` gate), another
    /// replay is running, or the `.mcr` fails to parse.
    pub fn replay_index(&self, index: usize) -> bool {
        let entry = {
            let store = self.inner.store_lock();
            store.entries.get(index).cloned()
        };
        match entry {
            Some(entry) => self.inner.replay(index, &entry),
            None => false,
        }
    }

    /// `MacroHotkey.Replay` for an entry value (used by the hotkey
    /// callback which already holds the entry).
    pub fn replay_entry(&self, index: usize, entry: &crate::launcher::HotkeyEntry) -> bool {
        self.inner.replay(index, entry)
    }

    pub fn is_playing(&self) -> bool {
        self.inner.playing.load(Ordering::SeqCst)
    }

    // ---------------- playback strip (PlaybackForm port) -------------------

    /// Drain queued engine events for the strip UI thread.
    pub fn drain_playback_events(&self) -> Vec<PlaybackEvent> {
        std::mem::take(
            &mut *self
                .inner
                .playback_events
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        )
    }

    /// Drain `IPlaybackHost` UI requests (message boxes, Yes/No, prompts)
    /// queued by [`LauncherPlaybackHost`] — the launcher binary services
    /// them with real dialogs each tick, like `RecorderApp::take_ui_requests`.
    pub fn drain_ui_requests(&self) -> Vec<UiRequest> {
        self.drain_ui_requests_presented(true)
    }

    /// [`Self::drain_ui_requests`] for a shell whose window is not
    /// currently presented: start-minimized to the tray, minimized
    /// or tray-hidden again after having been shown, or covered by
    /// a modal dialog. While `window_presented` is false, backend
    /// warnings stay queued in the host instead of popping a
    /// floating dialog with no window context (or stacking over
    /// the modal): the stderr line was already logged when the
    /// warning was raised, and the first drain after the window is
    /// shown again surfaces each queued warning exactly once, in
    /// raise order (the seen-set below is only touched on that
    /// drain). Playback UI requests still drain — a macro the user
    /// started by hotkey keeps its message boxes and prompts.
    pub fn drain_ui_requests_presented(&self, window_presented: bool) -> Vec<UiRequest> {
        // Same backend-warning surfacing as
        // `RecorderApp::take_ui_requests`: portal denial during
        // launcher playback/hotkey registration must reach the
        // user, not just stderr.
        let warnings = if window_presented {
            self.inner.host.take_backend_warnings()
        } else {
            Vec::new()
        };
        if !warnings.is_empty() {
            let mut seen = self
                .inner
                .seen_backend_warnings
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut requests = self
                .inner
                .ui_requests
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for text in backend_warning_dialog_texts(warnings, &mut seen) {
                requests.push(UiRequest::ShowMessageTitled {
                    text,
                    title: "Warning".to_string(),
                });
            }
        }
        std::mem::take(
            &mut *self
                .inner
                .ui_requests
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        )
    }

    /// `PlaybackForm.NotifyStarted` status text (`engine.play_status()`).
    pub fn play_status(&self) -> String {
        self.inner.engine.play_status()
    }

    /// `tbtnPlayPause_Click` -> `PauseResumePlayback`. On a
    /// stopped engine this RESTARTS playback (strip Play-again)
    /// — a start like any other for the strip OS-close guard.
    pub fn play_pause_toggle(&self) {
        self.inner
            .with_playback_starting(|| self.play_pause_toggle_inner())
    }

    fn play_pause_toggle_inner(&self) {
        // `PauseResumePlayback` on a stopped engine calls
        // `StartPlayback` — the strip's Play-again restarts the SAME
        // loaded macro. `playback_finished` already cleared `playing`/
        // `playing_index` at the end of the last run, so re-arm them or
        // the strip hides mid-run and the row tint/play-count go stale
        // while commands still execute.
        //
        // Arm BEFORE `pause_resume` -> `Shared::start`, mirroring
        // `replay()` which sets `playing` before `engine.start()`: an
        // instant-finishing worker runs `finish()` ->
        // `playback_finished` on the worker thread and clears the flags.
        // Arming after a post-hoc `!is_stopped()` check could interleave
        // with that finish and leave `playing` true on a stopped engine.
        let was_stopped = self.inner.engine.is_stopped();
        if was_stopped && self.inner.playback_strip_dismissed.load(Ordering::SeqCst) {
            // Pause/Play click on a strip the user already closed:
            // the form is closing and only hides on the next tick.
            // Restarting here would replay the macro under the
            // re-armed launcher hotkeys with the strip re-shown by
            // the pre-arm below. Live pause/resume is unaffected,
            // and a Stop/finish-ended run keeps its Play-again.
            return;
        }
        if was_stopped {
            self.inner.playing.store(true, Ordering::SeqCst);
            self.inner.playing_index.store(
                self.inner.last_replay_index.load(Ordering::SeqCst),
                Ordering::SeqCst,
            );
            // Play-again re-registers abort/pause inside
            // `Shared::start` while launcher hotkeys are armed
            // again — a ghost on either chord must yield like at
            // `replay` start, or abort/pause dies for the restart.
            self.inner.suspend_ghosts_on_playback_chords();
        }
        // `pause_resume` -> `Shared::start` can panic; the pre-armed
        // flags must not latch — unlatch like `replay`'s panic arm.
        let resumed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.inner.engine.pause_resume();
        }));
        if let Err(e) = resumed {
            self.inner.playing.store(false, Ordering::SeqCst);
            self.inner.playing_index.store(-1, Ordering::SeqCst);
            self.inner.emit_fatal(crate::dialog_shell::panic_text(&*e));
        }
        if was_stopped && self.inner.engine.is_stopped() {
            // `Shared::start` early-returned (never-loaded collection or
            // a still-live worker veto) — no worker, no `Finished` event.
            // Undo the pre-arm; `playback_finished` may also have already
            // cleared the flags, which is the same end state.
            self.inner.playing.store(false, Ordering::SeqCst);
            self.inner.playing_index.store(-1, Ordering::SeqCst);
            // No run started, so no `playback_finished` will restore
            // chords suspended above (a no-op if it already did).
            self.inner.rearm_hotkeys();
        }
    }

    /// `tbtnAbort_Click` / abort hotkey -> `StopPlayback`.
    pub fn play_stop(&self) {
        self.inner.engine.stop();
    }

    /// `tbtnExit_Click` -> `Close()` — the specified form closing runs
    /// `FormClosing` (hotkey unregister + PlaybackFinished ->
    /// RegisterAllHotkeys). Stop first so a running playback ends the
    /// same way; `playback_finished` re-arms the launcher hotkeys.
    pub fn playback_strip_close(&self) {
        // Latch the dismissal BEFORE the stop so a Pause click
        // landing while the worker tears down (engine already
        // stopped, `Finished` not yet emitted) is dropped too, not
        // just one after the finish.
        self.inner
            .playback_strip_dismissed
            .store(true, Ordering::SeqCst);
        // Invalidate the playback chords BEFORE the stop: a pause
        // press queued in the backend while the strip was up must
        // not dispatch after the stop and restart the macro the
        // user just closed (the dismissed guard covers the button,
        // not the hotkey callback). `playback_finished`'s own
        // unregister is then a no-op.
        self.inner.engine.unregister_playback_hotkeys();
        self.inner.engine.stop();
    }

    /// OS close request on the playback strip window (Alt+F4 /
    /// WM close — reachable once the strip holds focus, e.g.
    /// after a Pause click on Linux). The strip's own Close
    /// button runs [`Self::playback_strip_close`], but letting
    /// the window hide on its own would strand the run: playback
    /// continues (or stays paused / in WAIT FOR USER) and the
    /// tick's shown-latch never re-shows the strip, leaving no
    /// stop/pause control. Closing the strip is the Close
    /// button, so stop playback the same way. Returns whether
    /// the window may hide — `false` while a start is still in
    /// flight (a stop then would be overtaken by
    /// `engine.start()`; the strip stays up and the user can
    /// close/stop again), including a start that began while
    /// this close was stopping the previous run.
    pub fn playback_strip_close_requested(&self) -> bool {
        if self.inner.playback_start_in_progress() {
            return false;
        }
        self.playback_strip_close();
        !self.inner.playback_start_in_progress()
    }

    /// [`crate::strips::StripEnv`] snapshot for `PlaybackStripState`.
    pub fn playback_env(&self) -> crate::strips::StripEnv {
        let s = self.inner.engine.settings();
        crate::strips::StripEnv {
            is_paused: self.inner.engine.is_paused(),
            is_stopped: self.inner.engine.is_stopped(),
            hide_play_wnd: s.hide_play_wnd,
        }
    }

    /// Whether the strip should be visible right now — the specified
    /// `PlaybackForm.Visible` rules folded into one predicate:
    /// hidden while running under `HidePlayWnd`, always visible when
    /// paused/stopped (StopPlayback forces `Visible = true`) and
    /// while WAIT FOR USER blocks on the user, so the waiting status
    /// and the Stop button stay reachable like the paused state;
    /// the resume hides it again under `HidePlayWnd`.
    pub fn playback_strip_visible(&self) -> bool {
        if !self.inner.playing.load(Ordering::SeqCst) {
            return false;
        }
        let env = self.playback_env();
        env.is_paused
            || env.is_stopped
            || self.inner.engine.waiting_for_user()
            || !env.hide_play_wnd
    }

    /// `Settings.PlayRecFormsOnTheRight` for strip positioning.
    pub fn play_rec_forms_on_the_right(&self) -> bool {
        self.inner.engine.settings().play_rec_forms_on_the_right
    }

    /// Engine `Settings` snapshot (strip tips, `PlayRecFormsOnTheRight`).
    pub fn engine_settings(&self) -> Settings {
        self.inner.engine.settings()
    }

    /// Push settings into the live playback engine. The C# launcher
    /// `Settings.AbortPlayKey`/`PausePlayKey`/`HidePlayWnd` setters write
    /// through to statics that `PlaybackForm` reads on every `Replay`,
    /// so launcher Settings changes apply without a restart. The C#
    /// launcher's playback consts stay pinned — see
    /// [`launcher_engine_settings`].
    pub fn apply_engine_settings(&self, settings: &Settings) {
        self.inner
            .engine
            .set_settings(launcher_engine_settings(settings));
        // The launcher window (and its Settings dialog) stays reachable
        // while a macro plays, so an abort/pause chord edited mid-run
        // must re-arm live — pushing settings alone left the old chord
        // registered while the strip tip already showed the new one.
        // Idle applies must NOT arm: the pause chord would restart the
        // loaded macro and both chords would squat launcher entries.
        // WAIT FOR USER owns the abort chord for its own resume/abort
        // semantics; its resume path re-arms from the then-current
        // settings, so skip while it is up.
        let engine = &self.inner.engine;
        if self.is_playing() && !engine.is_stopped() && !engine.waiting_for_user() {
            // The NEW abort/pause chord may land on an armed ghost
            // chord — yield it first or the re-arm fails silently.
            self.inner.suspend_ghosts_on_playback_chords();
            engine.register_playback_hotkeys();
            // A finish landing around the re-arm either unregisters
            // the tracked (new) chords in `playback_finished` or
            // already ran before the register — the re-check catches
            // the latter so no chord stays armed on an idle engine.
            if !self.is_playing() || engine.is_stopped() {
                engine.unregister_playback_hotkeys();
                self.inner.rearm_hotkeys();
            }
        }
    }

    /// Full screen width — `playback_strip_origin`'s width basis
    /// (`PlatformHost` exposes no working-area rect; same approximation
    /// as the recorder's strip in `main.rs`). Primary display only —
    /// `Screen.PrimaryScreen` semantics, not the monitor union.
    pub fn screen_width(&self) -> i32 {
        self.inner.host.primary_screen_width()
    }

    /// Whether `screen_width` / working-area metrics are physical px
    /// (Windows, Linux X11) vs logical units (macOS points, Wayland
    /// portal) — strip designer-width scaling keys off this.
    pub fn screen_coords_physical(&self) -> bool {
        self.inner.host.screen_coords_physical()
    }

    /// Row id (store index or [`GHOST_ROW_ID_BASE`] ghost id) currently
    /// playing — `None` when nothing plays. Negative sentinels
    /// (`usize::MAX` replay index, -1) map to `None`.
    pub fn playing_index(&self) -> Option<usize> {
        usize::try_from(self.inner.playing_index.load(Ordering::SeqCst)).ok()
    }

    /// Monotonic id of the latest `Replay()` run — see the
    /// `playback_run` field docs. The launcher strip fires
    /// `PlaybackForm.NotifyStarted` only when this changes, so the
    /// Play-again restart (`StartPlayback` on the same specified form) keeps
    /// the stale `lblPlayCount`/`tbtnPlayPause` text.
    pub fn playback_run_id(&self) -> u64 {
        self.inner.playback_run.load(Ordering::SeqCst)
    }

    // ---------------- tray / show-me callbacks ----------------------------

    /// Message sink for parse warnings/errors (duplicate LABEL warning,
    /// unreadable `.mcr`). Defaults to `eprintln!`-free no-op; wire to a
    /// UI dialog when the PlaybackForm bead lands.
    /// Fatal-error sink — see the `on_fatal` field docs.
    pub fn set_on_fatal(&self, f: impl Fn(String) + Send + Sync + 'static) {
        *self
            .inner
            .on_fatal
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(f));
    }

    /// Tray "Show Hotkey Macro Launcher tool" / tray-icon double-click /
    /// second-instance `ShowMe` — restore the window. The callback fires
    /// on the CALLER's thread (instance-server or tray thread); marshal
    /// to the UI thread inside it.
    pub fn set_show_handler(&self, f: impl Fn() + Send + Sync + 'static) {
        *self.inner.on_show.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(f));
    }

    /// Tray "Exit" — quit the app (`exitToolStripMenuItem_Click` ->
    /// `Application.Exit`).
    pub fn set_exit_handler(&self, f: impl Fn() + Send + Sync + 'static) {
        *self.inner.on_exit.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(f));
    }

    /// `MainForm.ShowMe` / tray show — invokes the show handler.
    pub fn request_show(&self) {
        if let Some(f) = self
            .inner
            .on_show
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            f();
        }
    }

    /// Tray "Exit" — invokes the exit handler.
    pub fn request_exit(&self) {
        if let Some(f) = self
            .inner
            .on_exit
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            f();
        }
    }

    // ---------------- single instance --------------------------------------

    /// `Program.Main` mutex check — acquire the launcher instance lock.
    /// On `AlreadyRunning` the caller should [`forward_show_me`] and exit.
    pub fn try_acquire_instance() -> Result<SingleInstanceGuard, AcquireError> {
        SingleInstanceGuard::try_acquire(InstanceKind::Launcher)
    }

    /// Second-instance side: `PostMessage(HWND_BROADCAST, WM_SHOWME2)`
    /// equivalent — ask the running launcher to show itself, then exit.
    /// The launcher's `ShowMe` ignores file/flag payloads.
    ///
    /// C# broadcasts `WM_SHOWME2` to EVERY top-level window, but only the
    /// launcher's `WndProc` handles that message — the recorder's
    /// `MainForm` handles `WM_SHOWME` (a different `RegisterWindowMessage`
    /// id) and ignores `WM_SHOWME2`. Forwarding to the recorder would
    /// un-minimize/foreground it where C# leaves it alone, so only the
    /// launcher instance is contacted.
    pub fn forward_show_me() -> io::Result<()> {
        forward_to_instance(InstanceKind::Launcher, &ShowMeRequest::default())
    }

    /// First-instance side: accept second-instance show-me requests and
    /// route them to [`LauncherRuntime::request_show`]. Call after
    /// [`try_acquire_instance`] succeeds; keep the returned server alive
    /// for the process lifetime.
    pub fn bind_instance_server(runtime: &LauncherRuntime) -> io::Result<InstanceServer> {
        let runtime = runtime.clone();
        InstanceServer::bind(InstanceKind::Launcher, move |_request| {
            runtime.request_show();
        })
    }
}

impl Default for LauncherRuntime {
    fn default() -> Self {
        Self::new()
    }
}

/// The C# launcher is a separate exe with its own `Settings` class that
/// hardcodes the playback-behaviour values as consts
/// — it never reads the recorder's store,
/// so recorder-side changes to these must not leak into launcher
/// playback. Everything else (hotkeys, `HidePlayWnd`, …) still comes
/// from the shared store the launcher Settings dialog edits.
fn launcher_engine_settings(base: &Settings) -> Settings {
    let mut s = base.clone();
    s.block_input_on_playback = false; // BlockInputOnPlayback => false
    s.play_rec_forms_on_the_right = false; // PlayRecFormsOnTheRight => false
    s.pause_on_mouse = false; // PauseOnMouse => false
    s.auto_close_shell_open = false; // AutoCloseShellOpen => false
    s.playback_speed = 5; // PlaybackSpeed => 5
    s.number_of_playbacks = 1; // NumberOfPlaybacks => 1
                               // PlaybackIgnoreTimeouts => false — the
                               // launcher never honours the recorder's "ignore timeouts" flag, so
                               // speed_coefficient() must stay at the 1.0-equivalent path.
    s.playback_ignore_timeouts = false;
    s
}

impl Inner {
    // ---------------- hotkey plumbing ------------------------------------

    /// Whether `vk`/`mods` is already held — by a live entry whose
    /// `Hotkey.Registered` flag is set, or by a ghost (deleted entries
    /// keep their OS registration in C#). `Hotkey.Register` fails with
    /// ERROR_HOTKEY_ALREADY_REGISTERED (1409) in that case.
    ///
    /// Chords compare by effective form (`hotkey_chords_collide`):
    /// alias VK spellings of one physical key (generic vs left-hand
    /// modifiers, Print vs Snapshot) and stray modifier bits arm
    /// the same grab, so a holder under either spelling holds the
    /// chord — decided here, not by the OS grab failing.
    ///
    /// Ghosts count only while `enabled` and armed: C#'s
    /// `MacroHotkey.IsEnabled = false` unregisters the orphan's hotkey,
    /// freeing the chord — mirrored by [`Self::set_ghost_enabled`],
    /// which drops the OS registration and clears `armed`.
    fn chord_held(&self, vk: i32, mods: i32) -> bool {
        let live = {
            let store = self.store_lock();
            store.entries.iter().any(|e| {
                e.registered
                    && hotkey_chords_collide(
                        e.vk,
                        HotkeyModifiers(e.modifier),
                        vk,
                        HotkeyModifiers(mods),
                    )
            })
        };
        live || self
            .ghosts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            // The OS chord a ghost squats is its ARMED chord, which can
            // differ from the displayed `(vk, modifier)` after an
            // `EditHotkeyForm` commit (see [`GhostHotkey::armed`]).
            .any(|g| {
                g.entry.enabled
                    && g.armed.is_some_and(|(avk, amods)| {
                        hotkey_chords_collide(
                            avk,
                            HotkeyModifiers(amods),
                            vk,
                            HotkeyModifiers(mods),
                        )
                    })
            })
    }

    /// Whether `vk`/`mods` is the engine's current abort or pause
    /// chord. Chords compare by effective form — an alias spelling
    /// of the abort/pause key, or stray modifier bits on either
    /// side, grabs the same physical chord and shadows it just
    /// like the exact spelling. A subset/superset
    /// chord needs no suspend: the macOS tap's subset matching
    /// picks the most specific match, so abort/pause stay reachable
    /// by their exact modifiers in either registration order, and
    /// the Windows/Linux backends match exactly. Unbound chords
    /// (vk <= 0) never collide.
    fn playback_chord_collides(&self, vk: i32, mods: i32) -> bool {
        if vk <= 0 {
            return false;
        }
        let s = self.engine.settings();
        hotkey_chords_collide(
            vk,
            HotkeyModifiers(mods),
            s.abort_play_key,
            s.abort_play_key_mod,
        ) || hotkey_chords_collide(
            vk,
            HotkeyModifiers(mods),
            s.pause_play_key,
            s.pause_play_key_mod,
        )
    }

    /// Whether `vk`/`mods` is the live wait's resume chord.
    /// Effective-chord comparison, like
    /// [`Self::playback_chord_collides`]: an alias spelling or
    /// stray modifier bits grab the same physical chord.
    fn wait_resume_chord_collides(&self, vk: i32, mods: i32) -> bool {
        vk > 0
            && self
                .engine
                .wait_user_resume_chord()
                .is_some_and(|(wvk, wmods)| {
                    hotkey_chords_collide(vk, HotkeyModifiers(mods), wvk, wmods)
                })
    }

    /// Park a live-entry chord claim until the wait owning
    /// the same chord ends — see
    /// [`Inner::wait_deferred_entry_chords`]. Deduplicated by
    /// effective chord so nested dialog resumes and repeated
    /// arming attempts restore exactly once.
    fn defer_entry_chord_for_wait(&self, vk: i32, mods: i32) {
        let mut deferred = self
            .wait_deferred_entry_chords
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !deferred.iter().any(|(dvk, dmods)| {
            hotkey_chords_collide(vk, HotkeyModifiers(mods), *dvk, HotkeyModifiers(*dmods))
        }) {
            deferred.push((vk, mods));
        }
    }

    /// Yield every launcher claimant on the wait's resume
    /// chord before the wait registers it: an armed live
    /// entry unregisters and parks its claim, an armed ghost
    /// parks with `wait_suspended`. Without this the wait's
    /// registration fails as a duplicate against the claimant
    /// and the wait is skipped, while a dialog resume
    /// re-arming the claimant against the live wait lost the
    /// claim the same way. A ghost already yielded to the
    /// abort/pause pair keeps that yield (its restore is
    /// playback finish); a dialog-suspended ghost is already
    /// down, so only the wait park is added.
    fn yield_hotkeys_for_wait_user(&self, vk: i32, mods: HotkeyModifiers) {
        let _ops = self.hotkey_ops.lock();
        let live: Vec<(i32, i32)> = {
            let mut store = self.store_lock();
            let mut out = Vec::new();
            for e in store.entries.iter_mut() {
                if e.registered
                    && hotkey_chords_collide(e.vk, HotkeyModifiers(e.modifier), vk, mods)
                {
                    e.registered = false;
                    out.push((e.vk, e.modifier));
                }
            }
            out
        };
        for (evk, emods) in live {
            self.invalidate_generation(evk, emods);
            self.host.unregister_hotkey(evk, HotkeyModifiers(emods));
            self.defer_entry_chord_for_wait(evk, emods);
        }
        let ghosts: Vec<(i32, i32)> = {
            let mut ghosts = self.ghosts.lock().unwrap_or_else(|e| e.into_inner());
            let mut out = Vec::new();
            for g in ghosts.iter_mut() {
                if g.suspended || g.wait_suspended {
                    continue;
                }
                if let Some((gvk, gmods)) = g.armed {
                    if hotkey_chords_collide(gvk, HotkeyModifiers(gmods), vk, mods) {
                        g.wait_suspended = true;
                        if !g.dialog_suspended {
                            out.push((gvk, gmods));
                        }
                    }
                }
            }
            out
        };
        for (gvk, gmods) in ghosts {
            self.invalidate_generation(gvk, gmods);
            self.host.unregister_hotkey(gvk, HotkeyModifiers(gmods));
        }
    }

    /// Re-arm launcher claimants parked on a wait's resume
    /// chord — the wait tail and playback finish halves of
    /// the yield. Ghosts first (the priority they held over
    /// a live duplicate), then the deferred live claims,
    /// each revalidated against the current store so a
    /// claimant disabled, deleted or edited while parked
    /// drops instead of resurrecting. Exactly once: the
    /// park flags and the deferred list are taken before
    /// any registration attempt. While a dialog still
    /// captures chords the park transfers to the dialog
    /// suspend instead of arming under it; while a wait
    /// still owns the chord this is a no-op.
    fn restore_wait_suspended_hotkeys(&self) {
        let _ops = self.hotkey_ops.lock();
        if self.engine.wait_user_resume_chord().is_some() {
            return;
        }
        if self.dialog_hotkeys_suspended() {
            for g in self
                .ghosts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter_mut()
            {
                if g.wait_suspended {
                    g.wait_suspended = false;
                    g.dialog_suspended = true;
                }
            }
            return;
        }
        loop {
            let next = {
                let mut ghosts = self.ghosts.lock().unwrap_or_else(|e| e.into_inner());
                let Some(pos) = ghosts.iter().position(|g| g.wait_suspended) else {
                    break;
                };
                let g = &mut ghosts[pos];
                g.wait_suspended = false;
                if g.suspended || g.dialog_suspended {
                    // Another yield still owns the restore:
                    // abort/pause until playback finish, or
                    // the dialog resume.
                    continue;
                }
                (pos, g.ghost_row, g.entry.enabled, g.armed.take())
            };
            let (pos, ghost_row, enabled, armed) = next;
            let Some((vk, mods)) = armed else {
                continue;
            };
            if !enabled || matches!(vk, 91 | 92) || self.chord_held(vk, mods) {
                continue;
            }
            let (generation, callback) = self.press_callback(vk, mods);
            let ok = self
                .host
                .try_register_hotkey(vk, HotkeyModifiers(mods), callback);
            if ok {
                if let Some(g) = self
                    .ghosts
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get_mut(pos)
                {
                    if g.ghost_row == ghost_row
                        && g.entry.enabled
                        && g.armed.is_none()
                        && !g.suspended
                        && !g.dialog_suspended
                        && !g.wait_suspended
                    {
                        g.armed = Some((vk, mods));
                    }
                }
            } else {
                self.disarm_generation_if(vk, mods, generation);
            }
        }
        let deferred = std::mem::take(
            &mut *self
                .wait_deferred_entry_chords
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        );
        for (vk, mods) in deferred {
            let claimant = {
                let store = self.store_lock();
                store.entries.iter().position(|e| {
                    e.enabled
                        && !e.registered
                        && hotkey_chords_collide(
                            e.vk,
                            HotkeyModifiers(e.modifier),
                            vk,
                            HotkeyModifiers(mods),
                        )
                })
            };
            if let Some(index) = claimant {
                self.register_entry_at(index);
            }
        }
    }

    /// Yield every armed ghost chord that collides with the
    /// abort/pause chords to the engine for the current run — see
    /// [`GhostHotkey::suspended`]. Armed LIVE entries on those
    /// chords yield too (Play-again restarts with launcher hotkeys
    /// re-armed, and a mid-run Settings edit can move abort/pause
    /// onto a live chord armed during playback): their
    /// `registered` flag clears and `playback_finished`'s
    /// `register_all` re-arms them. Call before any engine
    /// (re-)registration of the playback chords (replay start,
    /// Play-again, mid-run Settings re-arm, WAIT FOR USER resume).
    /// Idempotent.
    fn suspend_ghosts_on_playback_chords(&self) {
        let _ops = self.hotkey_ops.lock();
        let mut chords: Vec<(i32, i32)> = {
            let mut store = self.store_lock();
            let mut out = Vec::new();
            for e in store.entries.iter_mut() {
                if e.registered && self.playback_chord_collides(e.vk, e.modifier) {
                    e.registered = false;
                    out.push((e.vk, e.modifier));
                }
            }
            out
        };
        chords.extend({
            let mut ghosts = self.ghosts.lock().unwrap_or_else(|e| e.into_inner());
            let mut out = Vec::new();
            for g in ghosts.iter_mut() {
                if g.suspended || !g.entry.enabled {
                    continue;
                }
                if let Some((vk, mods)) = g.armed {
                    if self.playback_chord_collides(vk, mods) {
                        g.suspended = true;
                        // A dialog-suspended ghost's chord is
                        // already down (and its generation already
                        // invalidated): unregistering again could
                        // tear down a foreign registration that
                        // claimed the freed chord meanwhile. A
                        // wait-suspended ghost's chord is the
                        // wait's own registration — same rule.
                        if !g.dialog_suspended && !g.wait_suspended {
                            out.push((vk, mods));
                        }
                    }
                }
            }
            out
        });
        for (vk, mods) in chords {
            // Yielding the chord ends this arming: a press accepted
            // before the yield must not dispatch onto the restore.
            self.invalidate_generation(vk, mods);
            self.host.unregister_hotkey(vk, HotkeyModifiers(mods));
        }
    }

    /// Re-register ghosts suspended by
    /// [`Self::suspend_ghosts_on_playback_chords`] — the
    /// `playback_finished` half of the yield, run after the engine
    /// unregisters its abort/pause chords and before `register_all`
    /// so a ghost keeps the priority over a live duplicate it held
    /// before the run. A chord taken meanwhile (foreign app, live
    /// entry) leaves the ghost unarmed, like a failed `Register`.
    fn restore_suspended_ghosts(&self) {
        let _ops = self.hotkey_ops.lock();
        // A modal dialog holds every chord down for capture:
        // defer to its resume (which restores these when no run
        // is live) instead of resurrecting a ghost under it.
        if self.dialog_hotkeys_suspended() {
            return;
        }
        loop {
            let next = {
                let mut ghosts = self.ghosts.lock().unwrap_or_else(|e| e.into_inner());
                let Some(pos) = ghosts.iter().position(|g| g.suspended) else {
                    return;
                };
                let g = &mut ghosts[pos];
                g.suspended = false;
                if g.armed
                    .is_some_and(|(vk, mods)| self.wait_resume_chord_collides(vk, mods))
                {
                    // A live wait owns this chord as its resume
                    // key: transfer the yield to the wait park
                    // instead of failing the duplicate
                    // registration and losing the claim.
                    g.wait_suspended = true;
                    continue;
                }
                // Take `armed` so `chord_held` below does not count
                // this ghost as its own holder.
                (pos, g.ghost_row, g.entry.enabled, g.armed.take())
            };
            let (pos, ghost_row, enabled, armed) = next;
            let Some((vk, mods)) = armed else {
                continue;
            };
            // A suspended 91/92 (LWin/RWin) never re-arms: the
            // capture control renders it "None" and the store
            // sanitize drops it to unbound, so an in-memory entry
            // carrying one must not arm the Win key itself.
            if !enabled || matches!(vk, 91 | 92) || self.chord_held(vk, mods) {
                continue;
            }
            let (generation, callback) = self.press_callback(vk, mods);
            let ok = self
                .host
                .try_register_hotkey(vk, HotkeyModifiers(mods), callback);
            if ok {
                if let Some(g) = self
                    .ghosts
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get_mut(pos)
                {
                    // Only reclaim the slot if it is still the same
                    // ghost and nothing re-armed or re-suspended it
                    // while the OS call ran.
                    if g.ghost_row == ghost_row
                        && g.armed.is_none()
                        && !g.suspended
                        && !g.wait_suspended
                    {
                        g.armed = Some((vk, mods));
                    }
                }
            } else {
                self.disarm_generation_if(vk, mods, generation);
            }
        }
    }

    /// `Hotkey.Register` for the entry at `index` — skips empty chords,
    /// disabled entries and entries already registered; a chord held by
    /// another entry fails silently like C#'s `GetCanRegister` probe
    /// (`Register()` returns false on 1409). On success the entry's
    /// `registered` flag is set — the `Hotkey.Registered` equivalent.
    fn register_entry_at(&self, index: usize) {
        let _ops = self.hotkey_ops.lock();
        // A modal dialog holds every chord down for capture:
        // defer to its resume's `register_all` instead of
        // resurrecting an entry under it (playback finish, a
        // checkbox flip or an edit commit landing mid-dialog).
        if self.dialog_hotkeys_suspended() {
            return;
        }
        let entry = self.store_lock().entries.get(index).cloned();
        let Some(entry) = entry else {
            return;
        };
        // 91/92 (LWin/RWin) arm nothing, like the empty chord:
        // modifiers the capture control renders as "None", dropped
        // to unbound by the store sanitize — an in-memory entry
        // pushed without that sanitize must not arm the Win key.
        if entry.is_empty() || matches!(entry.vk, 91 | 92) || !entry.enabled || entry.registered {
            return;
        }
        // Stored modifiers pass through verbatim (round-trip), but
        // every backend arms only the canonical Alt/Control/Shift/
        // Win bits — stray bits in a hand-edited value are dropped
        // at grab time. Collision checks above therefore compare
        // the effective chord, so an entry differing only by stray
        // bits is a duplicate here, not a second grab.
        let (vk, mods) = (entry.vk, entry.modifier);
        if self.chord_held(vk, mods) {
            return;
        }
        // A live wait owns this chord as its resume key
        // (dialog resume re-arming entries mid-wait, an
        // enable/add/edit landing during the wait): park the
        // claim for the wait tail instead of failing the
        // duplicate registration and losing it until the
        // next `register_all`.
        if self.wait_resume_chord_collides(vk, mods) {
            self.defer_entry_chord_for_wait(vk, mods);
            return;
        }
        // A live entry armed mid-playback (checkbox, add, edit-dialog
        // `RegisterAllHotkeys`) must not take the abort/pause chord:
        // it would fail against the engine's registration anyway, or
        // steal the chord in a window where the engine has it
        // unregistered (WAIT FOR USER) and shadow the re-arm.
        // `playback_finished`'s `register_all` arms it after the run.
        if self.playing.load(Ordering::SeqCst) && self.playback_chord_collides(vk, mods) {
            return;
        }
        let (generation, on_press) = self.press_callback(vk, mods);
        if self
            .host
            .try_register_hotkey(vk, HotkeyModifiers(mods), on_press)
        {
            // TOCTOU guard: `write_entry`/`remove_entry` run on the UI
            // thread while `register_all` runs on the playback worker —
            // the slot may have been rewritten between the clone above
            // and this flag store. Only claim `registered` when the
            // slot still describes the chord we just armed; otherwise
            // drop the OS registration so the stale chord doesn't squat
            // forever (unregister_all would key on the NEW entry's
            // chord and never free it).
            let mut store = self.store_lock();
            let still_same = store.entries.get(index).is_some_and(|slot| {
                !slot.is_empty() && slot.enabled && slot.vk == vk && slot.modifier == mods
            });
            if still_same {
                if let Some(slot) = store.entries.get_mut(index) {
                    slot.registered = true;
                }
            } else {
                drop(store);
                self.disarm_generation_if(vk, mods, generation);
                self.host.unregister_hotkey(vk, HotkeyModifiers(mods));
            }
        } else {
            self.disarm_generation_if(vk, mods, generation);
            // A registration failing while a wait is live may
            // have lost to the wait's own chord in the window
            // where its tracking already drained: park the
            // claim so the wait tail retries it exactly once.
            if self.engine.waiting_for_user() {
                self.defer_entry_chord_for_wait(vk, mods);
            }
            // On OSes where `create_host()` is the headless fallback
            // (`HeadlessHost::try_register_hotkey` always returns false)
            // EVERY launcher hotkey is dead — the entries stay
            // `registered == false` and silently never fire. Warn once
            // per runtime via the same `ShowMessageTitled` dialog path
            // as the duplicate-LABEL warning; on macOS/Windows a failed
            // registration is just a taken chord and stays silent like
            // C#'s `GetCanRegister` probe.
            #[cfg(all(not(target_os = "macos"), not(windows)))]
            if !self.hotkey_registration_warned.swap(true, Ordering::SeqCst) {
                self.queue_warning_message(
                    "Warning: this platform has no hotkey backend — \
                     launcher hotkeys cannot be registered and will not respond.",
                );
            }
        }
    }

    /// `Hotkey.Unregister` guarded by `Hotkey.Registered` — clears the
    /// flag and unregisters the OS hotkey only when it was registered.
    /// Unlike `register_entry_at` there is no clone-then-act window:
    /// the flag clear AND the chord capture happen under one store
    /// lock, so the `(vk, mods)` unregistered below is always the chord
    /// that was actually armed — a concurrent `write_entry` can only
    /// observe `registered == false` and leave the OS unregister to us.
    fn unregister_entry_at(&self, index: usize) {
        let _ops = self.hotkey_ops.lock();
        let (vk, mods) = {
            let mut store = self.store_lock();
            match store.entries.get_mut(index) {
                Some(e) if e.registered => {
                    e.registered = false;
                    (e.vk, e.modifier)
                }
                _ => return,
            }
        };
        self.invalidate_generation(vk, mods);
        self.host.unregister_hotkey(vk, HotkeyModifiers(mods));
        self.promote_duplicate(vk, mods);
    }

    /// A chord just freed by its owner (disable / delete / ghost
    /// teardown / edit moving off it): hand it to the next enabled
    /// entry still checked on the same effective chord (alias VK
    /// spellings included) instead of leaving
    /// that entry silently dead until the next `register_all`.
    /// Stored duplicates are the only way two enabled entries share
    /// a chord (enable/edit onto a held chord is refused), and
    /// registration is first-wins, so at most one shadowed entry
    /// can claim the chord — live entries in store order first
    /// (the order `register_all` would pick), then a checked ghost
    /// row. No-op while another holder still claims the chord;
    /// `register_entry_at`'s playback guard keeps a duplicate off
    /// the abort/pause chord mid-run (`playback_finished`'s
    /// `register_all` arms it then).
    fn promote_duplicate(&self, vk: i32, mods: i32) {
        let _ops = self.hotkey_ops.lock();
        // 91/92 (LWin/RWin) arm nothing (see `register_entry_at`),
        // so a freed Win-key chord promotes nobody.
        if vk == 0 || matches!(vk, 91 | 92) || self.chord_held(vk, mods) {
            return;
        }
        let live = {
            let store = self.store_lock();
            store.entries.iter().position(|e| {
                e.enabled
                    && !e.registered
                    && hotkey_chords_collide(
                        e.vk,
                        HotkeyModifiers(e.modifier),
                        vk,
                        HotkeyModifiers(mods),
                    )
            })
        };
        if let Some(index) = live {
            self.register_entry_at(index);
            return;
        }
        // Checked ghost duplicate (deleted while shadowed): arm it
        // like `set_ghost_enabled`'s enable path, including parking
        // on the abort/pause chord until playback finishes.
        let ghost = {
            let ghosts = self.ghosts.lock().unwrap_or_else(|e| e.into_inner());
            ghosts
                .iter()
                .position(|g| {
                    g.entry.enabled
                        && g.armed.is_none()
                        && !g.suspended
                        && hotkey_chords_collide(
                            g.entry.vk,
                            HotkeyModifiers(g.entry.modifier),
                            vk,
                            HotkeyModifiers(mods),
                        )
                })
                // Register the ghost's own VK spelling, not the
                // freed owner's alias of it.
                .map(|pos| (pos, ghosts[pos].ghost_row, ghosts[pos].entry.vk))
        };
        let Some((pos, ghost_row, vk)) = ghost else {
            return;
        };
        // Park instead of arming while a modal dialog captures
        // a chord (its resume registers the ghost), while the
        // chord is the live abort/pause pair (playback finish
        // registers it), or while a wait owns it as its resume
        // key (the wait tail registers it) — every flag that
        // holds.
        let dialog = self.dialog_hotkeys_suspended();
        let playback =
            self.playing.load(Ordering::SeqCst) && self.playback_chord_collides(vk, mods);
        let wait = self.wait_resume_chord_collides(vk, mods);
        if dialog || playback || wait {
            if let Some(g) = self
                .ghosts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_mut(pos)
            {
                if g.ghost_row == ghost_row && g.entry.enabled && g.armed.is_none() {
                    g.armed = Some((vk, mods));
                    g.dialog_suspended = dialog;
                    g.suspended = playback;
                    g.wait_suspended = wait;
                }
            }
            return;
        }
        let (generation, callback) = self.press_callback(vk, mods);
        let registered = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.host
                .try_register_hotkey(vk, HotkeyModifiers(mods), callback)
        }));
        let ok = match registered {
            Ok(ok) => ok,
            Err(e) => {
                self.emit_fatal(crate::dialog_shell::panic_text(&*e));
                false
            }
        };
        if !ok {
            self.disarm_generation_if(vk, mods, generation);
        }
        if ok {
            if let Some(g) = self
                .ghosts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_mut(pos)
            {
                // Only claim the slot if it is still the same ghost
                // and nothing armed/disabled it while the OS call ran.
                if g.ghost_row == ghost_row
                    && g.entry.enabled
                    && g.armed.is_none()
                    && !g.suspended
                    && !g.wait_suspended
                    && g.entry.vk == vk
                    && g.entry.modifier == mods
                {
                    g.armed = Some((vk, mods));
                }
            }
        }
    }

    /// Surface stored duplicate chords once per chord per runtime:
    /// two or more enabled entries on one chord register
    /// first-wins, so every entry after the first is checked but
    /// never fires. Enable/edit can no longer create that state,
    /// but stored data can carry it in — warn through the same
    /// queued `ShowMessageTitled` path as the other launcher
    /// warnings instead of leaving the shadowed entries silent.
    fn warn_stored_duplicates(&self) {
        let mut groups: Vec<((i32, i32), String, Vec<String>)> = Vec::new();
        {
            let store = self.store_lock();
            for e in store.entries.iter().filter(|e| e.enabled && e.vk != 0) {
                let path = if e.path.as_os_str().is_empty() {
                    "(no macro file)".to_string()
                } else {
                    e.path_display()
                };
                // Group by effective chord: alias VK spellings and
                // stray modifier bits are one chord (see
                // `chord_held`), so shadowed entries warn instead
                // of splitting into apparently-distinct groups.
                let key = (
                    canonical_hotkey_vk(e.vk),
                    HotkeyModifiers(e.modifier).canonical().0,
                );
                match groups.iter_mut().find(|(chord, _, _)| *chord == key) {
                    Some((_, _, paths)) => paths.push(path),
                    None => groups.push((key, e.hotkey_display(), vec![path])),
                }
            }
        }
        let fresh: Vec<(String, Vec<String>)> = {
            let mut warned = self
                .duplicate_chords_warned
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            groups
                .into_iter()
                .filter(|(_, _, paths)| paths.len() > 1)
                .filter(|(chord, _, _)| warned.insert(*chord))
                .map(|(_, display, paths)| (display, paths))
                .collect()
        };
        if fresh.is_empty() {
            return;
        }
        self.queue_warning_message(&duplicate_chord_warning_text(&fresh));
    }

    /// Surface stored entries armed on the main window's Record /
    /// Step-by-step chord once per chord per runtime: edit/enable
    /// can no longer create that state, but stored data (or a
    /// Record chord changed in the recorder afterwards) can carry
    /// it in, and registration is first-wins against the recorder
    /// process — one side silently never fires, or the macro
    /// launches where Record/step was meant. Same queued-warning
    /// path and latch shape as [`Self::warn_stored_duplicates`].
    fn warn_main_hotkey_conflicts(&self) {
        let settings = self.engine.settings();
        let mut fresh: Vec<String> = Vec::new();
        {
            let store = self.store_lock();
            let mut warned = self
                .main_conflicts_warned
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for e in store.entries.iter().filter(|e| e.enabled && e.vk != 0) {
                let Some(message) = main_hotkey_conflict(e.vk, e.modifier, &settings) else {
                    continue;
                };
                let key = (
                    canonical_hotkey_vk(e.vk),
                    HotkeyModifiers(e.modifier).canonical().0,
                );
                if warned.insert(key) {
                    let path = if e.path.as_os_str().is_empty() {
                        "(no macro file)".to_string()
                    } else {
                        e.path_display()
                    };
                    let action = if message == crate::launcher::RECORD_CHORD_CONFLICT_MESSAGE {
                        "Record"
                    } else if message == crate::launcher::ABORT_REC_CHORD_CONFLICT_MESSAGE {
                        "Abort record"
                    } else {
                        "Step-by-step play"
                    };
                    fresh.push(format!(
                        "{} ({}) uses the same hotkey as '{action}'",
                        e.hotkey_display(),
                        bounded_display_line(&path)
                    ));
                }
            }
        }
        if fresh.is_empty() {
            return;
        }
        self.queue_warning_message(&format!(
            "Warning: enabled launcher entries share a hotkey with the \
             main window, so only one of them will respond:\n\n{}\n\n\
             Assign a different hotkey to the entry, or change the \
             main-window hotkey in Settings.",
            fresh.join("\n")
        ));
    }

    /// `MacroHotkeyCollection.UnregisterAllHotkeys` — every live entry
    /// whose `Registered` flag is set. Ghosts are not in the collection
    /// and keep their registration, exactly like C#.
    fn unregister_all_registered(&self) {
        let _ops = self.hotkey_ops.lock();
        let chords: Vec<(i32, i32)> = {
            let mut store = self.store_lock();
            let mut out = Vec::new();
            for e in store.entries.iter_mut() {
                if e.registered {
                    e.registered = false;
                    out.push((e.vk, e.modifier));
                }
            }
            out
        };
        for (vk, mods) in chords {
            self.invalidate_generation(vk, mods);
            self.host.unregister_hotkey(vk, HotkeyModifiers(mods));
        }
    }

    /// `true` while a modal launcher dialog holds every chord
    /// down for capture — see [`Self::suspend_hotkeys_for_dialog`].
    fn dialog_hotkeys_suspended(&self) -> bool {
        self.dialog_hotkey_suspend.load(Ordering::SeqCst) > 0
    }

    /// Drop every launcher chord for a chord-capturing modal
    /// dialog (EditHotkey / Settings): live entries via
    /// [`Self::unregister_all_registered`], armed ghosts (which
    /// survive that — pressing a ghost chord to capture it would
    /// replay the deleted macro), and the engine's abort/pause
    /// pair via its own modal suspend (pressing the current
    /// abort chord to capture it would abort the run). The
    /// depth increments FIRST, inside `hotkey_ops`, so an arming
    /// path racing the suspend either arms first (and is dropped
    /// below) or observes the depth and parks/defers.
    /// Depth-counted; pair with [`Self::resume_hotkeys_after_dialog`].
    fn suspend_hotkeys_for_dialog(&self) {
        let _ops = self.hotkey_ops.lock();
        self.dialog_hotkey_suspend.fetch_add(1, Ordering::SeqCst);
        self.engine.suspend_playback_hotkeys();
        self.unregister_all_registered();
        let chords: Vec<(i32, i32)> = {
            let mut ghosts = self.ghosts.lock().unwrap_or_else(|e| e.into_inner());
            let mut out = Vec::new();
            for g in ghosts.iter_mut() {
                // A playback-suspended ghost already yielded its
                // chord to the engine (dropped above with the
                // abort/pause pair); an already dialog-suspended
                // one is down from an outer dialog; a
                // wait-suspended one's chord is the wait's own
                // registration, dropped with it above.
                if g.suspended || g.dialog_suspended || g.wait_suspended {
                    continue;
                }
                if let Some((vk, mods)) = g.armed {
                    g.dialog_suspended = true;
                    out.push((vk, mods));
                }
            }
            out
        };
        for (vk, mods) in chords {
            // Dropping the chord ends this arming: a press
            // accepted before the dialog opened must not dispatch
            // onto the resume's re-arm.
            self.invalidate_generation(vk, mods);
            self.host.unregister_hotkey(vk, HotkeyModifiers(mods));
        }
    }

    /// Counterpart of [`Self::suspend_hotkeys_for_dialog`] —
    /// re-arms only when the LAST suspend resolves, exactly
    /// once: dialog-suspended ghosts first (keeping the priority
    /// over a live duplicate they held before the dialog), then
    /// live entries, and the abort/pause pair for a still-live
    /// run (a ghost restored onto the abort chord yields again
    /// first). Playback-suspended ghosts restore here only when
    /// no run is live — their `playback_finished` restore was
    /// deferred by the suspend. Safe no-op at depth 0.
    fn resume_hotkeys_after_dialog(&self) {
        let _ops = self.hotkey_ops.lock();
        let prev = match self.dialog_hotkey_suspend.try_update(
            Ordering::SeqCst,
            Ordering::SeqCst,
            |depth| depth.checked_sub(1),
        ) {
            Ok(prev) => prev,
            Err(_) => return,
        };
        // Mirror the decrement into the engine on EVERY resume
        // so its depth tracks this one exactly.
        self.engine.resume_playback_hotkeys_suspend();
        if prev > 1 {
            return;
        }
        self.restore_dialog_suspended_ghosts();
        if self.playing.load(Ordering::SeqCst) {
            self.suspend_ghosts_on_playback_chords();
            // A stopped run's chords stay down (its `Finished`
            // tail unregisters/re-arms), and WAIT FOR USER owns
            // the abort chord — its resume tail re-arms from the
            // then-current settings, now that the suspend lifted.
            if !self.engine.is_stopped() && !self.engine.waiting_for_user() {
                self.engine.register_playback_hotkeys();
            }
        } else {
            self.restore_suspended_ghosts();
        }
        // Deferred wait claims are re-derived by the
        // `register_all` below against the current store: a
        // claimant disabled, deleted or edited while the
        // dialog was open must not restore from the stale
        // park, and a still-live wait re-parks its claimant.
        self.wait_deferred_entry_chords
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.register_all();
    }

    /// Re-register ghosts dropped by
    /// [`Self::suspend_hotkeys_for_dialog`] — the dialog half of
    /// [`Self::restore_suspended_ghosts`]. A ghost that also
    /// yielded to playback keeps that yield (only the dialog
    /// flag clears); a chord taken meanwhile leaves the ghost
    /// unarmed, like a failed `Register`.
    fn restore_dialog_suspended_ghosts(&self) {
        let _ops = self.hotkey_ops.lock();
        loop {
            let next = {
                let mut ghosts = self.ghosts.lock().unwrap_or_else(|e| e.into_inner());
                let Some(pos) = ghosts.iter().position(|g| g.dialog_suspended) else {
                    return;
                };
                let g = &mut ghosts[pos];
                g.dialog_suspended = false;
                if g.suspended {
                    // Still yielded to the engine for the run;
                    // `playback_finished` (or the resume's idle
                    // restore) re-arms it.
                    continue;
                }
                if g.armed
                    .is_some_and(|(vk, mods)| self.wait_resume_chord_collides(vk, mods))
                {
                    // The dialog resume re-armed the wait chord
                    // first: park the ghost claim for the wait
                    // tail instead of failing the duplicate
                    // registration and losing it.
                    g.wait_suspended = true;
                    continue;
                }
                // Take `armed` so `chord_held` below does not
                // count this ghost as its own holder.
                (pos, g.ghost_row, g.entry.enabled, g.armed.take())
            };
            let (pos, ghost_row, enabled, armed) = next;
            let Some((vk, mods)) = armed else {
                continue;
            };
            if !enabled || matches!(vk, 91 | 92) || self.chord_held(vk, mods) {
                continue;
            }
            let (generation, callback) = self.press_callback(vk, mods);
            let ok = self
                .host
                .try_register_hotkey(vk, HotkeyModifiers(mods), callback);
            if ok {
                if let Some(g) = self
                    .ghosts
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get_mut(pos)
                {
                    // Only reclaim the slot if it is still the
                    // same ghost and nothing re-armed, disabled
                    // or re-suspended it while the OS call ran.
                    if g.ghost_row == ghost_row
                        && g.entry.enabled
                        && g.armed.is_none()
                        && !g.suspended
                        && !g.dialog_suspended
                        && !g.wait_suspended
                    {
                        g.armed = Some((vk, mods));
                    }
                }
            } else {
                self.disarm_generation_if(vk, mods, generation);
            }
        }
    }

    fn register_all(&self) {
        let _ops = self.hotkey_ops.lock();
        self.warn_stored_duplicates();
        self.warn_main_hotkey_conflicts();
        let n = self.store_lock().entries.len();
        // C# RegisterAllHotkeys iterates the collection in order;
        // `register_entry_at` applies the KeyCode!=0 && IsEnabled gate
        // plus the already-registered/chord-held checks.
        for i in 0..n {
            self.register_entry_at(i);
        }
    }

    /// Best-effort hotkey re-arm after a contained panic — the backend
    /// calls inside `register_all` can panic too, so it gets its own
    /// `catch_unwind`; a second panic must not propagate into the
    /// hotkey/UI thread swallow and latch state.
    fn rearm_hotkeys(&self) {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // A run that never started / died in setup must not
            // leave ghosts suspended behind a dead abort chord.
            self.restore_wait_suspended_hotkeys();
            self.restore_suspended_ghosts();
            self.register_all();
        }));
    }

    /// `MacroHotkey.IsEnabled` setter on an orphan (ghost) entry — the
    /// deleted object's checkbox still flips its `Hotkey`: disabling
    /// unregisters the still-live OS hotkey (stopping
    /// `_hotkey_Pressed` -> `Replay`), enabling registers it again —
    /// unless another enabled entry already holds the chord, in
    /// which case enabling is refused (`false`, stays disabled)
    /// instead of leaving a checked-but-dead row.
    ///
    /// `ghost_row` identifies the runtime ghost by its ROW id — the
    /// bin's `GHOST_ROW_ID_BASE` + snapshot slot, i.e. the
    /// `ListViewItem.Tag` identity. Keying on the display chord instead
    /// would alias two deleted entries that share one (one armed, one
    /// not); C#'s per-item `Tag` never does. Every deleted entry that
    /// produced a ghost row has a runtime ghost, registered or not:
    /// C#'s orphaned `MacroHotkey` object stays alive either way, so
    /// checking the box on a never-registered orphan really does
    /// `RegisterHotkey` (and unchecking an already-unregistered one is
    /// the `_hotkey.Registered` guard no-op).
    ///
    /// FIDELITY NOTE: C# hotkeys are per-`MacroHotkey`; ours are
    /// chord-keyed with ONE OS registration + dispatch callback per
    /// chord. That is equivalent here because `chord_held` guarantees
    /// at most one holder per chord — unregistering/registering the
    /// chord IS the per-entry operation. The residual approximation:
    /// `enabled` is also honoured inside `hotkey_pressed`/`chord_held`
    /// as a guard, so a disabled ghost can never replay even if a
    /// stale callback fires.
    fn set_ghost_enabled(&self, ghost_row: usize, enabled: bool) -> bool {
        let _ops = self.hotkey_ops.lock();
        // Refuse a disabled→enabled transition onto a chord another
        // enabled entry already holds (live store or armed holder):
        // first-wins registration would leave the ghost checked but
        // silently dead. Peek first so the refusal touches nothing;
        // the caller surfaces why and the checkbox reverts.
        if enabled {
            let peek = {
                let ghosts = self.ghosts.lock().unwrap_or_else(|e| e.into_inner());
                ghosts
                    .iter()
                    .find(|g| g.ghost_row == Some(ghost_row))
                    .map(|g| (g.entry.enabled, g.entry.vk, g.entry.modifier))
            };
            if let Some((false, vk, mods)) = peek {
                let live_duplicate = vk != 0
                    && (main_hotkey_conflict(vk, mods, &self.engine.settings()).is_some()
                        || self.store_lock().entries.iter().any(|other| {
                            other.enabled
                                && hotkey_chords_collide(
                                    other.vk,
                                    HotkeyModifiers(other.modifier),
                                    vk,
                                    HotkeyModifiers(mods),
                                )
                        }));
                if live_duplicate || (vk != 0 && self.chord_held(vk, mods)) {
                    return false;
                }
            }
        }
        let (vk, mods, armed, suspended, dialog_suspended, wait_suspended) = {
            let mut ghosts = self.ghosts.lock().unwrap_or_else(|e| e.into_inner());
            let Some(g) = ghosts.iter_mut().find(|g| g.ghost_row == Some(ghost_row)) else {
                return true;
            };
            if g.entry.enabled == enabled {
                return true;
            }
            g.entry.enabled = enabled;
            // The chord is released on disable; on enable `armed` is
            // re-earned by the `try_register_hotkey` below. (`entry.
            // registered` is deliberately untouched — `armed` is the
            // ghost's registration state; see `GhostHotkey::entry`.)
            // The display chord comes from the ghost's own snapshot —
            // identical to what the bin's ghost row shows.
            let vk = g.entry.vk;
            let mods = g.entry.modifier;
            (
                vk,
                mods,
                g.armed.take(),
                std::mem::take(&mut g.suspended),
                std::mem::take(&mut g.dialog_suspended),
                std::mem::take(&mut g.wait_suspended),
            )
        };
        if !enabled {
            // `UnregisterHotkey` frees the ARMED chord (`_id`-keyed in
            // C#, which can differ from the display chord after a
            // quirky edit) — and only when no OTHER holder keeps it
            // (defensive — `chord_held` should already guarantee
            // uniqueness, but a shared chord must not be killed for
            // the other owner). A suspended ghost's chord is yielded
            // to the engine — the OS registration is the engine's
            // abort/pause, not the ghost's, so leave it alone.
            // The claim this ghost held, once actually released —
            // handed to the next enabled duplicate below. A
            // suspended ghost's claim is released too (the engine
            // keeps the OS chord for the run; `promote_duplicate`'s
            // playback guard defers the duplicate to
            // `playback_finished` in that case).
            // A dialog-suspended ghost's chord is already down
            // for capture — same leave-the-OS-alone treatment,
            // and its claim still frees for promotion (which
            // parks under the dialog).
            // A wait-suspended ghost's chord is the wait's own
            // registration — same leave-the-OS-alone treatment,
            // and its claim frees for promotion (which parks
            // behind the wait).
            let mut freed = armed.filter(|_| suspended || dialog_suspended || wait_suspended);
            if let Some((avk, amods)) =
                armed.filter(|_| !suspended && !dialog_suspended && !wait_suspended)
            {
                if !self.chord_held(avk, amods) {
                    // `armed` was already taken above; a panic here
                    // would drop the record while the OS registration
                    // is likely still live — restore it and surface
                    // the fatal instead of latching a dead chord.
                    let unreg = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        self.host.unregister_hotkey(avk, HotkeyModifiers(amods));
                    }));
                    if let Err(e) = unreg {
                        self.emit_fatal(crate::dialog_shell::panic_text(&*e));
                        if let Some(g) = self
                            .ghosts
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .iter_mut()
                            .find(|g| g.ghost_row == Some(ghost_row))
                        {
                            g.armed = Some((avk, amods));
                        }
                    } else {
                        freed = Some((avk, amods));
                    }
                }
            }
            if let Some((avk, amods)) = freed {
                // Ends this arming (a suspended ghost's generation
                // was already invalidated at the yield): a press
                // accepted before the uncheck must not dispatch
                // onto a later re-check or the promoted duplicate.
                // Inside `hotkey_ops`, so no dispatch can observe
                // the gap between unregister and invalidation.
                self.invalidate_generation(avk, amods);
                self.promote_duplicate(avk, amods);
            }
            return true;
        }
        // `Hotkey.Register` via `GetCanRegister`: skip empty chords and
        // chords already held (1409) — at the CURRENT display chord,
        // which also heals the edit-time modifier skew. `try_register_hotkey`
        // re-checks at the OS level.
        if vk == 0 || matches!(vk, 91 | 92) || self.chord_held(vk, mods) {
            return true;
        }
        // Enabled while a modal dialog captures a chord,
        // mid-playback on the abort/pause chord, or while a
        // wait owns the chord as its resume key: don't arm —
        // park (dialog resume / `playback_finished` / the
        // wait tail registers it) so the checked box is not
        // silently dead after.
        let dialog = self.dialog_hotkeys_suspended();
        let playback =
            self.playing.load(Ordering::SeqCst) && self.playback_chord_collides(vk, mods);
        let wait = self.wait_resume_chord_collides(vk, mods);
        if dialog || playback || wait {
            if let Some(g) = self
                .ghosts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter_mut()
                .find(|g| g.ghost_row == Some(ghost_row))
            {
                g.armed = Some((vk, mods));
                g.dialog_suspended = dialog;
                g.suspended = playback;
                g.wait_suspended = wait;
            }
            return true;
        }
        let (generation, callback) = self.press_callback(vk, mods);
        let registered = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.host
                .try_register_hotkey(vk, HotkeyModifiers(mods), callback)
        }));
        let ok = match registered {
            Ok(ok) => ok,
            Err(e) => {
                self.emit_fatal(crate::dialog_shell::panic_text(&*e));
                false
            }
        };
        if !ok {
            self.disarm_generation_if(vk, mods, generation);
        }
        if ok {
            if let Some(g) = self
                .ghosts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter_mut()
                .find(|g| g.ghost_row == Some(ghost_row))
            {
                g.armed = Some((vk, mods));
            }
        }
        true
    }

    /// `MacroHotkey.KeyCode`/`Modifiers` setters -> `Hotkey.Reregister`
    /// for a ghost (orphan) entry: C# unregisters the old chord and
    /// registers the new one IMMEDIATELY — the setters fire even on
    /// `EditHotkeyForm.btnOK_Click`'s failed-OK path, which writes the
    /// fields before cancelling the close. `ghost_row` identifies the
    /// runtime ghost by its ROW id (the `ListViewItem.Tag` identity —
    /// chord fields can alias between ghosts); `entry` is the committed
    /// snapshot (path/vk/modifier/enabled — the same object the bin's
    /// ghost row displays).
    ///
    /// BUG-FOR-BUG (the specification `btnOK_Click` field order +
    /// the specification): `KeyCode` is assigned BEFORE `Modifiers`, and only
    /// the `KeyCode` setter calls `Reregister` — `Modifiers` is an
    /// auto-property that never re-registers. So the OS hotkey ends up
    /// bound to (NEW vk, OLD modifiers) while the row displays
    /// (NEW vk, NEW modifiers). The pre-edit `Modifiers` value — read
    /// off the ghost's own snapshot before it is overwritten, kept in
    /// sync with the bin's ghost row — is therefore the modifier set
    /// the re-registration uses.
    fn ghost_update(&self, ghost_row: usize, entry: &crate::launcher::HotkeyEntry) {
        let _ops = self.hotkey_ops.lock();
        let (pos, armed, old_mods, suspended, dialog_suspended, wait_suspended) = {
            let mut ghosts = self.ghosts.lock().unwrap_or_else(|e| e.into_inner());
            let Some(pos) = ghosts.iter().position(|g| g.ghost_row == Some(ghost_row)) else {
                return;
            };
            // `_hotkey.Registered` -> `Reregister` only acts when armed.
            let armed = ghosts[pos].armed.take();
            let suspended = std::mem::take(&mut ghosts[pos].suspended);
            let dialog_suspended = std::mem::take(&mut ghosts[pos].dialog_suspended);
            let wait_suspended = std::mem::take(&mut ghosts[pos].wait_suspended);
            // Pre-edit `Modifiers` — the value `KeyCode`'s `Reregister`
            // still sees (see the doc comment above).
            let old_mods = ghosts[pos].entry.modifier;
            let g = &mut ghosts[pos];
            g.entry.vk = entry.vk;
            g.entry.modifier = entry.modifier;
            g.entry.path = entry.path.clone();
            g.entry.enabled = entry.enabled;
            (
                pos,
                armed,
                old_mods,
                suspended,
                dialog_suspended,
                wait_suspended,
            )
        };
        let Some((avk, amods)) = armed else {
            // Never armed (`_registered` false) — `Reregister` is a
            // no-op; the display snapshot above still updated.
            return;
        };
        // `Hotkey.Reregister` order: unregister the old chord first —
        // the ARMED chord, which can differ from the pre-edit display
        // chord after an earlier quirky edit —
        // including when the chord is unchanged (path-only edit),
        // which then re-registers below. Same `chord_held` guard as
        // `set_ghost_enabled`'s disable path: never tear down an OS
        // registration another entry still claims. A suspended
        // ghost's old chord is yielded to the engine — unregistering
        // it would kill abort/pause, so skip the OS call; a
        // dialog-suspended ghost's chord is already down for
        // capture, so skip it too (the edit itself — the
        // failed-OK path — happens under the dialog). A
        // wait-suspended ghost's old chord is the wait's own
        // registration — unregistering it would kill the
        // wait's resume key, so skip it too.
        if !suspended && !dialog_suspended && !wait_suspended && !self.chord_held(avk, amods) {
            // `armed` was already taken above; a panic here would drop
            // the record while the OS registration is likely still
            // live — restore it, surface the fatal, and skip the
            // re-register (the old chord's state is now uncertain).
            let unreg = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.host.unregister_hotkey(avk, HotkeyModifiers(amods));
            }));
            if let Err(e) = unreg {
                self.emit_fatal(crate::dialog_shell::panic_text(&*e));
                if let Some(g) = self
                    .ghosts
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get_mut(pos)
                {
                    g.armed = Some((avk, amods));
                }
                return;
            }
            // The edit ends the old arming even when the re-register
            // below lands on the same chord: a press accepted
            // before the edit must not replay the edited snapshot.
            self.invalidate_generation(avk, amods);
        }
        // `Register` runs while `Modifiers` still holds the PRE-edit
        // value: the OS chord becomes (new vk, OLD mods) even though
        // the stored/displayed snapshot keeps (new vk, new mods).
        // DIVERGENCE: committing "None" (vk=0) makes `Hotkey.Register`
        // throw NotSupportedException("You cannot register an empty
        // hotkey") out of the `KeyCode` setter -> unhandled -> the
        // exception dialog; this implementation silently leaves the ghost unarmed
        // (the old chord was already unregistered above — same end
        // state minus the dialog).
        if entry.is_empty() || matches!(entry.vk, 91 | 92) || self.chord_held(entry.vk, old_mods) {
            // The old chord was freed above — a checked duplicate
            // on it takes over now.
            self.promote_duplicate(avk, amods);
            return;
        }
        // Edited while a modal dialog captures a chord (the
        // failed-OK path keeps the dialog open), onto the
        // abort/pause chord mid-playback, or onto a live
        // wait's resume chord: park instead of arming — the
        // dialog resume / `playback_finished` / wait tail
        // registers the new chord, so capturing it in the
        // still-open dialog cannot replay the ghost.
        let dialog = self.dialog_hotkeys_suspended();
        let playback =
            self.playing.load(Ordering::SeqCst) && self.playback_chord_collides(entry.vk, old_mods);
        let wait = self.wait_resume_chord_collides(entry.vk, old_mods);
        if dialog || playback || wait {
            if let Some(g) = self
                .ghosts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_mut(pos)
            {
                g.armed = Some((entry.vk, old_mods));
                g.dialog_suspended = dialog;
                g.suspended = playback;
                g.wait_suspended = wait;
            }
            self.promote_duplicate(avk, amods);
            return;
        }
        let (vk, mods) = (entry.vk, old_mods);
        let (generation, callback) = self.press_callback(vk, mods);
        let registered = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.host
                .try_register_hotkey(vk, HotkeyModifiers(mods), callback)
        }));
        let ok = match registered {
            Ok(ok) => ok,
            Err(e) => {
                // Old chord was already unregistered above; `armed`
                // stays `None` (taken) — the truthful state.
                self.emit_fatal(crate::dialog_shell::panic_text(&*e));
                false
            }
        };
        if !ok {
            self.disarm_generation_if(vk, mods, generation);
        }
        if ok {
            if let Some(g) = self
                .ghosts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_mut(pos)
            {
                g.armed = Some((vk, mods));
            }
        }
        // If the edit moved the ghost off its old chord (or the
        // re-register failed), a checked duplicate on the old chord
        // takes it over; same-chord re-arm makes this a no-op.
        self.promote_duplicate(avk, amods);
    }

    /// `btnDelete_Click` on a ghost row: `Items.Remove(val)` drops the
    /// orphan's last surviving reference, so — like the hidden-orphan
    /// case in [`LauncherRuntime::remove_entry_remap`] (W2-L9) — the
    /// deterministic stand-in for C#'s `~Hotkey` finalizer frees the
    /// OS chord NOW instead of leaving the twice-deleted macro firing
    /// (and squatting its chord against `chord_held`) until restart.
    /// Queued-but-not-run presses of this ghost are purged too; a
    /// macro already playing keeps playing (C#'s `PlaybackForm` is
    /// unaffected by the row delete). Unknown row ids are a no-op.
    fn remove_ghost(&self, ghost_row: usize) {
        let _ops = self.hotkey_ops.lock();
        let removed = {
            let mut ghosts = self.ghosts.lock().unwrap_or_else(|e| e.into_inner());
            ghosts
                .iter()
                .position(|g| g.ghost_row == Some(ghost_row))
                .map(|pos| ghosts.remove(pos))
        };
        let Some(ghost) = removed else {
            return;
        };
        self.pending_ghost_replays
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(row, _, _, _)| *row != Some(ghost_row));
        // A suspended ghost yielded its chord to the engine — the OS
        // registration is abort/pause, not the ghost's to free. A
        // dialog-suspended ghost's chord is already down for
        // capture, and a wait-suspended ghost's chord is the
        // wait's own registration. Either way its claim is
        // gone, so a checked duplicate may take over (parked
        // by the promote guards while playback/dialog/wait
        // still hold chords down).
        if ghost.suspended || ghost.dialog_suspended || ghost.wait_suspended {
            if let Some((avk, amods)) = ghost.armed {
                self.promote_duplicate(avk, amods);
            }
            return;
        }
        let Some((avk, amods)) = ghost.armed else {
            return;
        };
        // Never tear down an OS registration another holder claims:
        // a live registered entry, or a remaining ghost armed on the
        // same chord (any enabled state — its `armed` record asserts
        // the OS registration exists; cf. `chord_held`, whose enabled
        // term is a registration-time gate, not a teardown guard).
        let held_by_other = {
            let store = self.store_lock();
            store.entries.iter().any(|e| {
                e.registered
                    && hotkey_chords_collide(
                        e.vk,
                        HotkeyModifiers(e.modifier),
                        avk,
                        HotkeyModifiers(amods),
                    )
            })
        } || self
            .ghosts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|g| {
                g.armed.is_some_and(|(gvk, gmods)| {
                    hotkey_chords_collide(gvk, HotkeyModifiers(gmods), avk, HotkeyModifiers(amods))
                })
            });
        if held_by_other {
            return;
        }
        // A panic here would drop the record while the OS registration
        // is likely still live — restore the ghost and surface the
        // fatal, like `set_ghost_enabled`'s disable path.
        let unreg = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.host.unregister_hotkey(avk, HotkeyModifiers(amods));
        }));
        if let Err(e) = unreg {
            self.emit_fatal(crate::dialog_shell::panic_text(&*e));
            self.ghosts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(ghost);
        } else {
            self.invalidate_generation(avk, amods);
            self.promote_duplicate(avk, amods);
        }
    }

    /// `Hotkey.Pressed` -> `MacroHotkey._hotkey_Pressed` -> `Replay`.
    /// C# dispatches by unique hotkey id to the `MacroHotkey` that
    /// actually registered; with chord-keyed dispatch the owner is the
    /// entry whose `registered` flag is set (at most one per chord —
    /// `register_entry_at` enforces the 1409 failure). A deleted entry
    /// keeps its registration as a ghost and still replays.
    fn hotkey_pressed(&self, vk: i32, mods: i32, generation: u64) {
        // Held across the generation check, revalidation and the
        // replay start (or queue push): a disable/delete/edit
        // either lands first — invalidating `generation`, so this
        // press drops even if the chord was re-armed meanwhile —
        // or waits until the start it raced has linearized.
        let _ops = self.hotkey_ops.lock();
        if !self.generation_current(vk, mods, generation) {
            return;
        }
        let found = {
            let store = self.store_lock();
            store
                .entries
                .iter()
                .enumerate()
                .find(|(_, e)| e.enabled && e.registered && e.vk == vk && e.modifier == mods)
                .map(|(i, e)| (i, e.clone()))
        };
        if let Some((index, entry)) = found {
            self.replay(index, &entry);
            return;
        }
        let ghost = self
            .ghosts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|g| {
                // `MacroHotkey.IsEnabled = false` on the orphan
                // unregisters its hotkey, so `_hotkey_Pressed` ->
                // `Replay` never fires — a disabled ghost must not
                // replay even if its chord callback is still live. The
                // callback fires on the ARMED chord, which can differ
                // from the display chord after a quirky edit. A
                // suspended ghost yielded its chord to abort/pause —
                // a stale callback must not queue a replay either.
                g.entry.enabled
                    && !g.suspended
                    && !g.dialog_suspended
                    && !g.wait_suspended
                    && g.armed == Some((vk, mods))
            })
            .map(|g| (g.ghost_row, g.entry.clone()));
        if let Some((ghost_row, entry)) = ghost {
            // `MacroHotkey.Replay` has NO re-entrancy guard: ghost
            // chords stay registered during playback
            // (`UnregisterAllHotkeys` only covers collection entries)
            // and a press spawns a SECOND concurrent `PlaybackForm`.
            // This implementation's single `PlaybackEngine` cannot run two
            // playbacks, so instead of dropping the press (the I14
            // `playing` guard covers only the btnPlay/live-entry path)
            // we queue it — `playback_finished` drains the queue FIFO,
            // so the macro still runs, just sequentially. Residual
            // divergence: a press landing in the tiny window between
            // the `playing` check and the queue push (or after the
            // last `playback_finished` drain) waits for the NEXT run's
            // finish — effectively lost if none comes, same as the old
            // unconditional drop but far narrower.
            if self.playing.load(Ordering::SeqCst) {
                // One pending press per ghost: holding the chord
                // autorepeats the OS hotkey (no MOD_NOREPEAT), and
                // queueing every repeat would run the macro once per
                // repeat after the current run finishes. Ghosts are
                // identified by row id; hidden orphans (no row) by
                // their armed chord.
                let mut pending = self
                    .pending_ghost_replays
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let already_queued = pending.iter().any(|(row, e, _, _)| match (row, ghost_row) {
                    (Some(a), Some(b)) => *a == b,
                    (None, None) => e.vk == entry.vk && e.modifier == entry.modifier,
                    _ => false,
                });
                if !already_queued {
                    pending.push_back((ghost_row, entry, (vk, mods), generation));
                }
            } else {
                // No list index — `playing_index` stays -1 like an
                // unknown row.
                self.replay(usize::MAX, &entry);
            }
        }
    }

    /// `MacroHotkey.Replay`: File.Exists gate -> UnregisterAllHotkeys ->
    /// load .mcr -> play -> (Finished) dispose + RegisterAllHotkeys.
    fn replay(&self, index: usize, entry: &crate::launcher::HotkeyEntry) -> bool {
        // Serialize the start against entry/ghost mutation (see
        // `hotkey_pressed`); reentrant for dispatch/drain callers
        // already holding it.
        let _ops = self.hotkey_ops.lock();
        // The whole start runs inside a `playback_starting`
        // scope so an OS close of the playback strip landing
        // mid-start keeps the strip shown instead of stranding
        // the newborn run (see the field docs).
        self.with_playback_starting(|| self.replay_inner(index, entry))
    }

    fn replay_inner(&self, index: usize, entry: &crate::launcher::HotkeyEntry) -> bool {
        // `Replay` gates ONLY on `File.Exists(Macropath)` — an empty
        // hotkey chord doesn't block the Play button path. Gate and
        // read both use `replay_path`: a stored trailing-separator
        // spelling (`a.mcr/`) heals read-side to the file it names
        // (stored spelling untouched), so live, ghost and queued
        // presses all replay without an Edit Hotkey round-trip.
        let replay_path = entry.replay_path().into_owned();
        if replay_path.as_os_str().is_empty() || !replay_path.is_file() {
            return false;
        }
        if self.playing.swap(true, Ordering::SeqCst) {
            return false; // re-entrancy guard (see `playing` field docs)
        }
        // Fresh `PlaybackForm` per Replay — a previous run's strip
        // dismissal must not leak into this session.
        self.playback_strip_dismissed.store(false, Ordering::SeqCst);
        // `UnregisterAllHotkeys` + `ReadCommandsFromFile` run INSIDE the
        // catch_unwind: a panic in a backend `unregister_hotkey` or the
        // `.mcr` read must not leave `playing` latched (every later
        // replay would early-return and `Finished` — the only
        // `RegisterAllHotkeys` trigger — never fires). The Err arm
        // unlatches and re-arms best-effort.
        let loaded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.unregister_all_registered();
            // Ghosts survive `UnregisterAllHotkeys`; one armed on
            // the abort/pause chord would shadow the engine's
            // registration for the whole run — yield it until
            // `playback_finished` restores it.
            self.suspend_ghosts_on_playback_chords();
            self.load_collection(&replay_path)
        }));
        let collection = match loaded {
            Err(e) => {
                self.playing.store(false, Ordering::SeqCst);
                self.emit_fatal(crate::dialog_shell::panic_text(&*e));
                self.rearm_hotkeys();
                return false;
            }
            Ok(Err(message)) => {
                // `ReadCommandsFromFile` throws out of `Replay` into
                // `Program.Main`'s catch -> modal `ExceptionForm` ->
                // process exit. Hotkeys stay unregistered (the specified
                // `RegisterAllHotkeys` only runs from
                // `PlaybackFinished`, which never fires).
                self.playing.store(false, Ordering::SeqCst);
                self.emit_fatal(format!("System.Exception: {message}"));
                return false;
            }
            Ok(Ok(collection)) => collection,
        };
        // A panic in `engine.load_collection`/`start` (contained by the
        // backend's `catch_unwind` on the hotkey thread) must not
        // leave `playing` latched and every hotkey unregistered —
        // mirror the parse-error arm's recovery, plus a best-effort
        // re-arm since no `Finished` event may ever fire.
        let started = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // Fresh `PlaybackForm` per Replay: strip events/requests
            // still queued from the PREVIOUS run (the 50 ms tick may
            // not have drained them — a ghost replay starts from
            // inside the previous `Finished` emit) belong to the
            // disposed form. Applying them after this run's
            // `NotifyStarted` would resurrect its "Stopped." state /
            // sticky pause verb, and a leftover
            // `PlaybackWaitUser { waiting: true }` (stop during WAIT
            // FOR USER never queues the `false`) would disable this
            // run's pause button. Modal/title requests stay: a modal
            // blocks its worker, so none can be stale here.
            self.playback_events
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            self.ui_requests
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|r| !matches!(r, UiRequest::PlaybackWaitUser { .. }));
            self.engine.load_collection(&collection);
            // An empty `.mcr` still goes through `engine.start()`:
            // `StartPlayback` has no empty guard — the worker
            // finishes instantly, `Finished` fires and
            // `playback_finished` re-arms the hotkeys, exactly
            // like `PlaybackForm_FormClosing` ->
            // `RegisterAllHotkeys`.
            self.playing_index.store(index as i64, Ordering::SeqCst);
            self.last_replay_index.store(index as i64, Ordering::SeqCst);
            // New `PlaybackForm` in C# — bump BEFORE
            // `engine.start()` so the strip tick can never
            // observe `playing` without the matching run id.
            self.playback_run.fetch_add(1, Ordering::SeqCst);
            self.engine.start();
        }));
        if let Err(e) = started {
            self.playing.store(false, Ordering::SeqCst);
            // Clear the tint/replay state set inside the panicked
            // closure — a failed ExceptionForm build doesn't quit the
            // loop, so a stale playing_index would tint the row and let
            // play_pause_toggle resurrect a dead run.
            self.playing_index.store(-1, Ordering::SeqCst);
            self.last_replay_index.store(-1, Ordering::SeqCst);
            self.emit_fatal(crate::dialog_shell::panic_text(&*e));
            self.rearm_hotkeys();
            return false;
        }
        if self.playing.load(Ordering::SeqCst)
            && self.engine.is_stopped()
            && self.engine.finished()
            && !self.engine.restart_pending()
        {
            // `engine.start()` was vetoed by its liveness guard: the
            // previous run's worker was still tearing down. That window
            // is reachable because `playback_finished` clears `playing`
            // and re-arms the launcher chords from inside the `Finished`
            // emit, before the worker marks itself done — a chord press
            // landing there replays into a dying worker. No new worker
            // exists and no second `Finished` will fire, so unlatch and
            // re-arm like the panic arm instead of wedging `playing`
            // (and every hotkey) until restart. The `finished()` term
            // separates this from a legit run stopped during start
            // (its `Finished` is still to come and clears `playing`)
            // and from an instant finish (the handler already cleared
            // `playing` before this check can observe it).
            self.playing.store(false, Ordering::SeqCst);
            self.playing_index.store(-1, Ordering::SeqCst);
            self.rearm_hotkeys();
            return false;
        }
        true
    }

    /// `MacroHotkey.LoadFromFile` -> `ReadCommandsFromFile` +
    /// `MacroCommandsCollection(playForm, cmds)`: parse the top-level
    /// file strictly ([`mcr::parse_commands`], first bad line aborts like
    /// the specified throw), then `add` each command so PLAY MACRO inlining and
    /// the LABEL map behave exactly like the collection ctor.
    fn load_collection(&self, path: &std::path::Path) -> Result<MacroCommandsCollection, String> {
        // Verbatim path: a non-UTF-8 macro name replays the file
        // actually named; only the error text is lossy.
        let text = mcr::read_text_csharp_path(path)
            .map_err(|e| macro_file_error_text("read", path, &e))?;
        let commands =
            mcr::parse_commands(&text).map_err(|e| macro_file_error_text("parse", path, &e))?;
        let mut collection = MacroCommandsCollection::new();
        // Relative PLAY MACRO children anchor to the entry file's
        // folder (CWD fallback): the launcher process's working
        // directory is wherever it was started from, not where the
        // macro lives.
        collection.set_play_macro_anchor_file(Some(path));
        // PLAY MACRO children parse strict-all-or-nothing like the specified
        // `ReadCommandsFromFile` throw — a bad child line drops the whole
        // child file rather than keeping the commands before the error.
        collection.set_parser(FileMacroParser::new(|text: &str| {
            mcr::parse_commands(text).unwrap_or_default()
        }));
        // Route collection warnings to our sink. Duplicate-LABEL
        // firings are counted and queued once (see
        // `duplicate_label_warning_text`): queueing one modal per
        // duplicate trapped the user dismissing identical boxes
        // before the macro could play. Other warnings (PLAY MACRO
        // truncation, already capped to one per build) queue as
        // they fire.
        let dup_warnings = Arc::new(AtomicU64::new(0));
        let dup_counter = Arc::clone(&dup_warnings);
        let weak = self.weak();
        collection.set_message_handler(move |msg| {
            if msg == openrecorder_engine::DUP_LABEL_WARNING {
                dup_counter.fetch_add(1, Ordering::SeqCst);
            } else if let Some(inner) = weak.upgrade() {
                inner.queue_warning_message(msg);
            }
        });
        for command in commands {
            collection.add(command);
        }
        if let Some(text) =
            openrecorder_engine::duplicate_label_warning_text(dup_warnings.load(Ordering::SeqCst))
        {
            self.queue_warning_message(&text);
        }
        Ok(collection)
    }

    /// `frmPlay_PlaybackFinished`: `PlaybackForm_FormClosing` unregisters
    /// the playback abort/pause chords (guarded by their `Registered`
    /// flags — the engine's tracked-chord slots), then dispose +
    /// `RegisterAllHotkeys`. Without the unregister the chords stayed
    /// live after playback: pause could silently restart the macro and
    /// the chords squatted against launcher entries.
    fn playback_finished(&self) {
        // Re-arm + pending-ghost drain serialize against dispatch
        // and mutation like every other hotkey path.
        let _ops = self.hotkey_ops.lock();
        self.playing.store(false, Ordering::SeqCst);
        self.playing_index.store(-1, Ordering::SeqCst);
        // Runs inside the engine's event-dispatch swallow: a panic in
        // `unregister_playback_hotkeys` or `register_all` (backend
        // hotkey calls) would be silently dropped, leaving launcher
        // hotkeys partially unregistered with no fatal surfaced.
        // Contain it, report it, and still attempt the re-arm.
        if let Err(e) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.engine.unregister_playback_hotkeys();
            // Claimants parked on a wait resume chord reclaim
            // it here when the wait tail never ran (stop during
            // the wait, panic recovery); under a dialog the
            // park transfers to the dialog resume instead.
            self.restore_wait_suspended_hotkeys();
            // Ghosts that yielded abort/pause for the run reclaim
            // their chords before live entries re-arm, keeping the
            // priority they held before playback.
            self.restore_suspended_ghosts();
            self.register_all();
        })) {
            self.emit_fatal(crate::dialog_shell::panic_text(&*e));
            self.rearm_hotkeys();
        }
        // Drain ghost-chord presses queued during playback (C# ran them
        // as concurrent PlaybackForms — impossible on the single
        // engine, so they run sequentially here). Stop at the first
        // replay that actually starts: it re-arms `playing` and the
        // rest wait for the NEXT Finished. `replay()`'s own gates
        // (File.Exists, parse) decide per entry — a refused press is
        // skipped like C#'s `Replay` no-op, not retried.
        loop {
            let next = self
                .pending_ghost_replays
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .pop_front();
            let Some((ghost_row, entry, (vk, mods), generation)) = next else {
                break;
            };
            // The press was queued under an arming generation: if
            // the ghost was disabled, deleted or edited while it
            // waited — even if re-enabled/re-armed since — that
            // generation is gone and the press drops instead of
            // replaying the current snapshot. The live-ghost
            // re-resolve below is belt-and-braces for mutations
            // that never held an arming.
            if !self.generation_current(vk, mods, generation) {
                continue;
            }
            let entry = match ghost_row {
                Some(row) => {
                    let current = self
                        .ghosts
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .iter()
                        .find(|g| g.ghost_row == Some(row))
                        .map(|g| g.entry.clone());
                    match current {
                        Some(e) if e.enabled => e,
                        _ => continue,
                    }
                }
                None => entry,
            };
            if self.replay(usize::MAX, &entry) {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::launcher::HotkeyEntry;
    use openrecorder_engine::backends::MockHost;
    use std::sync::atomic::AtomicUsize;

    fn entry(vk: i32, modifier: i32, path: &str, enabled: bool) -> HotkeyEntry {
        HotkeyEntry {
            vk,
            modifier,
            path: path.into(),
            enabled,
            registered: false,
            extra: Default::default(),
        }
    }

    fn runtime_with(entries: Vec<HotkeyEntry>) -> (LauncherRuntime, Arc<MockHost>) {
        let mut platform = MockHost::new();
        platform.hotkey_registration_ok = true;
        let host = Arc::new(platform);
        let playback_host = MockHost::new();
        let runtime = LauncherRuntime::with_hosts(
            LauncherStore {
                entries,
                start_minimized: true,
            },
            host.clone(),
            Box::new(playback_host),
            Settings::default(),
        );
        (runtime, host)
    }

    fn wait_until_stopped(rt: &LauncherRuntime) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while rt.is_playing() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    fn launcher_engine_settings_pins_csharp_consts() {
        // The C# launcher `Settings` hardcodes these as consts and never
        // reads the recorder store — recorder-side edits must not leak in.
        let base = Settings {
            block_input_on_playback: true,
            play_rec_forms_on_the_right: true,
            pause_on_mouse: true,
            auto_close_shell_open: true,
            playback_speed: 9,
            number_of_playbacks: 7,
            hide_play_wnd: true, // editable — must survive
            ..Default::default()
        };
        let s = launcher_engine_settings(&base);
        assert!(!s.block_input_on_playback);
        assert!(!s.play_rec_forms_on_the_right);
        assert!(!s.pause_on_mouse);
        assert!(!s.auto_close_shell_open);
        assert_eq!(s.playback_speed, 5);
        assert_eq!(s.number_of_playbacks, 1);
        assert!(s.hide_play_wnd);
    }

    #[test]
    fn apply_engine_settings_rearms_abort_chord_mid_playback() {
        // The launcher Settings dialog is reachable while a macro plays
        // (the launcher window stays up), and `apply_engine_settings`
        // promises live application — but pushing the new settings into
        // the engine alone left the OLD abort chord armed: the strip
        // tip already showed the new chord, pressing it did nothing,
        // and only the undocumented old chord still aborted.
        let dir = std::env::temp_dir().join(format!("launcher-rt-rearm-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mcr = dir.join("long.mcr");
        std::fs::write(&mcr, "DELAY : 3000\n").unwrap();

        let (rt, host) = runtime_with(vec![entry(0x58, 0, &mcr.to_string_lossy(), true)]);
        // Idle apply must NOT arm playback chords (pause would restart
        // a loaded macro / squat launcher entry chords).
        let mut changed = Settings::default();
        changed.abort_play_key = 0x57; // W, was Q
        rt.apply_engine_settings(&changed);
        assert!(
            host.calls_named("try_register_hotkey")
                .iter()
                .all(|c| !c.args.contains("vk=87")),
            "idle apply armed the abort chord: {:?}",
            host.calls_named("try_register_hotkey")
        );
        // Restore the default abort chord for the replay below.
        rt.apply_engine_settings(&Settings::default());

        rt.register_all();
        assert!(rt.replay_index(0));
        assert!(rt.is_playing());
        host.clear_calls();

        rt.apply_engine_settings(&changed);
        assert!(
            host.calls_named("try_register_hotkey")
                .iter()
                .any(|c| c.args.contains("vk=87")),
            "new abort chord never registered mid-playback: {:?}",
            host.calls_named("try_register_hotkey")
        );
        assert!(
            host.calls_named("unregister_hotkey")
                .iter()
                .any(|c| c.args.contains("vk=81")),
            "old abort chord never unregistered: {:?}",
            host.calls_named("unregister_hotkey")
        );
        // The new chord actually aborts; the old one is gone.
        assert!(!host.press_registered_hotkey(0x51));
        assert!(host.press_registered_hotkey(0x57));
        wait_until_stopped(&rt);
        assert!(!rt.is_playing());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn add_remove_update_roundtrip() {
        let (rt, _host) = runtime_with(Vec::new());
        let i = rt.add_entry(entry(0x58, 2, "", true));
        assert_eq!(i, 0);
        assert_eq!(rt.entries().len(), 1);

        rt.update_entry(0, entry(0x59, 0, "x.mcr", false));
        assert_eq!(rt.entries()[0].vk, 0x59);
        assert!(!rt.entries()[0].enabled);

        assert!(rt.remove_entry(0).is_some());
        assert!(rt.entries().is_empty());
        assert!(rt.remove_entry(0).is_none());
    }

    #[test]
    fn register_all_skips_empty_and_disabled() {
        let (rt, host) = runtime_with(vec![
            entry(0x58, 2, "", true),       // registers
            entry(0, 0, "x.mcr", true),     // Hotkey.Empty -> skipped
            entry(0x59, 0, "y.mcr", false), // disabled -> skipped
        ]);
        rt.register_all();
        let registered: Vec<i32> = host
            .calls_named("try_register_hotkey")
            .iter()
            .filter_map(|c| {
                // args look like "(vk=88, mods=Control)"
                c.args
                    .trim_start_matches("(vk=")
                    .split(',')
                    .next()
                    .and_then(|s| s.parse().ok())
            })
            .collect();
        assert_eq!(registered, vec![0x58]);
    }

    #[test]
    fn win_key_entry_vks_never_arm() {
        // An in-memory entry pushed without the store sanitize
        // (with_hosts / add_entry / update_entry) can carry
        // LWin/RWin (91/92). The capture control renders those
        // as "None", so registration must skip them like the
        // empty chord — never arm the Win key itself — while
        // Apps (93) still arms.
        let (rt, host) = runtime_with(vec![
            entry(91, 2, "a.mcr", true),
            entry(92, 1, "b.mcr", true),
            entry(93, 0, "c.mcr", true),
        ]);
        rt.register_all();
        let registered: Vec<i32> = host
            .calls_named("try_register_hotkey")
            .iter()
            .filter_map(|c| {
                c.args
                    .trim_start_matches("(vk=")
                    .split(',')
                    .next()
                    .and_then(|s| s.parse().ok())
            })
            .collect();
        assert_eq!(registered, vec![93]);
        assert!(!rt.entries()[0].registered && !rt.entries()[1].registered);

        // add_entry / set_enabled paths skip 91/92 too.
        host.clear_calls();
        let i = rt.add_entry(entry(92, 2, "d.mcr", true));
        assert!(host.calls_named("try_register_hotkey").is_empty());
        assert!(!rt.entries()[i].registered);
        rt.update_entry(i, entry(91, 2, "d.mcr", false));
        assert!(rt.set_enabled(i, true));
        assert!(host.calls_named("try_register_hotkey").is_empty());
        assert!(!rt.entries()[i].registered);
    }

    #[test]
    fn win_key_ghost_vks_never_arm() {
        // Ghost (deleted-entry) registration bypasses the live-entry
        // path pinned above: checking a ghost row, rebinding a ghost,
        // promoting a shadowed ghost duplicate and restoring a
        // suspended ghost each reach `try_register_hotkey` on their
        // own. An in-memory ghost carrying LWin/RWin (91/92, rendered
        // "None" by the capture control) must arm nothing on any of
        // them, while a normal vk (Apps, 93) ghost still arms.
        fn registered_vks(host: &MockHost) -> Vec<i32> {
            host.calls_named("try_register_hotkey")
                .iter()
                .filter_map(|c| {
                    c.args
                        .trim_start_matches("(vk=")
                        .split(',')
                        .next()
                        .and_then(|s| s.parse().ok())
                })
                .collect()
        }
        fn ghost_armed(rt: &LauncherRuntime) -> Vec<Option<(i32, i32)>> {
            rt.inner
                .ghosts
                .lock()
                .unwrap()
                .iter()
                .map(|g| g.armed)
                .collect()
        }

        // set_ghost_enabled: disabled 91/92/93 entries deleted under
        // surviving ghost rows, then each row checked.
        let (rt, host) = runtime_with(vec![
            entry(91, 2, "a.mcr", false),
            entry(92, 1, "b.mcr", false),
            entry(93, 0, "c.mcr", false),
        ]);
        for slot in 0..3 {
            assert!(rt
                .remove_entry_remap(0, Some(GHOST_ROW_ID_BASE + slot))
                .is_some());
        }
        for slot in 0..3 {
            assert!(rt.set_ghost_enabled(GHOST_ROW_ID_BASE + slot, true));
        }
        assert_eq!(registered_vks(&host), vec![93]);
        assert_eq!(ghost_armed(&rt), vec![None, None, Some((93, 0))]);
        assert!(!host.press_registered_hotkey(91));
        assert!(!host.press_registered_hotkey(92));

        // promote_duplicate: freeing a 91/92 chord promotes nobody,
        // even with a checked, unarmed ghost duplicate waiting on it.
        host.clear_calls();
        rt.inner.promote_duplicate(91, 2);
        rt.inner.promote_duplicate(92, 1);
        assert!(host.calls_named("try_register_hotkey").is_empty());
        assert_eq!(ghost_armed(&rt), vec![None, None, Some((93, 0))]);

        // restore_suspended_ghosts: a suspended in-memory 91 ghost
        // never re-arms after playback.
        {
            let mut ghosts = rt.inner.ghosts.lock().unwrap();
            ghosts[0].armed = Some((91, 2));
            ghosts[0].suspended = true;
        }
        rt.inner.restore_suspended_ghosts();
        assert!(host.calls_named("try_register_hotkey").is_empty());
        assert_eq!(ghost_armed(&rt), vec![None, None, Some((93, 0))]);

        // ghost_update: armed normal ghosts rebound onto 91/92 drop
        // their old chord and arm nothing; rebound onto 93 arms.
        let (rt, host) = runtime_with(vec![
            entry(0x58, 0, "a.mcr", true),
            entry(0x59, 0, "b.mcr", true),
            entry(0x5A, 0, "c.mcr", true),
        ]);
        rt.register_all();
        for slot in 0..3 {
            assert!(rt
                .remove_entry_remap(0, Some(GHOST_ROW_ID_BASE + slot))
                .is_some());
        }
        host.clear_calls();
        rt.ghost_update(GHOST_ROW_ID_BASE, &entry(91, 2, "a.mcr", true));
        rt.ghost_update(GHOST_ROW_ID_BASE + 1, &entry(92, 1, "b.mcr", true));
        rt.ghost_update(GHOST_ROW_ID_BASE + 2, &entry(93, 0, "c.mcr", true));
        assert_eq!(registered_vks(&host), vec![93]);
        assert_eq!(ghost_armed(&rt), vec![None, None, Some((93, 0))]);
        assert!(!host.press_registered_hotkey(91));
        assert!(!host.press_registered_hotkey(92));
    }

    #[test]
    fn set_enabled_registers_and_unregisters() {
        let (rt, host) = runtime_with(vec![entry(0x58, 0, "x.mcr", false)]);
        rt.register_all();
        assert!(host.calls_named("try_register_hotkey").is_empty());

        rt.set_enabled(0, true);
        assert_eq!(host.calls_named("try_register_hotkey").len(), 1);

        rt.set_enabled(0, false);
        assert_eq!(host.calls_named("unregister_hotkey").len(), 1);
    }

    #[test]
    fn hotkey_press_replays_and_finished_rearms() {
        let dir = std::env::temp_dir().join(format!("launcher-rt-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mcr = dir.join("ok.mcr");
        // Leading DELAY keeps playback alive long enough for the
        // `is_playing()` assert — a lone instant command can finish
        // before it runs under parallel test load.
        std::fs::write(&mcr, "DELAY : 500\nKeyboard : A : KeyDown\n").unwrap();

        let (rt, host) = runtime_with(vec![entry(0x58, 0, &mcr.to_string_lossy(), true)]);
        rt.register_all();
        assert!(host.press_registered_hotkey(0x58));
        assert!(rt.is_playing());
        assert_eq!(rt.playing_index(), Some(0));
        wait_until_stopped(&rt);
        assert!(!rt.is_playing());
        assert_eq!(rt.playing_index(), None);
        // Finished -> RegisterAllHotkeys: the chord is armed again.
        assert!(host.press_registered_hotkey(0x58));
        wait_until_stopped(&rt);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn replay_during_finished_teardown_does_not_wedge_playing() {
        // `playback_finished` clears `playing` and re-arms the launcher
        // chords from INSIDE the engine's `Finished` emit — the worker
        // thread is still alive then, so a replay landing in that window
        // (the just-re-armed chord pressed at once) has its
        // `engine.start()` vetoed by the liveness guard. `replay` must
        // notice and unlatch instead of leaving `playing` true forever
        // with every hotkey unregistered and no `Finished` to come.
        let dir = std::env::temp_dir().join(format!("launcher-rt-teardown-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mcr = dir.join("ok.mcr");
        std::fs::write(&mcr, "DELAY : 50\n").unwrap();

        let (rt, _host) = runtime_with(vec![entry(0x58, 0, &mcr.to_string_lossy(), true)]);
        // Block the worker inside the first `Finished` emit, after the
        // runtime's own handler (registered first) has run.
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = Mutex::new(Some(release_rx));
        let entered_tx = Mutex::new(Some(entered_tx));
        rt.inner.engine.add_event_handler(move |event| {
            if matches!(event, PlaybackEvent::Finished { .. }) {
                if let Some(tx) = entered_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                    if let Some(rx) = release_rx.lock().unwrap().take() {
                        let _ = rx.recv_timeout(std::time::Duration::from_secs(5));
                    }
                }
            }
        });
        rt.register_all();
        assert!(rt.replay_index(0));
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("Finished emit never reached the blocking handler");
        assert!(!rt.is_playing(), "finished handler clears playing first");
        // The race: replay while the old worker is still tearing down.
        let replayed = rt.replay_index(0);
        let _ = release_tx.send(());
        assert!(
            !replayed,
            "start vetoed by the dying worker must report no replay"
        );
        assert!(!rt.is_playing(), "playing must not latch on a vetoed start");
        // And the launcher still works afterwards (the old worker may
        // need a moment to finish tearing down; a vetoed retry must
        // keep unlatching, not wedge).
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !rt.replay_index(0) {
            assert!(
                std::time::Instant::now() < deadline,
                "replay never recovered after teardown"
            );
            assert!(!rt.is_playing(), "vetoed retry latched playing");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        wait_until_stopped(&rt);
        assert!(!rt.is_playing());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fresh_replay_drops_stale_strip_events_and_wait_requests() {
        // The strip tick drains queued events/requests every 50 ms and
        // keys `NotifyStarted` (fresh PlaybackForm) off the run id,
        // applying it BEFORE the drain. A queued ghost replay starts
        // run B from INSIDE run A's `Finished` emit — before the tick
        // ever drained A's events — so A's `Finished` must not survive
        // into B's drain: applied after B's `Playing...` status it
        // flips the live strip to "Stopped." with abort disabled and
        // exit enabled while B is still running. A leftover
        // `PlaybackWaitUser { waiting: true }` (stop during WAIT FOR
        // USER never queues the `false`) must not survive either, or
        // it disables B's pause button for the whole run.
        let dir = std::env::temp_dir().join(format!("launcher-rt-stale-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.mcr");
        std::fs::write(&a, "DELAY : 200\n").unwrap();
        let b = dir.join("b.mcr");
        std::fs::write(&b, "DELAY : 3000\n").unwrap();

        let (rt, host) = runtime_with(vec![
            entry(0x58, 0, &a.to_string_lossy(), true),
            entry(0x59, 0, &b.to_string_lossy(), true),
        ]);
        rt.register_all();
        assert!(rt.remove_entry_remap(1, Some(GHOST_ROW_ID_BASE)).is_some());
        assert!(rt.replay_index(0));
        // Ghost chord pressed during A (queued) + stale wait
        // request from A.
        assert!(host.press_registered_hotkey(0x59));
        rt.inner
            .ui_requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(UiRequest::PlaybackWaitUser { waiting: true });

        // Wait for the ghost replay (run B) to start from A's Finished.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while rt.playback_run_id() != 2 {
            assert!(
                std::time::Instant::now() < deadline,
                "ghost replay never started run B"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(rt.is_playing(), "run B should be playing");

        let events = rt.drain_playback_events();
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, PlaybackEvent::Finished { .. })),
            "stale Finished from run A leaked into run B's strip drain: {events:?}"
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, PlaybackEvent::StatusChanged(s) if s.starts_with("Playing"))),
            "run B's Playing status missing from drain: {events:?}"
        );
        let requests = rt.drain_ui_requests();
        assert!(
            !requests
                .iter()
                .any(|r| matches!(r, UiRequest::PlaybackWaitUser { .. })),
            "stale PlaybackWaitUser request leaked into run B"
        );

        rt.play_stop();
        wait_until_stopped(&rt);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn playback_strip_os_close_stops_playback_and_allows_hide() {
        // The strip's Close button stops playback, but an OS
        // close (Alt+F4 / WM close once the strip holds focus,
        // e.g. after clicking Pause on Linux) had no handler:
        // the window hid while the run continued — or stayed
        // paused / in WAIT FOR USER — and the tick's shown-latch
        // never re-showed the strip, leaving no stop control.
        // Closing the strip must stop playback exactly like the
        // Close button.
        let dir = std::env::temp_dir().join(format!("launcher-osclose-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mcr = dir.join("ok.mcr");
        std::fs::write(&mcr, "DELAY : 500\nKeyboard : A : KeyDown\n").unwrap();
        let wfu = dir.join("wfu.mcr");
        std::fs::write(&wfu, "WAIT FOR USER : 88 : 3 : 1 : 0\n").unwrap();

        let (rt, _host) = runtime_with(vec![
            entry(0x58, 0, &mcr.to_string_lossy(), true),
            entry(0x59, 0, &wfu.to_string_lossy(), true),
        ]);
        // A close landing while a start is still in flight
        // (`playing` armed, file load / `engine.start()` not yet
        // done) must keep the window shown and stop nothing.
        rt.inner.with_playback_starting(|| {
            assert!(!rt.playback_strip_close_requested());
        });
        assert!(!rt.is_playing());

        // Live run: close stops it and may hide at once.
        assert!(rt.replay_index(0));
        assert!(rt.playback_strip_visible());
        assert!(rt.playback_strip_close_requested());
        wait_until_stopped(&rt);
        assert!(!rt.is_playing());
        assert!(!rt.playback_strip_visible());

        // A close request with no live run (stale, after the
        // finish) still allows the hide.
        assert!(rt.playback_strip_close_requested());

        // Paused run: close-stop finishes it too (the parked
        // worker must not strand the strip).
        assert!(rt.replay_index(0));
        std::thread::sleep(std::time::Duration::from_millis(60)); // inside the delay
        rt.play_pause_toggle();
        assert!(rt.inner.engine.is_paused());
        assert!(rt.playback_strip_close_requested());
        wait_until_stopped(&rt);
        assert!(!rt.is_playing());

        // WAIT FOR USER: pause is disabled in the wait, so the
        // OS close is a real exit path — it must end the wait.
        assert!(rt.replay_index(1));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !rt.inner.engine.waiting_for_user() {
            assert!(
                std::time::Instant::now() < deadline,
                "WAIT FOR USER never engaged"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(rt.playback_strip_close_requested());
        wait_until_stopped(&rt);
        assert!(!rt.is_playing());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn playback_strip_shows_during_wait_for_user_under_hide_play_wnd() {
        // HidePlayWnd hides the launcher strip while running, but
        // WAIT FOR USER blocks on the user: the waiting status and
        // the Stop button must show (like the paused state), or the
        // macro looks hung with no stop control. The tick keys the
        // window off this predicate, so it must include the wait;
        // once the wait times out and playback resumes into the
        // delay, the strip hides again.
        let dir = std::env::temp_dir().join(format!("launcher-waitstrip-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mcr = dir.join("wfu.mcr");
        std::fs::write(
            &mcr,
            "WAIT FOR USER : 88 : 3 : 1 : 1500\nDELAY : 30000\n",
        )
        .unwrap();
        let (rt, host) = runtime_with(vec![entry(0x58, 0, &mcr.to_string_lossy(), true)]);
        let mut settings = Settings::default();
        settings.hide_play_wnd = true;
        rt.apply_engine_settings(&settings);

        assert!(rt.replay_index(0));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !rt.inner.engine.waiting_for_user() {
            assert!(
                std::time::Instant::now() < deadline,
                "WAIT FOR USER never engaged"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(
            rt.playback_strip_visible(),
            "waiting strip stayed hidden under HidePlayWnd"
        );
        // Wait timeout resumes into the delay: hidden again. The
        // mock clock is frozen, so advance it past the timeout.
        host.advance_tick_ms(10_000);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while rt.inner.engine.waiting_for_user() {
            assert!(
                std::time::Instant::now() < deadline,
                "WAIT FOR USER never resumed"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(rt.is_playing());
        assert!(
            !rt.playback_strip_visible(),
            "strip stayed up after the wait resumed"
        );
        rt.play_stop();
        wait_until_stopped(&rt);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn playback_strip_pause_click_after_close_does_not_restart() {
        // The launcher strip only hides on the next shell tick after
        // `Finished` clears `playing`, so its Pause/Play button stays
        // clickable briefly after the Close button (or an OS close).
        // A click in that window reached `engine.pause_resume()` on
        // the stopped engine and RESTARTED the macro the user had
        // just closed — re-arming `playing` so the strip stayed up
        // and the run replayed under the re-armed launcher hotkeys.
        // The strip Play-again restart belongs to a run that ended
        // via Stop/finish with the strip still up, not to a
        // dismissed strip.
        let dir = std::env::temp_dir().join(format!("launcher-closepause-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mcr = dir.join("ok.mcr");
        std::fs::write(&mcr, "DELAY : 500\nKeyboard : A : KeyDown\n").unwrap();
        let (rt, _host) = runtime_with(vec![entry(0x58, 0, &mcr.to_string_lossy(), true)]);

        // Arm 1: Close button during a live run, then the stray
        // Pause click after the finish landed but before the tick
        // hid the strip.
        assert!(rt.replay_index(0));
        assert!(rt.playback_strip_visible());
        rt.playback_strip_close();
        wait_until_stopped(&rt);
        assert!(!rt.is_playing());
        rt.play_pause_toggle();
        std::thread::sleep(std::time::Duration::from_millis(150));
        let restarted_after_close = rt.is_playing();
        rt.play_stop();
        wait_until_stopped(&rt);
        assert!(
            !restarted_after_close,
            "pause click after strip Close restarted the macro"
        );
        assert!(!rt.playback_strip_visible());

        // Arm 2: OS close takes the same dismissed path.
        assert!(rt.replay_index(0));
        assert!(rt.playback_strip_close_requested());
        wait_until_stopped(&rt);
        rt.play_pause_toggle();
        std::thread::sleep(std::time::Duration::from_millis(150));
        let restarted_after_os_close = rt.is_playing();
        rt.play_stop();
        wait_until_stopped(&rt);
        assert!(
            !restarted_after_os_close,
            "pause click after strip OS close restarted the macro"
        );

        // Positive control: a fresh replay after a dismissed strip
        // is a new session — live pause/resume still toggles, and
        // the dismissed latch does not leak into it.
        assert!(rt.replay_index(0));
        std::thread::sleep(std::time::Duration::from_millis(60));
        rt.play_pause_toggle();
        assert!(rt.inner.engine.is_paused(), "live pause broke");
        rt.play_pause_toggle();
        assert!(!rt.inner.engine.is_paused(), "live resume broke");
        rt.play_stop();
        wait_until_stopped(&rt);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn replay_gates_on_missing_file() {
        let (rt, _host) = runtime_with(vec![entry(0x58, 0, "/nonexistent/none.mcr", true)]);
        assert!(!rt.replay_index(0));
        assert!(!rt.is_playing());
    }

    #[test]
    fn duplicate_label_warnings_coalesce_into_one_dialog_per_replay() {
        // The duplicate-LABEL warning fires per duplicate add while
        // the playback collection is built — queueing one modal per
        // duplicate trapped the user dismissing identical boxes.
        // One dialog per replay, naming the count.
        let dir = std::env::temp_dir().join(format!("launcher-rt-duplabel-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mcr = dir.join("dup.mcr");
        std::fs::write(&mcr, "LABEL : x\n".repeat(50)).unwrap();

        let (rt, _host) = runtime_with(vec![entry(0x58, 0, &mcr.to_string_lossy(), true)]);
        assert!(rt.replay_index(0));
        wait_until_stopped(&rt);
        let warnings: Vec<String> = rt
            .drain_ui_requests()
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
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn replay_ignores_empty_chord_but_requires_file() {
        // `Replay` gates only on File.Exists — vk=0 entries can still be
        // played via the Play button (they just never register a hotkey).
        let dir = std::env::temp_dir().join(format!("launcher-rt-empty-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mcr = dir.join("ok.mcr");
        std::fs::write(&mcr, "Keyboard : A : KeyDown\n").unwrap();

        let (rt, _host) = runtime_with(vec![entry(0, 0, &mcr.to_string_lossy(), true)]);
        assert!(rt.replay_index(0));
        wait_until_stopped(&rt);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_error_is_fatal_like_csharp() {
        let dir = std::env::temp_dir().join(format!("launcher-rt-bad-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bad = dir.join("bad.mcr");
        // First malformed line aborts the parse (C# throw port).
        std::fs::write(&bad, "DELAY : abc\n").unwrap();

        // `ReadCommandsFromFile` throws out of `Replay` into
        // `Program.Main`'s catch -> `ExceptionForm` -> process exit.
        // This implementation surfaces the same fatal sink and does NOT re-arm
        // (RegisterAllHotkeys only runs from PlaybackFinished).
        let fatals = Arc::new(Mutex::new(Vec::new()));
        let (rt, host) = runtime_with(vec![entry(0x58, 0, &bad.to_string_lossy(), true)]);
        let f = Arc::clone(&fatals);
        rt.set_on_fatal(move |text| {
            f.lock().unwrap().push(text);
        });
        assert!(!rt.replay_index(0));
        assert!(!rt.is_playing());
        let fatals = fatals.lock().unwrap();
        assert_eq!(fatals.len(), 1);
        assert!(fatals[0].starts_with("System.Exception:"));
        drop(fatals);
        // Hotkeys stay unregistered like the dying C# process.
        assert!(
            !host.calls_named("unregister_hotkeys").is_empty()
                || host.calls_named("try_register_hotkey").is_empty()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remove_entry_frees_hidden_orphan_hotkey() {
        // W2-L9: a deleted entry whose `ListViewItem` did NOT survive
        // (no ghost row) is a hidden orphan. C# leaves it to the
        // `~Hotkey` finalizer — `Unregister` at nondeterministic GC
        // time; Rust has no finalizer, so `remove_entry_remap` frees
        // the OS chord deterministically at delete. (Contrast
        // `ghost_disable_unregisters_and_blocks_replay`: a VISIBLE
        // ghost row keeps its chord until its checkbox is unchecked.)
        let dir = std::env::temp_dir().join(format!("launcher-ghost-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mcr = dir.join("ok.mcr");
        std::fs::write(&mcr, "DELAY : 500\nKeyboard : A : KeyDown\n").unwrap();

        let (rt, host) = runtime_with(vec![entry(0x58, 0, &mcr.to_string_lossy(), true)]);
        rt.register_all();
        assert!(rt.remove_entry(0).is_some());
        assert!(rt.entries().is_empty());
        // The hidden orphan's chord is freed immediately — no ghost
        // keeps it armed until exit.
        assert_eq!(host.calls_named("unregister_hotkey").len(), 1);
        // The chord no longer fires.
        assert!(!host.press_registered_hotkey(0x58));
        assert!(!rt.is_playing());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn duplicate_chord_only_first_registers() {
        // `Hotkey.Register` fails with ERROR_HOTKEY_ALREADY_REGISTERED
        // for the second entry sharing a chord; the press dispatches to
        // the one that actually registered.
        let (rt, host) = runtime_with(vec![
            entry(0x58, 0, "a.mcr", true),
            entry(0x58, 0, "b.mcr", true),
        ]);
        rt.register_all();
        assert_eq!(host.calls_named("try_register_hotkey").len(), 1);

        // Disabling the unregistered duplicate is a no-op unregister.
        rt.set_enabled(1, false);
        assert!(host.calls_named("unregister_hotkey").is_empty());

        // Disabling the owner unregisters the shared chord.
        rt.set_enabled(0, false);
        assert_eq!(host.calls_named("unregister_hotkey").len(), 1);

        // Re-enabling the duplicate now succeeds (chord is free).
        rt.set_enabled(1, true);
        assert_eq!(host.calls_named("try_register_hotkey").len(), 2);
    }

    #[test]
    fn stored_duplicate_warns_once_and_promotes_on_owner_disable() {
        // Stored duplicates (pre-existing data, not created through
        // the now-rejecting enable/edit paths) register first-wins.
        // That must not be silent: the first `register_all` surfaces
        // one warning naming the shared chord, and disabling the
        // owner immediately promotes the next enabled duplicate
        // instead of leaving it checked-but-dead until some later
        // `register_all` (playback finish / dialog close).
        let (rt, host) = runtime_with(vec![
            entry(0x58, 2, "a.mcr", true),
            entry(0x58, 2, "b.mcr", true),
            entry(0x58, 2, "c.mcr", true),
        ]);
        rt.register_all();
        assert_eq!(host.calls_named("try_register_hotkey").len(), 1);
        assert!(rt.entries()[0].registered);
        assert!(!rt.entries()[1].registered);

        let warnings: Vec<String> = rt
            .drain_ui_requests()
            .into_iter()
            .filter_map(|req| match req {
                UiRequest::ShowMessageTitled { text, .. } => Some(text),
                _ => None,
            })
            .collect();
        assert_eq!(warnings.len(), 1, "stored duplicate must surface once");
        assert!(
            warnings[0].contains("b.mcr") && warnings[0].contains("c.mcr"),
            "warning must name the shadowed entries: {}",
            warnings[0]
        );

        // Later register_all passes (playback finish, dialog close)
        // must not re-warn about the same chord.
        rt.register_all();
        assert!(rt.drain_ui_requests().is_empty());

        // Disabling the owner promotes the NEXT duplicate in store
        // order, immediately.
        assert!(rt.set_enabled(0, false));
        assert_eq!(host.calls_named("try_register_hotkey").len(), 2);
        assert!(rt.entries()[1].registered, "b must take over the chord");
        assert!(!rt.entries()[2].registered);

        // And disabling that owner promotes the third.
        assert!(rt.set_enabled(1, false));
        assert_eq!(host.calls_named("try_register_hotkey").len(), 3);
        assert!(rt.entries()[2].registered, "c must take over the chord");
    }

    #[test]
    fn effective_duplicate_alias_and_stray_bits_warns_and_promotes() {
        // Alias VK spelling + stray modifier bits are one effective
        // chord: the second stored entry is shadowed (first wins),
        // the stored-duplicate warning names it, and disabling the
        // owner promotes it — none of this may depend on the OS
        // grab rejecting the second spelling.
        let (rt, host) = runtime_with(vec![
            entry(0x10, 0x4000 | 2, "a.mcr", true), // generic Shift
            entry(0xA0, 2, "b.mcr", true),          // left Shift
        ]);
        rt.register_all();
        assert_eq!(host.calls_named("try_register_hotkey").len(), 1);
        assert!(rt.entries()[0].registered);
        assert!(!rt.entries()[1].registered);
        let warnings: Vec<String> = rt
            .drain_ui_requests()
            .into_iter()
            .filter_map(|req| match req {
                UiRequest::ShowMessageTitled { text, .. } => Some(text),
                _ => None,
            })
            .collect();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("b.mcr"), "{}", warnings[0]);
        assert!(rt.set_enabled(0, false));
        assert!(rt.entries()[1].registered, "b must take over the chord");
    }

    #[test]
    fn backend_warning_defers_while_window_not_presented() {
        // Start-minimized to the tray: the session diagnostic is
        // raised at host creation, before the user has seen the
        // launcher window. Draining while unpresented must not
        // turn it into a floating dialog (and must not consume
        // it); the first presented drain surfaces it exactly once.
        // Playback requests still drain while unpresented. The
        // same deferral applies when the window is minimized or
        // tray-hidden again after having been shown.
        let (rt, host) = runtime_with(vec![]);
        let _ = rt.drain_ui_requests_presented(false);
        host.push_backend_warning("Wayland-native session: hotkeys are no-ops");
        host.push_backend_warning("Wayland-native session: hotkeys are no-ops");
        rt.inner
            .ui_requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(UiRequest::PlaybackWaitUser { waiting: true });

        let requests = rt.drain_ui_requests_presented(false);
        assert!(
            !requests
                .iter()
                .any(|r| matches!(r, UiRequest::ShowMessageTitled { .. })),
            "warning dialog queued before first presentation ({} requests)",
            requests.len()
        );
        assert!(
            requests
                .iter()
                .any(|r| matches!(r, UiRequest::PlaybackWaitUser { waiting: true })),
            "playback request must still drain while unpresented"
        );
        // Repeated unpresented ticks keep deferring, not dropping.
        assert!(rt.drain_ui_requests_presented(false).is_empty());

        let requests = rt.drain_ui_requests_presented(true);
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
            vec!["Wayland-native session: hotkeys are no-ops"],
            "deferred warning must surface exactly once on presentation"
        );
        assert!(
            rt.drain_ui_requests_presented(true).is_empty(),
            "warning dialog repeated after presentation"
        );

        // Minimized/tray-hidden again after presentation: new
        // warnings defer instead of floating a dialog with no
        // window context, while playback requests still drain;
        // the restore drain surfaces them once, in raise order.
        host.push_backend_warning("portal session lost");
        host.push_backend_warning("hotkey bind failed");
        rt.inner
            .ui_requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(UiRequest::PlaybackWaitUser { waiting: true });
        let requests = rt.drain_ui_requests_presented(false);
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
        assert!(rt.drain_ui_requests_presented(false).is_empty());

        let requests = rt.drain_ui_requests_presented(true);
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
            rt.drain_ui_requests_presented(true).is_empty(),
            "warning dialog repeated after restore"
        );
    }

    #[test]
    fn deleting_owner_or_ghost_promotes_next_duplicate() {
        // Hidden-orphan delete of the owner frees the chord; the
        // enabled duplicate must claim it at once.
        let (rt, host) = runtime_with(vec![
            entry(0x58, 0, "a.mcr", true),
            entry(0x58, 0, "b.mcr", true),
        ]);
        rt.register_all();
        assert!(rt.remove_entry(0).is_some());
        assert_eq!(host.calls_named("try_register_hotkey").len(), 2);
        assert!(rt.entries()[0].registered, "b must promote on delete");

        // Ghost owner disabled via its checkbox: same promotion.
        let (rt, host) = runtime_with(vec![
            entry(0x58, 0, "a.mcr", true),
            entry(0x58, 0, "b.mcr", true),
        ]);
        rt.register_all();
        assert!(rt.remove_entry_remap(0, Some(GHOST_ROW_ID_BASE)).is_some());
        assert!(!rt.entries()[0].registered, "ghost still holds chord");
        assert!(rt.set_ghost_enabled(GHOST_ROW_ID_BASE, false));
        assert_eq!(host.calls_named("try_register_hotkey").len(), 2);
        assert!(
            rt.entries()[0].registered,
            "b must promote on ghost disable"
        );

        // Ghost owner row deleted outright: same promotion.
        let (rt, host) = runtime_with(vec![
            entry(0x58, 0, "a.mcr", true),
            entry(0x58, 0, "b.mcr", true),
        ]);
        rt.register_all();
        assert!(rt.remove_entry_remap(0, Some(GHOST_ROW_ID_BASE)).is_some());
        rt.remove_ghost(GHOST_ROW_ID_BASE);
        assert_eq!(host.calls_named("try_register_hotkey").len(), 2);
        assert!(rt.entries()[0].registered, "b must promote on ghost delete");

        // The duplicate itself is the ghost (deleted while shadowed,
        // still checked): disabling the live owner arms the ghost.
        let (rt, host) = runtime_with(vec![
            entry(0x58, 0, "a.mcr", true),
            entry(0x58, 0, "b.mcr", true),
        ]);
        rt.register_all();
        assert!(rt.remove_entry_remap(1, Some(GHOST_ROW_ID_BASE)).is_some());
        assert_eq!(host.calls_named("try_register_hotkey").len(), 1);
        assert!(rt.set_enabled(0, false));
        assert_eq!(
            host.calls_named("try_register_hotkey").len(),
            2,
            "checked ghost duplicate must promote"
        );
        // The promoted ghost really holds the OS chord: disabling it
        // unregisters.
        assert!(rt.set_ghost_enabled(GHOST_ROW_ID_BASE, false));
        assert_eq!(host.calls_named("unregister_hotkey").len(), 2);

        // Ghost owner edited onto a different chord: the live
        // duplicate claims the freed chord, the ghost arms its new one.
        let (rt, host) = runtime_with(vec![
            entry(0x58, 0, "a.mcr", true),
            entry(0x58, 0, "b.mcr", true),
        ]);
        rt.register_all();
        assert!(rt.remove_entry_remap(0, Some(GHOST_ROW_ID_BASE)).is_some());
        rt.ghost_update(GHOST_ROW_ID_BASE, &entry(0x59, 0, "a.mcr", true));
        assert!(rt.entries()[0].registered, "b must promote on ghost edit");
        assert_eq!(host.calls_named("try_register_hotkey").len(), 3);
    }

    #[test]
    fn enabling_duplicate_chord_is_rejected_not_silently_dead() {
        // Checking the box on an entry whose chord another enabled
        // entry already holds used to leave it checked but never
        // registered — silently dead. Enabling must refuse and
        // leave the entry disabled so the checkbox reverts and the
        // caller can say why.
        let (rt, host) = runtime_with(vec![
            entry(0x58, 2, "a.mcr", true),
            entry(0x58, 2, "b.mcr", false),
            entry(0x59, 2, "c.mcr", false),
        ]);
        rt.register_all();
        assert_eq!(host.calls_named("try_register_hotkey").len(), 1);

        assert!(!rt.set_enabled(1, true));
        assert!(!rt.entries()[1].enabled, "duplicate enable must not stick");
        assert_eq!(host.calls_named("try_register_hotkey").len(), 1);

        // A different chord enables normally, and the duplicate
        // enables once the holder is disabled.
        assert!(rt.set_enabled(2, true));
        assert!(rt.entries()[2].enabled);
        assert!(rt.set_enabled(0, false));
        assert!(rt.set_enabled(1, true));
        assert!(rt.entries()[1].enabled);

        // An already-enabled stored duplicate is not flipped off
        // by a redundant enable — only the transition into the
        // conflict is refused.
        let (rt, host) = runtime_with(vec![
            entry(0x58, 0, "a.mcr", true),
            entry(0x58, 0, "b.mcr", true),
        ]);
        rt.register_all();
        assert!(rt.set_enabled(1, true));
        assert!(rt.entries()[1].enabled);
        assert_eq!(host.calls_named("try_register_hotkey").len(), 1);

        // Same refusal for a ghost row: enabling the orphan onto a
        // live entry's chord leaves it disabled, so a later enable
        // (once the chord frees) really registers instead of being
        // a no-op on an already-"enabled" dead ghost.
        let (rt, host) = runtime_with(vec![
            entry(0x58, 0, "a.mcr", true),
            entry(0x58, 0, "b.mcr", true),
        ]);
        rt.register_all();
        assert!(rt.remove_entry_remap(1, Some(GHOST_ROW_ID_BASE)).is_some());
        assert!(rt.set_ghost_enabled(GHOST_ROW_ID_BASE, false));
        assert!(!rt.set_ghost_enabled(GHOST_ROW_ID_BASE, true));
        assert_eq!(host.calls_named("try_register_hotkey").len(), 1);
        assert!(rt.set_enabled(0, false));
        assert!(rt.set_ghost_enabled(GHOST_ROW_ID_BASE, true));
        assert_eq!(
            host.calls_named("try_register_hotkey").len(),
            2,
            "ghost enable after refusal must register once free"
        );
    }

    #[test]
    fn enabling_onto_record_or_step_chord_is_refused_and_stored_warns_once() {
        // Record (Ctrl+R) / Step-by-step (Ctrl+Alt+F10) are armed
        // by the recorder window, never by the launcher: enabling
        // an entry onto either chord must refuse like a duplicate
        // entry chord instead of arming a first-wins race, and a
        // stored enabled entry already on one must warn once at
        // register_all rather than silently shadow/be shadowed.
        let (rt, host) = runtime_with(vec![
            entry(0x52, 2, "rec.mcr", false),
            entry(0x79, 2 | 1, "step.mcr", false),
            entry(0x50, 2, "pause.mcr", false), // Play/Pause dual use
        ]);
        rt.register_all();
        assert!(!rt.set_enabled(0, true));
        assert!(!rt.entries()[0].enabled);
        assert!(!rt.set_enabled(1, true));
        assert!(!rt.entries()[1].enabled);
        assert!(rt.set_enabled(2, true), "Play/Pause chord stays enableable");
        assert_eq!(host.calls_named("try_register_hotkey").len(), 1);

        let (rt, _host) = runtime_with(vec![
            entry(0x52, 2, "rec.mcr", true),
            entry(0x58, 2, "ok.mcr", true),
        ]);
        rt.register_all();
        let warnings: Vec<String> = rt
            .drain_ui_requests()
            .into_iter()
            .filter_map(|req| match req {
                UiRequest::ShowMessageTitled { text, .. } => Some(text),
                _ => None,
            })
            .collect();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("rec.mcr") && warnings[0].contains("'Record'"),
            "{}",
            warnings[0]
        );
        rt.register_all();
        assert!(rt.drain_ui_requests().is_empty(), "warn once per runtime");
    }

    #[test]
    fn rows_reflect_entries_and_playing() {
        let (rt, _host) = runtime_with(vec![entry(0x58, 2 | 4, "a.mcr", true)]);
        let rows = rt.rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].hotkey, "Shift+Ctrl+X");
        assert!(rows[0].enabled);
        assert!(!rows[0].playing);
        assert_eq!(rt.playing_index(), None);
    }

    #[test]
    fn show_and_exit_requests_invoke_handlers() {
        // Tray-icon / menu / second-instance ShowMe converge on
        // `request_show`; tray "Exit" on `request_exit`.
        let (rt, _host) = runtime_with(Vec::new());
        let shown = Arc::new(AtomicUsize::new(0));
        let exited = Arc::new(AtomicUsize::new(0));
        {
            let s = Arc::clone(&shown);
            rt.set_show_handler(move || {
                s.fetch_add(1, Ordering::SeqCst);
            });
            let e = Arc::clone(&exited);
            rt.set_exit_handler(move || {
                e.fetch_add(1, Ordering::SeqCst);
            });
        }
        rt.request_show();
        rt.request_show();
        rt.request_exit();
        assert_eq!(shown.load(Ordering::SeqCst), 2);
        assert_eq!(exited.load(Ordering::SeqCst), 1);
    }

    /// `forward_show_me` must contact ONLY the launcher instance — the
    /// `WM_SHOWME2` broadcast is handled solely by the launcher's
    /// `WndProc`; the recorder's `MainForm` handles `WM_SHOWME` (a
    /// different message id) and ignores `WM_SHOWME2`, so forwarding to
    /// the recorder instance would wrongly un-minimize/foreground it.
    #[test]
    fn forward_show_me_targets_only_launcher_instance() {
        use std::sync::mpsc;
        use std::time::Duration;

        let (tx, rx) = mpsc::channel();
        // `InstanceServer::bind` uses the deterministic per-kind port —
        // a concurrent test binary or a live app holding it must skip
        // the test, not fail it (`bind_at` ephemeral ports can't work
        // here: `forward_show_me` always dials `instance_addr`).
        let launcher = match InstanceServer::bind(InstanceKind::Launcher, move |req| {
            tx.send(req).unwrap();
        }) {
            Ok(s) => s,
            Err(e) => {
                openrecorder_engine::err_line!(
                    "forward_show_me_targets_only_launcher_instance: skipping, \
                     launcher instance port busy: {e}"
                );
                return;
            }
        };
        // A recorder-kind listener on its own fixed addr must stay
        // silent — forward_show_me must not connect to it. If that
        // port is busy the silence check is unverifiable, but the
        // launcher-side assertion still runs.
        let (rtx, rrx) = mpsc::channel();
        let recorder = match InstanceServer::bind(InstanceKind::Recorder, move |req| {
            rtx.send(req).unwrap();
        }) {
            Ok(s) => Some(s),
            Err(e) => {
                openrecorder_engine::err_line!(
                    "forward_show_me_targets_only_launcher_instance: recorder \
                     instance port busy, skipping silence check: {e}"
                );
                None
            }
        };

        LauncherRuntime::forward_show_me().unwrap();
        let got = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("launcher instance did not receive ShowMe");
        assert_eq!(got, ShowMeRequest::default());
        if let Some(recorder) = recorder {
            assert!(
                rrx.recv_timeout(Duration::from_millis(300)).is_err(),
                "recorder instance must not receive WM_SHOWME2 forwards"
            );
            recorder.shutdown();
        }
        launcher.shutdown();
    }

    /// `WAIT FOR USER` end-to-end through the launcher playback host:
    /// the engine's `pause_play_wait_for_user` /
    /// `resume_play_wait_for_user` must surface as
    /// `UiRequest::PlaybackWaitUser { waiting }` pairs on
    /// `drain_ui_requests` so the strip can show/hide its waiting state.
    /// `wait_for_anything = 1` + timeout 0 waits forever until input —
    /// `fire_input_watch` on the shared platform host releases it.
    #[test]
    fn wait_for_user_queues_playback_wait_user_requests() {
        let dir = std::env::temp_dir().join(format!("launcher-wfu-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mcr = dir.join("wfu.mcr");
        std::fs::write(&mcr, "WAIT FOR USER : 88 : 3 : 1 : 0\n").unwrap();

        // Same wiring as `LauncherRuntime::new`: the playback host's
        // `Weak<Inner>` back-reference is filled after `with_hosts`
        // returns (the engine is built before `Inner` exists).
        let mut platform = MockHost::new();
        platform.hotkey_registration_ok = true;
        platform.watch_supported = true; // WAIT FOR USER's any-input watch
        let host = Arc::new(platform);
        let link = Arc::new(PlaybackLink::default());
        let playback = Box::new(LauncherPlaybackHost {
            link: Arc::clone(&link),
        });
        let runtime = LauncherRuntime::with_hosts(
            LauncherStore {
                entries: vec![entry(0x58, 0, &mcr.to_string_lossy(), true)],
                start_minimized: true,
            },
            host.clone(),
            playback,
            Settings::default(),
        );
        *link.inner.lock().unwrap_or_else(|e| e.into_inner()) = Some(runtime.inner.weak());

        assert!(runtime.replay_index(0));
        assert!(runtime.is_playing());

        // Drain until the wait begins; keep firing the input watch so an
        // early fire can't be lost before `watch_any_input` registers.
        let mut waits = Vec::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            for r in runtime.drain_ui_requests() {
                if let UiRequest::PlaybackWaitUser { waiting } = r {
                    waits.push(waiting);
                }
            }
            if waits.contains(&true) {
                break;
            }
            host.fire_input_watch();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(
            waits,
            vec![true],
            "PlaybackWaitUser{{waiting:true}} never queued"
        );

        // Release the wait; `resume_play_wait_for_user` must queue
        // `{ waiting: false }` and playback must run to Finished.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline && !waits.contains(&false) {
            host.fire_input_watch();
            for r in runtime.drain_ui_requests() {
                if let UiRequest::PlaybackWaitUser { waiting } = r {
                    waits.push(waiting);
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(
            waits,
            vec![true, false],
            "PlaybackWaitUser{{waiting:false}} never queued"
        );
        wait_until_stopped(&runtime);
        assert!(!runtime.is_playing());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Issue-2 regression: `remove_entry` compacts the store, so a
    /// playing/last-replay row id above the removed index must shift
    /// down — otherwise the play-again tint marks the wrong row.
    #[test]
    fn remove_entry_remaps_playing_and_last_replay_indices() {
        let dir = std::env::temp_dir().join(format!("launcher-remap-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mcr = dir.join("ok.mcr");
        std::fs::write(&mcr, "DELAY : 500\nKeyboard : A : KeyDown\n").unwrap();
        let path = mcr.to_string_lossy().to_string();

        let (rt, _host) = runtime_with(vec![
            entry(0x58, 0, &path, true),
            entry(0x59, 0, &path, true),
            entry(0x5A, 0, &path, true),
        ]);
        // Play entry 2 (top of the list), then delete entry 0 — the
        // playing row id must shift 2 -> 1, not keep tinting row 2
        // (which is now a different macro).
        assert!(rt.replay_index(2));
        assert_eq!(rt.playing_index(), Some(2));
        assert!(rt.remove_entry_remap(0, None).is_some());
        assert_eq!(rt.playing_index(), Some(1));
        wait_until_stopped(&rt);
        assert_eq!(rt.playing_index(), None);

        // last_replay_index rides the same remap: play entry 1 (new
        // index of old entry 2), let it finish, delete entry 0 again
        // -> last replay becomes 0 and Play-again tints row 0.
        assert!(rt.replay_index(1));
        wait_until_stopped(&rt);
        assert!(rt.remove_entry(0).is_some());
        assert_eq!(rt.entries().len(), 1);
        rt.play_pause_toggle(); // stopped engine -> StartPlayback
        assert!(rt.is_playing());
        assert_eq!(rt.playing_index(), Some(0));
        wait_until_stopped(&rt);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A deleted-while-playing entry with a surviving ghost row keeps
    /// the tint on the GHOST id (C# PlaybackForm runs on the orphan);
    /// without a ghost row the id clears.
    #[test]
    fn remove_entry_remap_targets_ghost_row_or_clears() {
        let dir = std::env::temp_dir().join(format!("launcher-gremap-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mcr = dir.join("ok.mcr");
        std::fs::write(&mcr, "DELAY : 500\nKeyboard : A : KeyDown\n").unwrap();
        let path = mcr.to_string_lossy().to_string();

        let ghost_id = GHOST_ROW_ID_BASE;
        let (rt, _host) = runtime_with(vec![
            entry(0x58, 0, &path, true),
            entry(0x59, 0, &path, true),
        ]);
        assert!(rt.replay_index(1));
        assert!(rt.remove_entry_remap(1, Some(ghost_id)).is_some());
        assert_eq!(rt.playing_index(), Some(ghost_id));
        wait_until_stopped(&rt);

        // No ghost: the deleted entry's row id clears to None.
        let (rt2, _h2) = runtime_with(vec![entry(0x58, 0, &path, true)]);
        assert!(rt2.replay_index(0));
        assert!(rt2.remove_entry(0).is_some());
        assert_eq!(rt2.playing_index(), None);
        wait_until_stopped(&rt2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Ghost row replay: `replay_entry` with a `GHOST_ROW_ID_BASE` id
    /// plays the snapshot's stored path, tints the ghost row id, and
    /// does NOT re-register the deleted entry's hotkey chord.
    #[test]
    fn ghost_row_replay_uses_stored_path_without_reregistering() {
        let dir = std::env::temp_dir().join(format!("launcher-grow-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mcr = dir.join("ok.mcr");
        std::fs::write(&mcr, "DELAY : 500\nKeyboard : A : KeyDown\n").unwrap();

        let ghost = entry(0x58, 0, &mcr.to_string_lossy(), true);
        let ghost_id = GHOST_ROW_ID_BASE;
        let (rt, host) = runtime_with(Vec::new());
        let before = host
            .calls_named("try_register_hotkey")
            .iter()
            .filter(|c| c.args.contains("vk=88"))
            .count();
        assert!(rt.replay_entry(ghost_id, &ghost));
        assert!(rt.is_playing());
        assert_eq!(rt.playing_index(), Some(ghost_id));
        // The ghost's chord was never registered by this replay — only
        // the engine's playback chords may register.
        let after = host
            .calls_named("try_register_hotkey")
            .iter()
            .filter(|c| c.args.contains("vk=88"))
            .count();
        assert_eq!(before, after);
        wait_until_stopped(&rt);
        assert_eq!(rt.playing_index(), None);
        // Restart-equivalent: the store never saw the ghost — entries
        // stay empty and nothing persists it.
        assert!(rt.entries().is_empty());
        assert!(rt.store().entries.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A stored entry whose macro path carries trailing separators
    /// (`a.mcr/`, `a.mcr//`, `a.mcr/.`) names a real file but stats
    /// as ENOTDIR, so replay refused it until the entry was opened
    /// in Edit Hotkey and OK'd once. Replay must heal read-side:
    /// live-row and ghost-snapshot replay both run the file, the
    /// stored spelling / enabled state / unknown keys stay exactly
    /// as stored, and directory / missing spellings still refuse.
    #[test]
    fn replay_heals_trailing_separator_macro_path_spelling() {
        let dir = std::env::temp_dir().join(format!("launcher-trailsep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mcr = dir.join("ok.mcr");
        std::fs::write(&mcr, "DELAY : 10\n").unwrap();
        let p = mcr.to_string_lossy().to_string();
        for (i, spelling) in [format!("{p}/"), format!("{p}//"), format!("{p}/.")]
            .into_iter()
            .enumerate()
        {
            let mut e = entry(0x58, 0, &spelling, true);
            e.extra.insert("Future".into(), serde_json::json!(1));
            assert!(e.macro_file_exists(), "gate {spelling:?}");
            let (rt, _host) = runtime_with(vec![e]);
            assert!(rt.replay_index(0), "live replay {spelling:?}");
            wait_until_stopped(&rt);
            let stored = &rt.entries()[0];
            assert_eq!(
                stored.path,
                std::path::PathBuf::from(&spelling),
                "stored spelling untouched {i}"
            );
            assert!(stored.enabled);
            assert_eq!(stored.extra.get("Future"), Some(&serde_json::json!(1)));
            // Ghost snapshot (deleted-entry row / queued press) goes
            // through the same replay funnel.
            let ghost = entry(0x59, 0, &spelling, true);
            assert!(
                rt.replay_entry(GHOST_ROW_ID_BASE, &ghost),
                "ghost replay {spelling:?}"
            );
            wait_until_stopped(&rt);
        }
        for spelling in [
            format!("{}/", dir.display()),
            format!("{}/", dir.join("nope.mcr").display()),
        ] {
            let e = entry(0x58, 0, &spelling, true);
            assert!(!e.macro_file_exists(), "gate {spelling:?}");
            let (rt, _host) = runtime_with(vec![e]);
            assert!(!rt.replay_index(0), "refused {spelling:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `playback_run_id` increments once per fresh `Replay()` — the
    /// strip's `NotifyStarted` key — and NOT on Play-again restarts.
    #[test]
    fn playback_run_id_skips_play_again_restarts() {
        let dir = std::env::temp_dir().join(format!("launcher-prun-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mcr = dir.join("ok.mcr");
        std::fs::write(&mcr, "DELAY : 300\nKeyboard : A : KeyDown\n").unwrap();

        let (rt, _host) = runtime_with(vec![entry(0x58, 0, &mcr.to_string_lossy(), true)]);
        assert_eq!(rt.playback_run_id(), 0);
        assert!(rt.replay_index(0));
        let run1 = rt.playback_run_id();
        assert_eq!(run1, 1);
        wait_until_stopped(&rt);
        // Play-again on the stopped engine restarts the SAME run — no
        // new PlaybackForm in C#, so no new run id.
        rt.play_pause_toggle();
        assert!(rt.is_playing());
        assert_eq!(rt.playback_run_id(), run1);
        wait_until_stopped(&rt);
        // A fresh Replay() bumps it again.
        assert!(rt.replay_index(0));
        assert_eq!(rt.playback_run_id(), run1 + 1);
        wait_until_stopped(&rt);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression: an `.mcr` parsing to ZERO commands must not wedge
    /// the launcher — `Shared::start` early-returns with no `Finished`
    /// event, so `replay` itself restores `playing` and re-arms the
    /// hotkeys (the specified `PlaybackForm.FormClosing` recoverable subset).
    #[test]
    fn replay_empty_mcr_is_noop_and_rearms_hotkeys() {
        let dir = std::env::temp_dir().join(format!("launcher-empty-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let real = dir.join("real.mcr");
        std::fs::write(&real, "DELAY : 200\nKeyboard : A : KeyDown\n").unwrap();
        let empty = dir.join("empty.mcr");
        std::fs::write(&empty, "").unwrap();

        let (rt, host) = runtime_with(vec![
            entry(0x58, 0, &real.to_string_lossy(), true),
            entry(0x59, 0, &empty.to_string_lossy(), true),
        ]);
        rt.register_all();
        let regs = || host.calls_named("try_register_hotkey").len();

        // Sanity: a real macro plays to Finished (`is_stopped` -> true).
        assert!(rt.replay_index(0));
        wait_until_stopped(&rt);
        assert!(!rt.is_playing());

        // Empty .mcr: `StartPlayback` has no empty guard — the
        // worker finishes instantly, `Finished` -> `playback_finished`
        // restores `playing` and re-arms the hotkeys
        // (`RegisterAllHotkeys`). `replay` reports true like any other
        // accepted replay.
        let before = regs();
        assert!(rt.replay_index(1));
        wait_until_stopped(&rt);
        assert!(!rt.is_playing());
        assert_eq!(rt.playing_index(), None);
        assert!(regs() > before);
        assert!(host.press_registered_hotkey(0x59));
        // Pressing replays the empty macro — degenerate finish again,
        // still no wedge.
        wait_until_stopped(&rt);
        assert!(!rt.is_playing());

        // Play-again on the stopped engine restarts the SAME empty
        // loaded collection: another degenerate finish, flags cleared.
        rt.play_pause_toggle();
        wait_until_stopped(&rt);
        assert!(!rt.is_playing());
        assert_eq!(rt.playing_index(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Ghost-row checkbox: disabling the orphan unregisters its still-
    /// live OS chord and blocks replay; re-enabling registers it again
    /// — `MacroHotkey.IsEnabled` on the deleted object.
    #[test]
    fn ghost_disable_unregisters_and_blocks_replay() {
        let dir = std::env::temp_dir().join(format!("launcher-gdis-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mcr = dir.join("ok.mcr");
        std::fs::write(&mcr, "DELAY : 300\nKeyboard : A : KeyDown\n").unwrap();
        let path = mcr.to_string_lossy().to_string();

        let (rt, host) = runtime_with(vec![entry(0x58, 0, &path, true)]);
        rt.register_all();
        // Registered entry deleted under a surviving ghost row -> the
        // runtime ghost is keyed by the row id (`ListViewItem.Tag`).
        assert!(rt.remove_entry_remap(0, Some(GHOST_ROW_ID_BASE)).is_some());
        assert!(host.calls_named("unregister_hotkey").is_empty());

        rt.set_ghost_enabled(GHOST_ROW_ID_BASE, false);
        assert_eq!(host.calls_named("unregister_hotkey").len(), 1);
        // The chord is gone from the backend — nothing can fire it.
        assert!(!host.press_registered_hotkey(0x58));
        assert!(!rt.is_playing());

        // The freed chord can be taken by a live entry (behaviour compatibility: the
        // disabled orphan's hotkey no longer squats it).
        rt.add_entry(entry(0x58, 0, &path, true));
        assert!(host.press_registered_hotkey(0x58));
        assert!(rt.is_playing());
        wait_until_stopped(&rt);

        // Re-enabling the ghost while the chord is taken is refused
        // (duplicate chord) — and the live entry keeps dispatching.
        assert!(!rt.set_ghost_enabled(GHOST_ROW_ID_BASE, true));
        assert!(host.press_registered_hotkey(0x58));
        assert!(rt.is_playing());
        wait_until_stopped(&rt);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Ghost-row hotkey edit: `MacroHotkey.KeyCode`/`Modifiers`
    /// setters -> `Hotkey.Reregister` — the old chord is dropped and
    /// the new one armed, so dispatch/`chord_held` stay consistent.
    #[test]
    fn ghost_rebind_unregisters_old_and_registers_new_chord() {
        let dir = std::env::temp_dir().join(format!("launcher-greb-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mcr = dir.join("ok.mcr");
        std::fs::write(&mcr, "DELAY : 300\nKeyboard : A : KeyDown\n").unwrap();
        let path = mcr.to_string_lossy().to_string();

        let (rt, host) = runtime_with(vec![entry(0x58, 0, &path, true)]);
        rt.register_all();
        assert!(rt.remove_entry_remap(0, Some(GHOST_ROW_ID_BASE)).is_some());

        // Commit a new hotkey on the ghost (vk 0x58 -> 0x59), keyed by
        // the ghost row id like C#'s per-item `Tag`.
        let new_snapshot = entry(0x59, 0, &path, true);
        rt.ghost_update(GHOST_ROW_ID_BASE, &new_snapshot);

        // Old chord dead, new chord armed and replaying the ghost's
        // stored path (playing_index stays -1 like any ghost replay).
        assert!(!host.press_registered_hotkey(0x58));
        assert!(host.press_registered_hotkey(0x59));
        assert!(rt.is_playing());
        wait_until_stopped(&rt);

        // Path-only edit re-registers the SAME chord (Reregister
        // unregisters first, then registers) — still one live chord.
        rt.ghost_update(GHOST_ROW_ID_BASE, &entry(0x59, 0, &path, true));
        assert!(host.press_registered_hotkey(0x59));
        assert!(rt.is_playing());
        wait_until_stopped(&rt);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// M1 regression — `EditHotkeyForm.btnOK_Click` assigns `KeyCode`
    /// BEFORE `Modifiers`, and only the `KeyCode` setter fires
    /// `Hotkey.Reregister` (`Modifiers` is an auto-property that never
    /// re-registers). The OS hotkey therefore ends up bound to
    /// (NEW vk, OLD modifiers) while the row displays (NEW vk, NEW
    /// modifiers) — replicated bug-for-bug for ghost entries.
    #[test]
    fn ghost_update_arms_new_vk_with_old_modifiers() {
        let dir = std::env::temp_dir().join(format!("launcher-gmod-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mcr = dir.join("ok.mcr");
        std::fs::write(&mcr, "DELAY : 300\nKeyboard : A : KeyDown\n").unwrap();
        let path = mcr.to_string_lossy().to_string();

        // Alt+X (vk 0x58, mods 1) registered, then deleted under a
        // surviving ghost row.
        let (rt, host) = runtime_with(vec![entry(0x58, 1, &path, true)]);
        rt.register_all();
        assert!(rt.remove_entry_remap(0, Some(GHOST_ROW_ID_BASE)).is_some());

        // Edit commits vk 0x58->0x59 AND Alt->Ctrl: the snapshot keeps
        // both new values, but the OS re-registration must use the
        // PRE-edit modifiers (Alt).
        rt.ghost_update(GHOST_ROW_ID_BASE, &entry(0x59, 2, &path, true));

        // Old armed chord (0x58, Alt) freed; new OS chord is
        // (0x59, Alt) — NOT the displayed (0x59, Ctrl).
        assert!(host
            .calls_named("unregister_hotkey")
            .iter()
            .any(|c| { c.args.contains("vk=88") && c.args.contains("HotkeyModifiers(1)") }));
        let regs = host.calls_named("try_register_hotkey");
        assert!(
            regs.iter()
                .any(|c| c.args.contains("vk=89") && c.args.contains("HotkeyModifiers(1)")),
            "expected (vk=89, Alt) registration, got {regs:?}"
        );
        assert!(
            !regs
                .iter()
                .any(|c| c.args.contains("vk=89") && c.args.contains("HotkeyModifiers(2)")),
            "displayed (vk=89, Ctrl) must NOT be armed, got {regs:?}"
        );

        // Display snapshot vs armed chord diverge, bug-for-bug.
        {
            let ghosts = rt.inner.ghosts.lock().unwrap();
            assert_eq!(ghosts.len(), 1);
            assert_eq!(ghosts[0].entry.vk, 0x59);
            assert_eq!(ghosts[0].entry.modifier, 2);
            assert_eq!(ghosts[0].armed, Some((0x59, 1)));
        }

        // The quirky armed chord still dispatches to the ghost's path.
        assert!(host.press_registered_hotkey(0x59));
        assert!(rt.is_playing());
        wait_until_stopped(&rt);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// M2 regression — `HotkeyCollection.RemoveAt` orphans the
    /// `MacroHotkey` regardless of `Registered`: a deleted DISABLED
    /// entry's ghost row checkbox drives `IsEnabled` ->
    /// `RegisterHotkey`, so the chord can be armed after deletion.
    #[test]
    fn ghost_row_for_unregistered_entry_arms_on_enable() {
        let dir = std::env::temp_dir().join(format!("launcher-garm-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mcr = dir.join("ok.mcr");
        std::fs::write(&mcr, "DELAY : 300\nKeyboard : A : KeyDown\n").unwrap();
        let path = mcr.to_string_lossy().to_string();

        // Disabled entry: `register_all` never arms it.
        let (rt, host) = runtime_with(vec![entry(0x58, 0, &path, false)]);
        rt.register_all();
        assert!(host.calls_named("try_register_hotkey").is_empty());

        // Surviving ghost row -> runtime ghost exists with `armed` None.
        assert!(rt.remove_entry_remap(0, Some(GHOST_ROW_ID_BASE)).is_some());
        assert!(!host.press_registered_hotkey(0x58));

        // Checking the ghost row's box registers the chord like C#'s
        // `IsEnabled = true` -> `RegisterHotkey` on the orphan.
        rt.set_ghost_enabled(GHOST_ROW_ID_BASE, true);
        assert_eq!(host.calls_named("try_register_hotkey").len(), 1);
        assert!(host.press_registered_hotkey(0x58));
        assert!(rt.is_playing());
        wait_until_stopped(&rt);

        // Unchecking unregisters the armed chord again (the playback
        // engine's own chords share this host — filter to vk=88).
        rt.set_ghost_enabled(GHOST_ROW_ID_BASE, false);
        assert_eq!(
            host.calls_named("unregister_hotkey")
                .iter()
                .filter(|c| c.args.contains("vk=88"))
                .count(),
            1
        );
        assert!(!host.press_registered_hotkey(0x58));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Deleting a ghost ROW (`btnDelete_Click` on the orphan item)
    /// removes its last surviving reference: like the hidden-orphan
    /// case (W2-L9) the deterministic stand-in for C#'s `~Hotkey`
    /// finalizer must free the OS chord at delete. Before this the
    /// runtime ghost stayed armed forever — the twice-deleted macro
    /// kept firing on its chord and `chord_held` blocked any live
    /// entry from ever reusing that chord until restart.
    #[test]
    fn ghost_row_delete_frees_chord_and_blocks_replay() {
        let dir = std::env::temp_dir().join(format!("launcher-gdel-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mcr = dir.join("ok.mcr");
        std::fs::write(&mcr, "DELAY : 300\nKeyboard : A : KeyDown\n").unwrap();
        let path = mcr.to_string_lossy().to_string();

        let (rt, host) = runtime_with(vec![entry(0x58, 0, &path, true)]);
        rt.register_all();
        assert!(rt.remove_entry_remap(0, Some(GHOST_ROW_ID_BASE)).is_some());
        assert!(host.calls_named("unregister_hotkey").is_empty());

        // The ghost row itself is deleted — chord freed immediately.
        rt.remove_ghost(GHOST_ROW_ID_BASE);
        assert_eq!(
            host.calls_named("unregister_hotkey")
                .iter()
                .filter(|c| c.args.contains("vk=88"))
                .count(),
            1
        );
        assert!(!host.press_registered_hotkey(0x58));
        assert!(!rt.is_playing());

        // The freed chord can be taken by a live entry again.
        rt.add_entry(entry(0x58, 0, &path, true));
        assert!(host.press_registered_hotkey(0x58));
        assert!(rt.is_playing());
        wait_until_stopped(&rt);

        // Removing an unknown/already-removed ghost is a no-op and
        // must not tear down the live entry's registration.
        rt.remove_ghost(GHOST_ROW_ID_BASE);
        rt.remove_ghost(GHOST_ROW_ID_BASE + 99);
        assert!(host.press_registered_hotkey(0x58));
        assert!(rt.is_playing());
        wait_until_stopped(&rt);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A ghost-chord press queued during playback must not replay
    /// after the user unchecks the ghost row while it waits: the
    /// queue holds a press-time snapshot, and `playback_finished`'s
    /// drain used to replay it unconditionally — disabling the
    /// orphan (the "stop this chord firing" gesture) had no effect
    /// on the already-queued press, so the macro ran anyway when
    /// the current run finished.
    #[test]
    fn queued_ghost_press_dropped_when_ghost_disabled_before_drain() {
        let dir = std::env::temp_dir().join(format!("launcher-gqueue-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.mcr");
        std::fs::write(&a, "DELAY : 800\n").unwrap();
        let b = dir.join("b.mcr");
        std::fs::write(&b, "DELAY : 3000\n").unwrap();

        let (rt, host) = runtime_with(vec![
            entry(0x58, 0, &a.to_string_lossy(), true),
            entry(0x59, 0, &b.to_string_lossy(), true),
        ]);
        rt.register_all();
        // Entry 1 becomes an armed ghost; entry 0 stays live.
        assert!(rt.remove_entry_remap(1, Some(GHOST_ROW_ID_BASE)).is_some());

        assert!(rt.replay_index(0));
        assert!(rt.is_playing());
        // Ghost chord pressed mid-playback queues (single engine).
        assert!(host.press_registered_hotkey(0x59));
        // User unchecks the ghost row before run A finishes.
        rt.set_ghost_enabled(GHOST_ROW_ID_BASE, false);

        wait_until_stopped(&rt);
        assert!(
            !rt.is_playing(),
            "queued ghost press replayed after disable"
        );
        assert_eq!(
            rt.playback_run_id(),
            1,
            "disabled ghost's queued press started a second run"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Holding a ghost chord down autorepeats the OS hotkey (no
    /// MOD_NOREPEAT), and every repeat used to queue another replay:
    /// the macro then ran once per repeat after the current run
    /// finished. One pending press per ghost is enough — repeats
    /// while one is already queued are dropped.
    #[test]
    fn queued_ghost_presses_dedupe_per_ghost() {
        let dir = std::env::temp_dir().join(format!("launcher-gdedupe-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.mcr");
        std::fs::write(&a, "DELAY : 800\n").unwrap();
        let b = dir.join("b.mcr");
        std::fs::write(&b, "DELAY : 200\n").unwrap();

        let (rt, host) = runtime_with(vec![
            entry(0x58, 0, &a.to_string_lossy(), true),
            entry(0x59, 0, &b.to_string_lossy(), true),
        ]);
        rt.register_all();
        assert!(rt.remove_entry_remap(1, Some(GHOST_ROW_ID_BASE)).is_some());

        assert!(rt.replay_index(0));
        assert!(rt.is_playing());
        for _ in 0..3 {
            assert!(host.press_registered_hotkey(0x59));
        }

        wait_until_stopped(&rt);
        assert!(!rt.is_playing());
        assert_eq!(
            rt.playback_run_id(),
            2,
            "autorepeated ghost presses queued extra replays"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A press the backend accepted while an entry was armed but
    /// that only dispatches after the entry was disabled and
    /// re-enabled (or edited and re-armed, or deleted so a duplicate
    /// took the chord) belongs to the OLD arming: dispatch
    /// revalidation alone finds the chord registered again and
    /// replays, even though the user intervened between press and
    /// dispatch. The stale press must drop; a fresh press on the
    /// current arming still replays.
    #[test]
    fn queued_entry_press_dropped_after_disable_edit_or_delete_rearm() {
        let dir = std::env::temp_dir().join(format!("launcher-genlive-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.mcr");
        std::fs::write(&a, "DELAY : 300\n").unwrap();
        let b = dir.join("b.mcr");
        std::fs::write(&b, "DELAY : 300\n").unwrap();
        let (pa, pb) = (
            a.to_string_lossy().to_string(),
            b.to_string_lossy().to_string(),
        );

        // Disable -> re-enable arm.
        let (rt, host) = runtime_with(vec![entry(0x58, 0, &pa, true)]);
        rt.register_all();
        let mut queued = host.take_queued_hotkey_callback(0x58).unwrap();
        assert!(rt.set_enabled(0, false));
        assert!(rt.set_enabled(0, true));
        queued();
        assert!(
            !rt.is_playing(),
            "stale press replayed after disable/re-enable"
        );
        assert_eq!(rt.playback_run_id(), 0);
        assert!(
            host.press_registered_hotkey(0x58),
            "fresh press must replay"
        );
        assert!(rt.is_playing());
        wait_until_stopped(&rt);

        // Edit (same chord, new path) -> re-arm arm.
        let (rt, host) = runtime_with(vec![entry(0x58, 0, &pa, true)]);
        rt.register_all();
        let mut queued = host.take_queued_hotkey_callback(0x58).unwrap();
        rt.unregister_all();
        rt.update_entry(0, entry(0x58, 0, &pb, true));
        rt.register_all();
        queued();
        assert!(!rt.is_playing(), "stale press replayed after edit/re-arm");
        assert_eq!(rt.playback_run_id(), 0);
        assert!(
            host.press_registered_hotkey(0x58),
            "fresh press must replay"
        );
        assert!(rt.is_playing());
        wait_until_stopped(&rt);

        // Delete -> duplicate promotion arm: the queued press was
        // for the deleted entry, not the duplicate that took over.
        let (rt, host) = runtime_with(vec![entry(0x58, 0, &pa, true), entry(0x58, 0, &pb, true)]);
        rt.register_all();
        let mut queued = host.take_queued_hotkey_callback(0x58).unwrap();
        assert!(rt.remove_entry(0).is_some());
        queued();
        assert!(
            !rt.is_playing(),
            "stale press replayed the promoted duplicate"
        );
        assert_eq!(rt.playback_run_id(), 0);
        assert!(
            host.press_registered_hotkey(0x58),
            "fresh press must replay"
        );
        assert!(rt.is_playing());
        wait_until_stopped(&rt);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Ghost arm of the queued-press rule: a press accepted while
    /// the ghost was armed must not dispatch after the ghost row
    /// was unchecked/rechecked or edited (same chord, new path) —
    /// the re-armed ghost is a new arming. A fresh press still
    /// replays the ghost.
    #[test]
    fn queued_ghost_press_dropped_after_disable_or_edit_rearm() {
        let dir = std::env::temp_dir().join(format!("launcher-genghost-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.mcr");
        std::fs::write(&a, "DELAY : 300\n").unwrap();
        let b = dir.join("b.mcr");
        std::fs::write(&b, "DELAY : 300\n").unwrap();
        let (pa, pb) = (
            a.to_string_lossy().to_string(),
            b.to_string_lossy().to_string(),
        );

        let (rt, host) = runtime_with(vec![entry(0x58, 0, &pa, true)]);
        rt.register_all();
        assert!(rt.remove_entry_remap(0, Some(GHOST_ROW_ID_BASE)).is_some());
        let mut queued = host.take_queued_hotkey_callback(0x58).unwrap();
        assert!(rt.set_ghost_enabled(GHOST_ROW_ID_BASE, false));
        assert!(rt.set_ghost_enabled(GHOST_ROW_ID_BASE, true));
        queued();
        assert!(
            !rt.is_playing(),
            "stale ghost press replayed after disable/re-enable"
        );
        assert_eq!(rt.playback_run_id(), 0);

        let mut queued = host.take_queued_hotkey_callback(0x58).unwrap();
        rt.ghost_update(GHOST_ROW_ID_BASE, &entry(0x58, 0, &pb, true));
        queued();
        assert!(
            !rt.is_playing(),
            "stale ghost press replayed after edit/re-arm"
        );
        assert_eq!(rt.playback_run_id(), 0);

        assert!(
            host.press_registered_hotkey(0x58),
            "fresh ghost press must replay"
        );
        assert!(rt.is_playing());
        wait_until_stopped(&rt);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A ghost press queued during playback carries its arming: if
    /// the ghost is edited (or unchecked/rechecked) while the press
    /// waits, the drain must drop it instead of replaying the
    /// current snapshot — the press predates the user's change.
    #[test]
    fn pending_ghost_press_dropped_when_ghost_edited_before_drain() {
        let dir = std::env::temp_dir().join(format!("launcher-genpend-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.mcr");
        std::fs::write(&a, "DELAY : 800\n").unwrap();
        let b = dir.join("b.mcr");
        std::fs::write(&b, "DELAY : 300\n").unwrap();
        let c = dir.join("c.mcr");
        std::fs::write(&c, "DELAY : 300\n").unwrap();

        let (rt, host) = runtime_with(vec![
            entry(0x58, 0, &a.to_string_lossy(), true),
            entry(0x59, 0, &b.to_string_lossy(), true),
        ]);
        rt.register_all();
        assert!(rt.remove_entry_remap(1, Some(GHOST_ROW_ID_BASE)).is_some());
        assert!(rt.replay_index(0));
        assert!(host.press_registered_hotkey(0x59));
        // Edit the ghost's path while its press waits in the queue.
        rt.ghost_update(
            GHOST_ROW_ID_BASE,
            &entry(0x59, 0, &c.to_string_lossy(), true),
        );
        wait_until_stopped(&rt);
        assert!(!rt.is_playing(), "pending ghost press replayed after edit");
        assert_eq!(rt.playback_run_id(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Dispatch already past the revalidation check serializes
    /// against disable: while a press is inside `replay` (held in
    /// its unregister-all by a gating host), disabling the entry
    /// must not complete underneath it and then let the replay
    /// start anyway — the disable lands after the start it raced.
    #[test]
    fn entry_disable_serializes_against_in_flight_press_dispatch() {
        /// Delegates hotkey registration to a mock, but the first
        /// unregister after `arm` blocks until released — holding
        /// a press dispatch inside `replay`, past revalidation.
        struct GateHost {
            inner: Arc<MockHost>,
            armed: AtomicBool,
            entered: Mutex<Option<std::sync::mpsc::Sender<()>>>,
            release: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
        }
        impl PlatformHost for GateHost {
            fn try_register_hotkey(
                &self,
                vk: i32,
                mods: HotkeyModifiers,
                on_press: Box<dyn FnMut() + Send>,
            ) -> bool {
                self.inner.try_register_hotkey(vk, mods, on_press)
            }
            fn unregister_hotkey(&self, vk: i32, mods: HotkeyModifiers) {
                if self.armed.swap(false, Ordering::SeqCst) {
                    if let Some(tx) = self
                        .entered
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .take()
                    {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = self
                        .release
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .take()
                    {
                        let _ = rx.recv();
                    }
                }
                self.inner.unregister_hotkey(vk, mods);
            }
        }

        let dir = std::env::temp_dir().join(format!("launcher-gengate-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mcr = dir.join("ok.mcr");
        std::fs::write(&mcr, "DELAY : 10\n").unwrap();

        let mut platform = MockHost::new();
        platform.hotkey_registration_ok = true;
        let mock = Arc::new(platform);
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let gate = Arc::new(GateHost {
            inner: Arc::clone(&mock),
            armed: AtomicBool::new(false),
            entered: Mutex::new(Some(entered_tx)),
            release: Mutex::new(Some(release_rx)),
        });
        let rt = LauncherRuntime::with_hosts(
            LauncherStore {
                entries: vec![entry(0x58, 0, &mcr.to_string_lossy(), true)],
                start_minimized: true,
            },
            gate.clone(),
            Box::new(MockHost::new()),
            Settings::default(),
        );
        rt.register_all();
        gate.armed.store(true, Ordering::SeqCst);
        let press_mock = Arc::clone(&mock);
        let press = std::thread::spawn(move || press_mock.press_registered_hotkey(0x58));
        // Dispatch is inside replay, held at the gate.
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("press never entered replay");
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let disable_rt = rt.clone();
        let disable = std::thread::spawn(move || {
            let ok = disable_rt.set_enabled(0, false);
            let _ = done_tx.send(ok);
        });
        let disable_completed_early = done_rx
            .recv_timeout(std::time::Duration::from_millis(500))
            .is_ok();
        // Release the dispatch; the press linearizes first.
        let _ = release_tx.send(());
        let _ = press.join();
        let _ = disable.join();
        wait_until_stopped(&rt);
        assert!(
            !disable_completed_early,
            "disable completed while a press dispatch was past revalidation"
        );
        assert_eq!(rt.playback_run_id(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A sorted-mode ghost whose chord equals the playback abort
    /// chord (Ctrl+Q by default) kept its OS registration through
    /// `UnregisterAllHotkeys` (ghosts are not in the collection), so
    /// the engine's abort registration failed on the taken chord:
    /// pressing Ctrl+Q during playback queued the ghost macro
    /// instead of aborting, and abort-by-hotkey was dead for the
    /// whole run. The ghost must yield the chord for the run and
    /// get it back when playback finishes.
    #[test]
    fn ghost_on_abort_chord_yields_to_playback_and_is_restored() {
        let dir = std::env::temp_dir().join(format!("launcher-gabort-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let live = dir.join("live.mcr");
        std::fs::write(&live, "DELAY : 3000\n").unwrap();
        let ghost = dir.join("ghost.mcr");
        std::fs::write(&ghost, "DELAY : 300\n").unwrap();

        let (rt, host) = runtime_with(vec![
            entry(0x58, 0, &live.to_string_lossy(), true),
            // Ctrl+Q — the default abort-play chord.
            entry(0x51, 2, &ghost.to_string_lossy(), true),
        ]);
        rt.register_all();
        assert!(rt.remove_entry_remap(1, Some(GHOST_ROW_ID_BASE)).is_some());

        assert!(rt.replay_index(0));
        assert!(rt.is_playing());
        // Ctrl+Q must abort the run, not queue the ghost macro.
        assert!(host.press_registered_hotkey_chord(0x51, HotkeyModifiers(2)));
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(1500);
        while rt.is_playing() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(!rt.is_playing(), "abort chord did not stop playback");
        assert_eq!(
            rt.playback_run_id(),
            1,
            "abort chord queued/replayed the ghost macro"
        );

        // Playback finished: the ghost owns Ctrl+Q again and replays.
        assert!(host.press_registered_hotkey_chord(0x51, HotkeyModifiers(2)));
        assert!(rt.is_playing());
        assert_eq!(rt.playback_run_id(), 2);
        wait_until_stopped(&rt);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Alias-VK spelling of the abort chord: a ghost armed on
    /// Ctrl+Print (0x2A) while abort is Ctrl+Snapshot (0x2C) grabs
    /// the same physical key on the Linux/macOS backends, so the
    /// suspend must recognise it exactly like the exact chord —
    /// otherwise the ghost shadows abort for the whole run.
    #[test]
    fn ghost_on_alias_of_abort_chord_yields_to_playback() {
        let dir =
            std::env::temp_dir().join(format!("launcher-gabort-alias-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let live = dir.join("live.mcr");
        std::fs::write(&live, "DELAY : 3000\n").unwrap();
        let ghost = dir.join("ghost.mcr");
        std::fs::write(&ghost, "DELAY : 300\n").unwrap();

        let (rt, host) = runtime_with(vec![
            entry(0x58, 0, &live.to_string_lossy(), true),
            entry(0x2A, 2, &ghost.to_string_lossy(), true), // Ctrl+Print
        ]);
        let mut settings = Settings::default();
        settings.abort_play_key = 0x2C; // Ctrl+Snapshot — same key
        settings.abort_play_key_mod = HotkeyModifiers::CONTROL;
        rt.apply_engine_settings(&settings);
        rt.register_all();
        assert!(rt.remove_entry_remap(1, Some(GHOST_ROW_ID_BASE)).is_some());

        assert!(rt.replay_index(0));
        assert!(rt.is_playing());
        // The ghost's alias chord is yielded: pressing it (as the
        // OS grab would deliver the shared key) must not queue
        // the ghost macro, and the engine abort chord stops.
        assert!(
            !host.press_registered_hotkey_chord(0x2A, HotkeyModifiers(2)),
            "alias ghost chord still armed during playback"
        );
        assert!(host.press_registered_hotkey_chord(0x2C, HotkeyModifiers(2)));
        wait_until_stopped(&rt);
        assert!(!rt.is_playing());
        assert_eq!(rt.playback_run_id(), 1);

        // After the run the ghost owns its chord again and replays.
        assert!(host.press_registered_hotkey_chord(0x2A, HotkeyModifiers(2)));
        assert!(rt.is_playing());
        assert_eq!(rt.playback_run_id(), 2);
        wait_until_stopped(&rt);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Checking a ghost row's box DURING playback must not arm a
    /// chord that collides with abort/pause (it would steal the
    /// chord in any window where the engine has it unregistered,
    /// e.g. WAIT FOR USER, and shadow the re-arm) — and the ghost
    /// must still end up armed once playback finishes, not silently
    /// dead behind a checked box.
    #[test]
    fn ghost_enabled_during_playback_on_abort_chord_arms_after_finish() {
        let dir = std::env::temp_dir().join(format!("launcher-gabort2-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let live = dir.join("live.mcr");
        std::fs::write(&live, "DELAY : 3000\n").unwrap();
        let ghost = dir.join("ghost.mcr");
        std::fs::write(&ghost, "DELAY : 300\n").unwrap();

        let (rt, host) = runtime_with(vec![
            entry(0x58, 0, &live.to_string_lossy(), true),
            // Disabled Ctrl+Q entry -> unarmed ghost.
            entry(0x51, 2, &ghost.to_string_lossy(), false),
        ]);
        rt.register_all();
        assert!(rt.remove_entry_remap(1, Some(GHOST_ROW_ID_BASE)).is_some());

        assert!(rt.replay_index(0));
        assert!(rt.is_playing());
        rt.set_ghost_enabled(GHOST_ROW_ID_BASE, true);
        // Abort still works and does not queue the ghost.
        assert!(host.press_registered_hotkey_chord(0x51, HotkeyModifiers(2)));
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(1500);
        while rt.is_playing() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(!rt.is_playing(), "abort chord did not stop playback");
        assert_eq!(rt.playback_run_id(), 1);

        // After the run the checked ghost is armed and replays.
        assert!(host.press_registered_hotkey_chord(0x51, HotkeyModifiers(2)));
        assert!(rt.is_playing());
        assert_eq!(rt.playback_run_id(), 2);
        wait_until_stopped(&rt);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Deleting a ghost row while its chord is yielded to playback
    /// must not unregister the ENGINE's abort chord (the OS
    /// registration on that chord is the engine's, not the ghost's).
    #[test]
    fn ghost_deleted_during_playback_does_not_kill_abort_chord() {
        let dir = std::env::temp_dir().join(format!("launcher-gabort3-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let live = dir.join("live.mcr");
        std::fs::write(&live, "DELAY : 3000\n").unwrap();
        let ghost = dir.join("ghost.mcr");
        std::fs::write(&ghost, "DELAY : 300\n").unwrap();

        let (rt, host) = runtime_with(vec![
            entry(0x58, 0, &live.to_string_lossy(), true),
            entry(0x51, 2, &ghost.to_string_lossy(), true),
        ]);
        rt.register_all();
        assert!(rt.remove_entry_remap(1, Some(GHOST_ROW_ID_BASE)).is_some());

        assert!(rt.replay_index(0));
        assert!(rt.is_playing());
        rt.remove_ghost(GHOST_ROW_ID_BASE);
        // Abort chord still stops the run.
        assert!(host.press_registered_hotkey_chord(0x51, HotkeyModifiers(2)));
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(1500);
        while rt.is_playing() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(!rt.is_playing(), "abort chord died with the ghost row");
        assert_eq!(rt.playback_run_id(), 1);
        // Ghost gone: nothing owns Ctrl+Q after the run.
        assert!(!host.press_registered_hotkey_chord(0x51, HotkeyModifiers(2)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Same shadow via a LIVE entry on the abort chord: normal
    /// replay is safe (`UnregisterAllHotkeys` frees the chord), but
    /// Play-again restarts with launcher hotkeys re-armed, so the
    /// engine's abort registration failed and Ctrl+Q was dead for
    /// the restarted run. The entry must yield for the restart and
    /// re-arm when it finishes.
    #[test]
    fn live_entry_on_abort_chord_yields_on_play_again() {
        let dir = std::env::temp_dir().join(format!("launcher-labort-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let live = dir.join("live.mcr");
        std::fs::write(&live, "DELAY : 800\n").unwrap();
        let other = dir.join("other.mcr");
        std::fs::write(&other, "DELAY : 300\n").unwrap();

        let (rt, host) = runtime_with(vec![
            entry(0x58, 0, &live.to_string_lossy(), true),
            entry(0x51, 2, &other.to_string_lossy(), true),
        ]);
        rt.register_all();
        assert!(rt.replay_index(0));
        wait_until_stopped(&rt);
        assert!(!rt.is_playing());

        // Play-again: Ctrl+Q must abort the restart, not dispatch
        // to the live entry (whose replay the playing guard drops).
        rt.play_pause_toggle();
        assert!(rt.is_playing());
        assert!(host.press_registered_hotkey_chord(0x51, HotkeyModifiers(2)));
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(1500);
        while rt.is_playing() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(!rt.is_playing(), "abort chord dead on Play-again restart");

        // After the restart the live entry owns Ctrl+Q again.
        assert!(host.press_registered_hotkey_chord(0x51, HotkeyModifiers(2)));
        assert!(rt.is_playing());
        wait_until_stopped(&rt);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn macro_file_error_text_bounds_path_and_error() {
        // Ordinary path and error render exactly as the plain
        // interpolation did.
        let ordinary = macro_file_error_text(
            "read",
            std::path::Path::new("/tmp/macros/hello world.mcr"),
            &"permission denied",
        );
        assert_eq!(
            ordinary,
            "cannot read macro '/tmp/macros/hello world.mcr': permission denied"
        );
        // A crafted stored path (and an error echoing a crafted
        // source line) cannot forge extra lines in the exception
        // dialog: newline/CR/tab/ESC/bidi all render escaped, so
        // the whole text stays one line.
        let evil_path = std::path::Path::new("/tmp/evil\nSystem.Exception: fake\u{202e}x.mcr");
        let evil_error = "bad line\r\t\u{1b}[31m\u{2066}forged";
        let text = macro_file_error_text("parse", evil_path, &evil_error);
        assert_eq!(text.lines().count(), 1, "{text:?}");
        assert!(
            text.contains("evil\\nSystem.Exception: fake\\u{202e}x.mcr"),
            "{text:?}"
        );
        assert!(
            text.contains("bad line\\r\\t\\u{1b}[31m\\u{2066}forged"),
            "{text:?}"
        );
        // Extreme lengths are elided instead of handing the dialog
        // an unbounded body.
        let long_path = std::path::PathBuf::from(format!("/tmp/{}tail.mcr", "a".repeat(1000)));
        let long_error = "e".repeat(1000);
        let text = macro_file_error_text("read", &long_path, &long_error.as_str());
        assert!(
            text.chars().count() <= 384 * 2 + 32,
            "{}",
            text.chars().count()
        );
        assert!(text.contains("tail.mcr"), "{text}");
    }

    #[test]
    fn duplicate_chord_warning_bounds_and_caps_stored_paths() {
        // An ordinary store renders exactly as the plain join did.
        let ordinary = duplicate_chord_warning_text(&[(
            "Ctrl+Alt+X".to_string(),
            vec!["/tmp/a.mcr".to_string(), "/tmp/b.mcr".to_string()],
        )]);
        assert_eq!(
            ordinary,
            "Warning: multiple enabled launcher entries share the same \
             hotkey, so only the first of each group will respond:\n\n\
             Ctrl+Alt+X: /tmp/a.mcr, /tmp/b.mcr\n\n\
             Disable or remove the first entry and the next enabled entry \
             with that hotkey takes over automatically. To use both \
             macros, give one of them a different hotkey."
        );
        // A crafted stored path cannot forge a warning line or
        // reorder its own: the list block keeps one line per group.
        let evil = duplicate_chord_warning_text(&[(
            "Ctrl+Alt+X".to_string(),
            vec![
                "/tmp/evil\nCtrl+Alt+Y: /tmp/fake.mcr".to_string(),
                "/tmp/b\u{202e}c.mcr".to_string(),
            ],
        )]);
        assert_eq!(evil.lines().count(), 5, "{evil:?}");
        assert!(
            evil.contains("evil\\nCtrl+Alt+Y: /tmp/fake.mcr"),
            "{evil:?}"
        );
        assert!(evil.contains("b\\u{202e}c.mcr"), "{evil:?}");
        // Pathological stores are capped with the omitted counts
        // stated: paths per group and groups listed alike.
        let many_paths: Vec<String> = (0..20).map(|i| format!("/tmp/m{i}.mcr")).collect();
        let many_groups: Vec<(String, Vec<String>)> = (0..20)
            .map(|i| (format!("Ctrl+{i}"), many_paths.clone()))
            .collect();
        let capped = duplicate_chord_warning_text(&many_groups);
        assert!(capped.contains("\u{2026}and 12 more"), "{capped}");
        assert!(
            capped.contains("\u{2026}and 12 more hotkey group(s)"),
            "{capped}"
        );
        assert!(!capped.contains("/tmp/m19.mcr"), "{capped}");
        // Header, blank, 8 groups, omitted line, blank, advice.
        assert_eq!(capped.lines().count(), 13, "{capped:?}");
    }

    #[test]
    fn backend_warning_drain_shows_bounded_escaped_line() {
        // Wiring pin: the presented drain surfaces the rendered
        // line, not the verbatim warning text.
        let (rt, host) = runtime_with(vec![]);
        let _ = rt.drain_ui_requests_presented(false);
        host.push_backend_warning("bind failed\nWarning: forged\u{202e}");
        let requests = rt.drain_ui_requests_presented(true);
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
    }

    /// While a launcher dialog captures a chord (Settings' abort
    /// chord, EditHotkey's entry chord), pressing a live entry
    /// chord or a deleted entry's still-armed ghost chord must
    /// not replay instead of being captured — ghost parity with
    /// live entries. The resume re-arms both, exactly once:
    /// nested suspends need matching resumes and an unpaired
    /// resume is a no-op.
    #[test]
    fn dialog_suspend_disarms_live_and_ghost_chords_until_resume() {
        let dir = std::env::temp_dir().join(format!("launcher-dghost-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let live = dir.join("live.mcr");
        std::fs::write(&live, "DELAY : 300\n").unwrap();
        let ghost = dir.join("ghost.mcr");
        std::fs::write(&ghost, "DELAY : 300\n").unwrap();
        let (rt, host) = runtime_with(vec![
            entry(0x58, 0, &live.to_string_lossy(), true),
            entry(0x59, 0, &ghost.to_string_lossy(), true),
        ]);
        rt.register_all();
        assert!(rt.remove_entry_remap(1, Some(GHOST_ROW_ID_BASE)).is_some());

        rt.suspend_hotkeys_for_dialog();
        rt.suspend_hotkeys_for_dialog();
        assert!(
            !host.press_registered_hotkey_chord(0x58, HotkeyModifiers(0)),
            "live chord still armed while a dialog captures a chord"
        );
        assert!(
            !host.press_registered_hotkey_chord(0x59, HotkeyModifiers(0)),
            "ghost chord still armed while a dialog captures a chord"
        );
        assert!(!rt.is_playing());
        // Arming paths landing mid-dialog defer instead of
        // resurrecting a chord under it.
        rt.register_all();
        assert!(!host.press_registered_hotkey_chord(0x58, HotkeyModifiers(0)));
        assert!(!host.press_registered_hotkey_chord(0x59, HotkeyModifiers(0)));

        // One resume only resolves the inner suspend.
        rt.resume_hotkeys_after_dialog();
        assert!(!host.press_registered_hotkey_chord(0x58, HotkeyModifiers(0)));
        assert!(!host.press_registered_hotkey_chord(0x59, HotkeyModifiers(0)));

        rt.resume_hotkeys_after_dialog();
        // Unpaired resume: no-op, chords stay armed exactly once.
        rt.resume_hotkeys_after_dialog();
        assert!(host.press_registered_hotkey_chord(0x59, HotkeyModifiers(0)));
        assert!(rt.is_playing());
        wait_until_stopped(&rt);
        assert!(host.press_registered_hotkey_chord(0x58, HotkeyModifiers(0)));
        assert!(rt.is_playing());
        wait_until_stopped(&rt);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Settings opened during playback captures the abort chord:
    /// pressing the CURRENT abort chord must capture it, not
    /// abort the run — and the resume re-arms it for the still
    /// live run. A ghost on a non-abort chord (armed through
    /// playback) drops for the dialog and comes back too.
    #[test]
    fn dialog_suspend_disarms_abort_chord_during_playback() {
        let dir = std::env::temp_dir().join(format!("launcher-dabort-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let live = dir.join("live.mcr");
        std::fs::write(&live, "DELAY : 3000\n").unwrap();
        let ghost = dir.join("ghost.mcr");
        std::fs::write(&ghost, "DELAY : 300\n").unwrap();
        let (rt, host) = runtime_with(vec![
            entry(0x58, 0, &live.to_string_lossy(), true),
            entry(0x59, 0, &ghost.to_string_lossy(), true),
        ]);
        rt.register_all();
        assert!(rt.remove_entry_remap(1, Some(GHOST_ROW_ID_BASE)).is_some());
        assert!(rt.replay_index(0));
        assert!(rt.is_playing());

        rt.suspend_hotkeys_for_dialog();
        // Ctrl+Q is the default abort chord.
        assert!(
            !host.press_registered_hotkey_chord(0x51, HotkeyModifiers(2)),
            "abort chord still armed while Settings captures it"
        );
        assert!(
            !host.press_registered_hotkey_chord(0x59, HotkeyModifiers(0)),
            "ghost chord still armed while Settings captures a chord"
        );
        assert!(rt.is_playing(), "capturing the abort chord aborted the run");

        rt.resume_hotkeys_after_dialog();
        assert!(host.press_registered_hotkey_chord(0x51, HotkeyModifiers(2)));
        wait_until_stopped(&rt);
        assert!(!rt.is_playing());
        assert_eq!(rt.playback_run_id(), 1, "abort queued/replayed the ghost");
        // Ghost owns its chord again after the run + dialog.
        assert!(host.press_registered_hotkey_chord(0x59, HotkeyModifiers(0)));
        assert!(rt.is_playing());
        wait_until_stopped(&rt);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Playback finishing while a dialog is open must not
    /// resurrect entry/ghost chords under it: the finish tail's
    /// re-arm defers to the dialog resume.
    #[test]
    fn playback_finish_during_dialog_defers_rearm_to_resume() {
        let dir = std::env::temp_dir().join(format!("launcher-dfinish-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let live = dir.join("live.mcr");
        std::fs::write(&live, "DELAY : 3000\n").unwrap();
        let ghost = dir.join("ghost.mcr");
        std::fs::write(&ghost, "DELAY : 300\n").unwrap();
        let (rt, host) = runtime_with(vec![
            entry(0x58, 0, &live.to_string_lossy(), true),
            entry(0x59, 0, &ghost.to_string_lossy(), true),
        ]);
        rt.register_all();
        assert!(rt.remove_entry_remap(1, Some(GHOST_ROW_ID_BASE)).is_some());
        assert!(rt.replay_index(0));
        rt.suspend_hotkeys_for_dialog();
        rt.play_stop();
        wait_until_stopped(&rt);
        assert!(!rt.is_playing());
        assert!(
            !host.press_registered_hotkey_chord(0x58, HotkeyModifiers(0)),
            "finish tail re-armed the live chord under the dialog"
        );
        assert!(
            !host.press_registered_hotkey_chord(0x59, HotkeyModifiers(0)),
            "finish tail re-armed the ghost chord under the dialog"
        );
        rt.resume_hotkeys_after_dialog();
        assert!(host.press_registered_hotkey_chord(0x59, HotkeyModifiers(0)));
        assert!(rt.is_playing());
        wait_until_stopped(&rt);
        assert!(host.press_registered_hotkey_chord(0x58, HotkeyModifiers(0)));
        assert!(rt.is_playing());
        wait_until_stopped(&rt);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Ghost mutations landing while a dialog is open park
    /// instead of arming: the EditHotkey failed-OK field writes
    /// (`ghost_update`, dialog stays open) and a checkbox enable
    /// must not resurrect a chord the capture field is reading,
    /// and disabling a dialog-suspended ghost must not re-arm
    /// on resume.
    #[test]
    fn ghost_mutations_during_dialog_park_until_resume() {
        let dir = std::env::temp_dir().join(format!("launcher-dmut-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ghost = dir.join("ghost.mcr");
        std::fs::write(&ghost, "DELAY : 300\n").unwrap();
        let (rt, host) = runtime_with(vec![
            entry(0x59, 0, &ghost.to_string_lossy(), true),
            entry(0x5A, 0, &ghost.to_string_lossy(), false),
        ]);
        rt.register_all();
        assert!(rt.remove_entry_remap(0, Some(GHOST_ROW_ID_BASE)).is_some());
        assert!(rt
            .remove_entry_remap(0, Some(GHOST_ROW_ID_BASE + 1))
            .is_some());

        rt.suspend_hotkeys_for_dialog();
        // Failed-OK edit moves the armed ghost 0x59 -> 0x57.
        rt.ghost_update(
            GHOST_ROW_ID_BASE,
            &entry(0x57, 0, &ghost.to_string_lossy(), true),
        );
        // Checkbox enable of the disabled ghost.
        assert!(rt.set_ghost_enabled(GHOST_ROW_ID_BASE + 1, true));
        assert!(!host.press_registered_hotkey_chord(0x59, HotkeyModifiers(0)));
        assert!(
            !host.press_registered_hotkey_chord(0x57, HotkeyModifiers(0)),
            "ghost edit armed the new chord under the dialog"
        );
        assert!(
            !host.press_registered_hotkey_chord(0x5A, HotkeyModifiers(0)),
            "ghost enable armed under the dialog"
        );
        assert!(!rt.is_playing());

        rt.resume_hotkeys_after_dialog();
        assert!(host.press_registered_hotkey_chord(0x57, HotkeyModifiers(0)));
        assert!(rt.is_playing());
        wait_until_stopped(&rt);
        assert!(host.press_registered_hotkey_chord(0x5A, HotkeyModifiers(0)));
        assert!(rt.is_playing());
        wait_until_stopped(&rt);

        // Disable while suspended: resume must not resurrect it.
        rt.suspend_hotkeys_for_dialog();
        assert!(rt.set_ghost_enabled(GHOST_ROW_ID_BASE, false));
        rt.resume_hotkeys_after_dialog();
        assert!(!host.press_registered_hotkey_chord(0x57, HotkeyModifiers(0)));
        assert!(!rt.is_playing());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Production wiring (`LauncherRuntime::new`): the
    /// playback host is the launcher host with its
    /// back-reference filled, so wait claim/tail callbacks
    /// reach the runtime. `runtime_with`'s mock playback
    /// host bypasses them.
    fn runtime_with_launcher_host(
        entries: Vec<HotkeyEntry>,
    ) -> (LauncherRuntime, Arc<MockHost>) {
        let mut platform = MockHost::new();
        platform.hotkey_registration_ok = true;
        let host = Arc::new(platform);
        let link = Arc::new(PlaybackLink::default());
        let playback = Box::new(LauncherPlaybackHost {
            link: Arc::clone(&link),
        });
        let runtime = LauncherRuntime::with_hosts(
            LauncherStore {
                entries,
                start_minimized: true,
            },
            host.clone(),
            playback,
            Settings::default(),
        );
        *link.inner.lock().unwrap_or_else(|e| e.into_inner()) = Some(runtime.inner.weak());
        (runtime, host)
    }

    fn wait_for_waiting(rt: &LauncherRuntime) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !rt.inner.engine.waiting_for_user() {
            assert!(std::time::Instant::now() < deadline, "wait never engaged");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// A live entry sharing the wait's resume chord: a dialog
    /// suspend/resume mid-wait re-arms the wait chord first, so
    /// the entry's re-arm loses the duplicate registration. The
    /// entry must stay parked only while the wait owns the
    /// chord and re-arm exactly once when the wait ends, not
    /// stay dead until playback finishes.
    #[test]
    fn dialog_resume_parks_entry_sharing_wait_resume_chord_until_wait_ends() {
        let dir = std::env::temp_dir().join(format!("launcher-dwait-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let player = dir.join("player.mcr");
        std::fs::write(&player, "WAIT FOR USER : 89 : 0 : 0 : 0\nDELAY : 3000\n").unwrap();
        let claimant = dir.join("claimant.mcr");
        std::fs::write(&claimant, "DELAY : 300\n").unwrap();
        let (rt, host) = runtime_with_launcher_host(vec![
            entry(0x58, 0, &player.to_string_lossy(), true),
            entry(89, 0, &claimant.to_string_lossy(), true),
        ]);
        rt.register_all();
        assert!(rt.replay_index(0));
        wait_for_waiting(&rt);

        rt.suspend_hotkeys_for_dialog();
        assert!(
            !host.press_registered_hotkey_chord(89, HotkeyModifiers(0)),
            "wait chord still armed while a dialog captures a chord"
        );
        rt.resume_hotkeys_after_dialog();
        // The wait owns the chord again: pressing it ends the
        // wait, it does not replay the claimant entry.
        assert!(host.press_registered_hotkey_chord(89, HotkeyModifiers(0)));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !rt.entries()[1].registered {
            assert!(
                std::time::Instant::now() < deadline,
                "entry sharing the wait resume chord stayed unregistered after the wait ended"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(
            rt.is_playing(),
            "claimant replayed instead of the wait resuming"
        );
        rt.play_stop();
        wait_until_stopped(&rt);
        assert!(host.press_registered_hotkey_chord(89, HotkeyModifiers(0)));
        assert!(rt.is_playing());
        wait_until_stopped(&rt);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn wait_for_ghost_armed(rt: &LauncherRuntime, ghost_row: usize) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let armed = rt
                .inner
                .ghosts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .find(|g| g.ghost_row == Some(ghost_row))
                .is_some_and(|g| g.armed.is_some() && !g.wait_suspended && !g.dialog_suspended);
            if armed {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "ghost sharing the wait resume chord stayed unregistered"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// A ghost sharing the wait's resume chord, enabled while
    /// a dialog captures chords: the dialog resume re-arms
    /// the wait chord first, so the ghost parks behind the
    /// wait and re-arms when it ends. Disabling it while
    /// parked drops the claim. An already-armed ghost yields
    /// the chord when a later wait claims it, so that wait
    /// is not skipped, and re-arms at its tail.
    #[test]
    fn dialog_resume_parks_ghost_sharing_wait_resume_chord_until_wait_ends() {
        let dir = std::env::temp_dir().join(format!("launcher-dwaitg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let player = dir.join("player.mcr");
        std::fs::write(&player, "WAIT FOR USER : 89 : 0 : 0 : 0\nDELAY : 3000\n").unwrap();
        let claimant = dir.join("claimant.mcr");
        std::fs::write(&claimant, "DELAY : 300\n").unwrap();
        let (rt, host) = runtime_with_launcher_host(vec![
            entry(0x58, 0, &player.to_string_lossy(), true),
            entry(89, 0, &claimant.to_string_lossy(), false),
        ]);
        rt.register_all();
        assert!(rt.remove_entry_remap(1, Some(GHOST_ROW_ID_BASE)).is_some());
        assert!(rt.replay_index(0));
        wait_for_waiting(&rt);

        rt.suspend_hotkeys_for_dialog();
        assert!(rt.set_ghost_enabled(GHOST_ROW_ID_BASE, true));
        assert!(!host.press_registered_hotkey_chord(89, HotkeyModifiers(0)));
        rt.resume_hotkeys_after_dialog();
        // Parked behind the wait: disabling now drops the
        // claim, so the wait tail must not resurrect it.
        assert!(rt.set_ghost_enabled(GHOST_ROW_ID_BASE, false));
        assert!(host.press_registered_hotkey_chord(89, HotkeyModifiers(0)));
        std::thread::sleep(std::time::Duration::from_millis(400));
        assert!(
            !host.press_registered_hotkey_chord(89, HotkeyModifiers(0)),
            "ghost disabled while parked re-armed at the wait tail"
        );
        // Re-enable during the run's delay: arms at once.
        assert!(rt.set_ghost_enabled(GHOST_ROW_ID_BASE, true));
        wait_for_ghost_armed(&rt, GHOST_ROW_ID_BASE);
        rt.play_stop();
        wait_until_stopped(&rt);

        // Armed ghost vs a fresh wait on the same chord: the
        // ghost yields, the wait engages and resumes on the
        // chord, and the ghost re-arms at the tail.
        assert!(rt.replay_index(0));
        wait_for_waiting(&rt);
        assert!(host.press_registered_hotkey_chord(89, HotkeyModifiers(0)));
        wait_for_ghost_armed(&rt, GHOST_ROW_ID_BASE);
        assert!(
            rt.is_playing(),
            "ghost replayed instead of the wait resuming"
        );
        rt.play_stop();
        wait_until_stopped(&rt);
        assert!(host.press_registered_hotkey_chord(89, HotkeyModifiers(0)));
        assert!(rt.is_playing());
        wait_until_stopped(&rt);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Claimant mutations while a dialog suspends chords
    /// mid-wait: disabling drops the parked claim, editing
    /// moves it to the new chord, and deleting with a
    /// surviving row hands the parked claim to the ghost.
    #[test]
    fn claimant_mutations_during_dialog_suspend_mid_wait() {
        // Disabled during the suspend: no restore.
        let dir = std::env::temp_dir().join(format!("launcher-dwaitm-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let player = dir.join("player.mcr");
        std::fs::write(&player, "WAIT FOR USER : 89 : 0 : 0 : 0\nDELAY : 3000\n").unwrap();
        let claimant = dir.join("claimant.mcr");
        std::fs::write(&claimant, "DELAY : 300\n").unwrap();
        let make = || {
            let (rt, host) = runtime_with_launcher_host(vec![
                entry(0x58, 0, &player.to_string_lossy(), true),
                entry(89, 0, &claimant.to_string_lossy(), true),
            ]);
            rt.register_all();
            assert!(rt.replay_index(0));
            wait_for_waiting(&rt);
            rt.suspend_hotkeys_for_dialog();
            (rt, host)
        };

        let (rt, host) = make();
        assert!(rt.set_enabled(1, false));
        rt.resume_hotkeys_after_dialog();
        assert!(host.press_registered_hotkey_chord(89, HotkeyModifiers(0)));
        std::thread::sleep(std::time::Duration::from_millis(400));
        assert!(!rt.entries()[1].registered);
        assert!(!host.press_registered_hotkey_chord(89, HotkeyModifiers(0)));
        rt.play_stop();
        wait_until_stopped(&rt);

        // Edited onto a new chord during the suspend: the
        // new chord arms at the resume, the old one stays
        // the wait's until it ends and does not re-arm.
        let (rt, host) = make();
        rt.update_entry(1, entry(90, 0, &claimant.to_string_lossy(), true));
        rt.resume_hotkeys_after_dialog();
        assert!(rt.entries()[1].registered, "edited claimant did not arm");
        assert!(host.press_registered_hotkey_chord(89, HotkeyModifiers(0)));
        std::thread::sleep(std::time::Duration::from_millis(400));
        assert!(rt.entries()[1].registered);
        assert!(
            !host.press_registered_hotkey_chord(89, HotkeyModifiers(0)),
            "stale parked claim re-armed the old chord"
        );
        rt.play_stop();
        wait_until_stopped(&rt);
        assert!(host.press_registered_hotkey_chord(90, HotkeyModifiers(0)));
        assert!(rt.is_playing());
        wait_until_stopped(&rt);

        // Deleted during the suspend with a surviving row:
        // the ghost inherits the parked claim.
        let (rt, host) = make();
        assert!(rt.remove_entry_remap(1, Some(GHOST_ROW_ID_BASE)).is_some());
        rt.resume_hotkeys_after_dialog();
        assert!(host.press_registered_hotkey_chord(89, HotkeyModifiers(0)));
        wait_for_ghost_armed(&rt, GHOST_ROW_ID_BASE);
        rt.play_stop();
        wait_until_stopped(&rt);
        assert!(host.press_registered_hotkey_chord(89, HotkeyModifiers(0)));
        assert!(rt.is_playing());
        wait_until_stopped(&rt);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
