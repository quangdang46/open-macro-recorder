// The launcher is a GUI app: build it as a Windows-subsystem binary so
// launching it on Windows does not flash a console window (the specified
// `MacroLauncher` specified is `WinExe`). Ignored on non-Windows
// targets. `not(test)` keeps the test harness on a console so
// `cargo test` output still works on Windows. APP-6.
#![cfg_attr(not(test), windows_subsystem = "windows")]

//! `openrecorder-launcher` — the Hotkey Macro Launcher executable, implementation of
//! the reference design the specification + the specification.
//!
//! Startup flow (mirrors the specified order):
//!
//! 1. Single-instance mutex (`{41758B52-...}` -> `InstanceKind::Launcher`
//!    lock file). A second instance forwards `ShowMe` and exits 0 when
//!    delivered, failure when it never reaches the running instance —
//!    the `WM_SHOWME2` broadcast equivalent. Only the autostart self-heal
//!    runs before it, so a forwarding launch still repoints a stale
//!    logon entry at this exe.
//! 2. `LauncherRuntime::new()` — `LauncherStore::load()`
//!    (`launcher.json`) + platform backend + playback host, exactly like
//!    `Program.Main`'s `Settings.Load()` + `PlatformHost.Register()`,
//!    after the forward decision so a second instance never loads (or,
//!    on Windows, registry-imports and writes back) the stores.
//! 3. `register_all()` — `MainForm_Load`'s `RegisterAllHotkeys`.
//! 4. Tray icon (`NotifyIcon` port, `tray.rs`) + `LauncherWindow` Slint
//!    shell. `StartLauncherMinimized && arg[0] != "nominimize"` starts
//!    hidden with only the tray icon visible (`MainForm_Load`/`Shown`).
//! 5. Event loop. Window close -> `SaveHotkeysToRegistry` + exit
//!    (`MainForm_FormClosing` does NOT cancel the close — verified: the
//!    C# X button quits the app, only "Minimize to tray" hides).
//!
//! Threading: tray-icon events are polled on the UI thread via a
//! `slint::Timer` tick; `LauncherRuntime` show/exit handlers (fired by
//! the instance-server thread or tray thread) marshal through an
//! `mpsc` channel drained by the same tick.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::mpsc::channel;
use std::time::Duration;

use openrecorder_engine::single_instance::AcquireError;
use openrecorder_ui::launcher::{
    fold_launcher_text, main_hotkey_conflict, next_sort, HotkeyEntry,
    RECORD_CHORD_CONFLICT_MESSAGE, STEP_CHORD_CONFLICT_MESSAGE,
};
use openrecorder_ui::launcher_dialogs::{
    self, commit_edit, commit_settings, settings_draft_from_form, LauncherSettingsCommitError,
};
use openrecorder_ui::launcher_runtime::{LauncherRuntime, GHOST_ROW_ID_BASE};
use openrecorder_ui::strips::{self, PlaybackStripState};
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
use openrecorder_ui::tray::TrayEvent;
use openrecorder_ui::{
    bounded_display_line, bounded_error_line, LauncherEditHotkeyForm, LauncherRow,
    LauncherSettingsForm, LauncherWindow,
};
use slint::{ComponentHandle, ModelRc, VecModel};

/// Shell tick — drains tray events, runtime show/exit requests and
/// playing-state changes (same cadence as `main.rs`'s `SHELL_TICK`).
const TICK: Duration = Duration::from_millis(50);
/// Body of the exit-anyway prompt after a failed hotkey save. The
/// error is one bounded escaped line (see [`bounded_error_line`]),
/// so the prompt keeps exactly its own three lines however the
/// path inside the error is spelled.
fn save_hotkeys_confirm_text(e: &std::io::Error) -> String {
    format!(
        "Could not save hotkeys: {}\n\n\
         Your hotkey changes will be lost if you exit now. \
         Exit anyway?",
        bounded_error_line(e)
    )
}

/// Body of the Settings save-failure box; same bounded-error rule
/// as [`save_hotkeys_confirm_text`].
fn save_settings_error_text(e: &std::io::Error) -> String {
    format!(
        "Could not save settings: {}\n\n\
         Fix the problem and press OK to try again, \
         or Cancel to discard.",
        bounded_error_line(e)
    )
}

/// Commands marshalled onto the UI thread from `LauncherRuntime`'s
/// show/exit handlers (which may fire on the instance-server thread).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LauncherCmd {
    ShowWindow,
    Exit,
}

/// The platform tray slot contents. `LauncherTray` only exists on
/// Windows/macOS/Linux (see `tray.rs`); elsewhere the slot is a
/// unit type so the same code compiles everywhere.
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
type PlatformTray = Option<openrecorder_ui::tray::LauncherTray>;
#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
type PlatformTray = Option<()>;

/// Shared tray handle (`Rc` because `TrayIcon` is `!Send` and every
/// consumer runs on the UI thread).
type TraySlot = Rc<RefCell<PlatformTray>>;

/// UI-side state that isn't the Slint component itself: the runtime,
/// the view permutation (sort), multi-selection and change detection.
/// All UI-thread only (`Rc<RefCell>`), like `main.rs`'s `AppState`.
struct LauncherState {
    runtime: LauncherRuntime,
    /// `view_order[row]` = row id shown at that row: a store entry index
    /// for live rows, or `GHOST_ROW_ID_BASE + slot` into `ghosts` for
    /// ghost rows (see `hidden`/`apply_delete_remap`). Identity until
    /// the first `sort-requested` (`ListViewSorter.Order` starts
    /// `None`).
    view_order: Vec<usize>,
    /// Snapshots of `MacroHotkey`s whose ListViewItem survived
    /// `btnDelete_Click` while their collection entry was removed — the
    /// sorted-delete ghost rows. C# keeps the orphaned item visible with
    /// its stale text and replayable via its `Tag` until process
    /// restart; the snapshot plays the `Tag`'s role (display text,
    /// hotkey, macro path). Session-only like C# — never persisted.
    ghosts: Vec<HotkeyEntry>,
    /// Sorted state for `sorted_row_order`.
    sort_col: i32,
    sort_asc: bool,
    /// Selected ENTRY indices (not row indices — survives re-sort).
    selection: BTreeSet<usize>,
    /// Shift-range anchor (entry id), the `ListView` selection mark:
    /// where a Shift+click/Shift+arrow range starts. Kept apart
    /// from `focus` — conflating the two made Shift+arrow
    /// re-derive its step from the anchor, so the range never
    /// extended past one row and Ctrl+arrow dragged the anchor.
    anchor: Option<usize>,
    /// Focused row id, the `ListView` `FocusedItem`: where
    /// arrows/Space/type-ahead start and the end a Shift+arrow
    /// extends or shrinks. Moves with every click, Ctrl+arrow
    /// (focus-only), Shift+arrow and type-ahead jump; the anchor
    /// only moves on plain/Ctrl click, plain arrow, marquee,
    /// right-click and add/drop.
    focus: Option<usize>,
    /// Selection/anchor snapshot taken on empty-area mouse-down for a
    /// possible marquee (selection-rectangle) drag: Ctrl-marquee
    /// unions against it and Escape restores it. Taken BEFORE the
    /// plain-click sentinel (`selection-changed(-1)`) clears it.
    marquee_snapshot: Option<(BTreeSet<usize>, Option<usize>, Option<usize>)>,
    /// Store indices whose `MacroHotkey` survived `btnDelete_Click` but
    /// whose `ListViewItem` was removed — the sorted-delete orphan.
    /// `HotkeyCollection.RemoveAt(val.Index)` removes the store entry
    /// at the VIEW position while `Items.Remove(val)` removes the row;
    /// under an active sort those differ, so the entry at the row's
    /// index stays in the collection (still holding OS registration)
    /// with NO ListViewItem — invisible until process restart. These
    /// indices are skipped by `refresh_rows` appends and re-sorts so
    /// the orphan stays hidden for the session, like C#.
    hidden: BTreeSet<usize>,
    /// Last seen `(entries.len(), playing_index)` for tick diffing.
    last_signature: (usize, Option<usize>),
    /// `PlaybackStripState` last pushed to the strip (`PlaybackForm`
    /// fields — updated from engine events each tick).
    playback_state: PlaybackStripState,
    /// Whether the strip window is currently shown.
    playback_strip_shown: bool,
    /// `playback_run_id` the strip last fired `NotifyStarted` for — C#
    /// `Replay()` builds a NEW `PlaybackForm` (designer defaults:
    /// lblPlayCount="-", tbtnPlayPause="Pause") while the Play-again
    /// `StartPlayback` runs on the SAME form and keeps the stale text,
    /// so the reset must key on the run id, not the `playing` edge.
    playback_notified_run: u64,
    /// `ShowDialog` modality: while an edit/settings dialog is up the
    /// owner window cannot be clicked — no New/Delete/Play/Edit/sort/
    /// checkbox/selection until it closes.
    dialog_open: bool,
    /// An exit save/confirm prompt is on screen. Distinct from
    /// `dialog_open`: tray Exit must still run while an edit/settings
    /// dialog is modal, but a second exit arriving during the first
    /// exit's own prompt (the tick can fire inside the prompt's nested
    /// modal loop) must not stack a second save/confirm.
    exit_prompt_open: bool,
    /// Deferred tray/ShowMe restore (`Some(pulse_topmost)`): a show
    /// that landed while a modal was up AND the window was hidden
    /// to the tray. Applying it then would clear `hidden` and hide
    /// the tray icon without showing the window (the activating
    /// parts are gated on the modal), stranding the launcher with
    /// neither window nor tray icon once the modal closes — e.g.
    /// tray Show during the exit save/confirm prompt, then "No".
    /// The tick applies it on the first modal-free tick; a direct
    /// show or a minimise supersedes it.
    pending_show: Option<bool>,
    /// ListView incremental-search buffer + last keystroke time.
    /// Cleared by the 1s timeout in `type_ahead` and by any
    /// intervening user action (click, arrow/Space keys, sort,
    /// checkbox, delete, dialog, file drop) via `reset_type_ahead`
    /// — typing "ab", clicking another row, then typing "c" must
    /// search "c" from the clicked row, not "abc". Play and
    /// minimise/restore deliberately keep the buffer: neither
    /// moves the selection nor changes the rows, so the search
    /// anchor is unchanged (there is no move/undo/paste/Find in
    /// the launcher list).
    type_buf: String,
    type_at: std::time::Instant,
}

impl LauncherState {
    fn new(runtime: LauncherRuntime) -> Self {
        let len = runtime.entries_len();
        let playing = runtime.playing_index();
        Self {
            runtime,
            view_order: (0..len).collect(),
            sort_col: -1,
            sort_asc: true,
            dialog_open: false,
            exit_prompt_open: false,
            pending_show: None,
            selection: BTreeSet::new(),
            anchor: None,
            focus: None,
            marquee_snapshot: None,
            hidden: BTreeSet::new(),
            ghosts: Vec::new(),
            last_signature: (len, playing),
            playback_state: PlaybackStripState {
                visible: false,
                ..PlaybackStripState::default()
            },
            playback_strip_shown: false,
            playback_notified_run: 0,
            type_buf: String::new(),
            type_at: std::time::Instant::now() - std::time::Duration::from_secs(60),
        }
    }

    /// Drop the incremental-search buffer after an intervening
    /// user action (see the `type_buf` field doc). The next typed
    /// char starts a fresh search from wherever the action left
    /// the focus. NOT called from `type_ahead`'s own selection
    /// move — that is the search itself, not an intervention.
    fn reset_type_ahead(&mut self) {
        self.type_buf.clear();
    }

    /// Latch a tray/ShowMe restore that cannot run yet (see
    /// `pending_show`): only a modal over a tray-hidden window
    /// defers — a modal over a shown window keeps the immediate
    /// property-set behaviour, and with no modal the show runs
    /// now. Returns whether the show was deferred.
    fn defer_show_if_modal(&mut self, dialog_open: bool, hidden: bool, pulse: bool) -> bool {
        if dialog_open && hidden {
            self.pending_show = Some(pulse);
            true
        } else {
            false
        }
    }

    /// Take the deferred restore once no modal is up; while one is,
    /// it stays latched (not consumed) for a later tick.
    fn take_pending_show(&mut self, dialog_open: bool) -> Option<bool> {
        if dialog_open {
            None
        } else {
            self.pending_show.take()
        }
    }

    /// Recompute `view_order` from the current sort state and rebuild
    /// the `rows` model (`AddHotkeyToListView` + `ListView.Sort`).
    fn refresh_rows(&mut self, window: &LauncherWindow) {
        let entries = self.runtime.entries();
        // `ListView.Sort()` runs ONLY inside `ColumnClick` — the view
        // order is sticky afterwards: `Items.Add` appends at the end
        // even under an active sort and edits update rows in place.
        // `view_order` therefore persists; shrink remaps happen at the
        // delete site and unseen store indices append here — EXCEPT
        // `hidden` orphans, which have a store entry but no ListViewItem
        // (C# leaves them invisible until restart). Ghost rows
        // (`GHOST_ROW_ID_BASE` ids) are real ListViewItems in C# and
        // stay put.
        let n = entries.len();
        self.view_order.retain(|&i| i < n || i >= GHOST_ROW_ID_BASE);
        self.hidden.retain(|&i| i < n);
        for i in 0..n {
            if !self.view_order.contains(&i) && !self.hidden.contains(&i) {
                self.view_order.push(i);
            }
        }
        let playing = self.runtime.playing_index();
        let ghosts = &self.ghosts;
        let rows: Vec<LauncherRow> = self
            .view_order
            .iter()
            .map(|&id| {
                // Live rows index the store; ghost rows index `ghosts`.
                // Every retained id resolves — `unwrap_or_default` only
                // guards a corrupt view_order.
                let e = row_entry(&entries, ghosts, id).cloned().unwrap_or_default();
                LauncherRow {
                    hotkey: e.hotkey_display().into(),
                    macro_path: e.path_label().into(),
                    enabled: e.enabled,
                    selected: self.selection.contains(&id),
                    playing: playing == Some(id),
                }
            })
            .collect();
        // Feed the launcher's polite live region (see
        // launcher_window.slint): name the hotkey that started
        // playing, clear silently when idle. Ghost replays keep
        // playing_index at -1, so they announce nothing here.
        let announcement = playing
            .and_then(|id| entries.get(id))
            .map(|e| format!("{}, playing", e.hotkey_display()))
            .unwrap_or_default();
        window.set_playing_announcement(announcement.into());
        // FocusedItem VIEW row for the dotted focus rectangle: the
        // `focus` entry id mapped through the (possibly sorted)
        // view; a focus id with no row left paints no rect.
        let focused = self
            .focus
            .and_then(|id| self.view_order.iter().position(|&e| e == id))
            .map(|pos| pos as i32)
            .unwrap_or(-1);
        window.set_focused_index(focused);
        window.set_rows(ModelRc::new(VecModel::from(rows)));
        self.last_signature = (entries.len(), playing);
    }

    /// Whether the tick should rebuild rows (entry count or playing row
    /// changed since the last refresh). `entries_len()` avoids the
    /// per-tick deep clone `entries()` would do just for a count.
    fn needs_refresh(&self) -> bool {
        (self.runtime.entries_len(), self.runtime.playing_index()) != self.last_signature
    }
}

/// Push the high-contrast client palette into a playback/record
/// strip window (same `high-contrast`/`hc-*` properties the menu
/// and dialog components take).
macro_rules! apply_strip_hc {
    ($strip:expr, $theme:expr) => {{
        let strip = $strip;
        let theme = $theme;
        strip.set_high_contrast(theme.high_contrast.is_some());
        if let Some(colors) = theme.high_contrast {
            let client = colors.client;
            strip.set_hc_face(strips::caption_slint_color(client.face));
            strip.set_hc_face_text(strips::caption_slint_color(client.face_text));
            strip.set_hc_window(strips::caption_slint_color(client.window));
            strip.set_hc_window_text(strips::caption_slint_color(client.window_text));
            strip.set_hc_highlight(strips::caption_slint_color(client.highlight));
            strip.set_hc_highlight_text(
            strips::caption_slint_color(client.highlight_text),
        );
            strip.set_hc_gray_text(strips::caption_slint_color(client.gray_text));
            strip.set_hc_border(strips::caption_slint_color(client.border));
        }
    }};
}

/// Exit code for a second launcher instance: success only when its
/// ShowMe forward was delivered. A failed forward brought nothing
/// to front, and the stderr line is invisible from a GUI launch,
/// so exiting 0 would report success for a launch that visibly
/// did nothing (same contract as the recorder).
fn forward_exit_code(delivered: bool) -> ExitCode {
    if delivered {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn main() -> ExitCode {
    // Linux clipboard-serve helper subprocess — see the recorder's
    // `main` and `register_clipboard_helper`.
    if let Some(code) = openrecorder_engine::backends::run_clipboard_helper_if_requested() {
        return ExitCode::from(code as u8);
    }
    openrecorder_engine::backends::register_clipboard_helper();
    // Linux fallback-prompt helper subprocess — see the recorder's
    // `main` and `openrecorder_ui::fallback_prompt`.
    if let Some(code) = openrecorder_ui::fallback_prompt::run_helper_if_requested() {
        return ExitCode::from(code as u8);
    }
    // Same `Program.Main` catch-all as the recorder, covering the whole
    // body: prologue panics (runtime init, instance lock, window/tray
    // construction) get ExceptionForm treatment too, not just
    // `run_event_loop` panics.
    openrecorder_ui::dialog_shell::install_panic_hook();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(main_inner));
    match result {
        Ok(code) => code,
        Err(payload) => {
            let text = openrecorder_ui::dialog_shell::panic_text(&payload);
            openrecorder_engine::err_line!("{text}");
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                openrecorder_ui::dialog_shell::show_exception_dialog(&text);
            }));
            ExitCode::SUCCESS
        }
    }
}

fn main_inner() -> ExitCode {
    // `--help`/`--version` first arg: print and exit instead of
    // launching the GUI (headless that panicked and exited 0).
    let first_arg = std::env::args_os().nth(1);
    match openrecorder_app::cli::info_flag(first_arg.as_deref()) {
        Some(openrecorder_app::cli::InfoFlag::Help) => {
            openrecorder_engine::out_line!(
                "usage: openrecorder-launcher [nominimize]\n       \
                 openrecorder-launcher --help | --version\n\n\
                 nominimize  start with the launcher window visible \
                 even when StartLauncherMinimized is set"
            );
            return ExitCode::SUCCESS;
        }
        Some(openrecorder_app::cli::InfoFlag::Version) => {
            openrecorder_engine::out_line!(
                "{}",
                openrecorder_app::cli::version_line("openrecorder-launcher")
            );
            return ExitCode::SUCCESS;
        }
        None => {}
    }

    // Unknown arguments are a usage error, not a launch with the
    // argument silently dropped: a typo'd `nominimize` otherwise
    // starts minimised (or forwards ShowMe and exits 0) with no sign
    // anything was wrong. Checked before the autostart self-heal and
    // the single-instance forward so a bad invocation has no side
    // effects. Only `nominimize` is meaningful (first real arg).
    // The launcher takes no path argument (`nominimize` only), so
    // lossy argv is safe here: a non-UTF-8 argument can never
    // decode into a known flag and lands in the usage error below.
    let args: Vec<String> = openrecorder_app::cli::env_args_lossy().skip(1).collect();
    if let Some(arg) = openrecorder_ui::launcher::unknown_launcher_arg(&args) {
        if arg.is_empty() {
            openrecorder_engine::err_line!("openrecorder-launcher: empty argument");
        } else {
            // Diagnostic only, but still one bounded escaped line:
            // a crafted argument must not forge extra log lines or
            // smuggle terminal escapes/bidi controls into stderr.
            // An ordinary argument renders exactly as before.
            // A near-miss spelling (`nominimze`, `--nominimize`,
            // `NoMinimize`) names the likely option, and a known
            // flag handed an `=value` it does not take
            // (`nominimize=1`, `--help=x`) says so instead of
            // posing as an unknown argument — the same hints the
            // compile/runner usage errors give. The hint carries
            // a known name only, never any part of the typed
            // argument.
            let rendered = bounded_display_line(arg);
            let known = ["nominimize", "-h", "--help", "-V", "--version"];
            match openrecorder_app::cli::unknown_arg_hint(arg, &known, &known) {
                Some(openrecorder_app::cli::UnknownArgHint::DoesNotTakeValue(name)) => {
                    openrecorder_engine::err_line!(
                        "openrecorder-launcher: `{name}` does not take a value"
                    );
                }
                Some(openrecorder_app::cli::UnknownArgHint::DidYouMean(name)) => {
                    openrecorder_engine::err_line!(
                        "openrecorder-launcher: unknown argument `{rendered}` (did you mean `{name}`?)"
                    );
                }
                None => {
                    openrecorder_engine::err_line!(
                        "openrecorder-launcher: unknown argument `{rendered}`"
                    );
                }
            }
        }
        openrecorder_engine::err_line!("usage: openrecorder-launcher [nominimize]");
        return ExitCode::FAILURE;
    }

    // Self-heal a stale autostart entry (binary moved since the
    // user enabled AutoStart) before the instance check, so even a
    // launch that forwards ShowMe to a still-running old copy
    // repoints logon autostart at this exe. No-op unless autostart
    // is on, not disabled outside the app, and its target is gone
    // (see `heal_stale_auto_start_registration`).
    launcher_dialogs::heal_stale_auto_start_registration();

    // The rest of the GUI setup (chrome-theme probe, font
    // registration, settings/store loads) deliberately runs AFTER
    // the single-instance check below: a second instance only
    // forwards ShowMe to the running one and exits, and none of
    // that setup is needed to forward. Running it here would make
    // every forwarded launch walk the system font trees and
    // initialise the Slint platform backend (panicking with no
    // display, before the forward could happen), spawn the Linux
    // portal watcher thread, sweep the config dir, and — on
    // Windows, when a JSON store is missing or unusable — import
    // the legacy registry values and write the store back under
    // the running instance. The instance lock itself only needs
    // the config dir path.

    // Named mutex -> SingleInstanceGuard; second instance broadcasts
    // ShowMe (WM_SHOWME2) and exits 0 when delivered, failure when
    // the forward never reaches the running instance.
    let guard = match LauncherRuntime::try_acquire_instance() {
        Ok(guard) => Some(guard),
        Err(AcquireError::AlreadyRunning) => match LauncherRuntime::forward_show_me() {
            Ok(()) => return forward_exit_code(true),
            Err(e) => {
                openrecorder_engine::err_line!(
                    "openrecorder-launcher: cannot reach the running instance: {}",
                    bounded_error_line(&e)
                );
                return forward_exit_code(false);
            }
        },
        Err(AcquireError::Io(e)) => {
            // Same degraded-mode choice as the recorder's main.rs: an
            // FS-level lock failure must not silently duplicate a
            // running launcher — try forwarding first, run unguarded
            // only when no instance server answers.
            openrecorder_engine::err_line!(
                "openrecorder-launcher: instance lock unavailable ({}); trying forward",
                bounded_error_line(&e)
            );
            if LauncherRuntime::forward_show_me().is_ok() {
                return ExitCode::SUCCESS;
            }
            None
        }
    };
    // Held for the process lifetime — dropping releases the lock.
    let _guard = guard;

    // The launcher can stay open for days and never runs the
    // recorder's startup schedule heal: retry expired one-time
    // schedule removal in-process so a leftover OS registration
    // cannot fire late just because only the launcher is running.
    // Heal-only (never registers or runs a macro); no-ops when
    // the sibling recorder binary is absent.
    openrecorder_app::scheduler::ScheduledMacros::start_onetime_heal_retry();

    // GUI setup for the instance that will run the UI, deferred
    // past the forward decision above but still before any window
    // exists.
    // Snapshot the OS dark-mode flag before any appearance override —
    // caption chrome follows the system appearance.
    openrecorder_ui::strips::init_chrome_dark();

    // Same font registration as the recorder: dialogs request
    // "Microsoft Sans Serif", which macOS/Linux lack — without a
    // metric-compatible substitute the fixed-layout captions clip
    // under the wider default fallback face.
    openrecorder_ui::fonts::register_startup_fonts();

    // Whole-window accessibility scale, shared with the recorder:
    // export before the first window is created (see `ui_scale`).
    openrecorder_ui::ui_scale::apply_ui_scale(&openrecorder_engine::load_settings());

    let runtime = LauncherRuntime::new();

    run_launcher(runtime, args)
}

/// Panic boundary for Slint callback/timer bodies: a panic unwinding
/// through the i-slint trampoline would abort the process, so every
/// `on_*`/tick body runs inside [`guard_ui_action`] /
/// [`guard_ui_callback`] and surfaces the payload via the ExceptionForm
/// (same contract as the recorder's `main.rs` helpers). `None` lets
/// value-returning callbacks fall back to a caller-chosen default.
fn guard_ui_callback<T>(f: impl FnOnce() -> T) -> Option<T> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(v) => Some(v),
        Err(e) => {
            // The ExceptionForm path is itself panic-capable — a second
            // fault must not unwind through the trampoline either.
            let text = openrecorder_ui::dialog_shell::panic_text(&*e);
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                openrecorder_ui::dialog_shell::show_exception_dialog_in_loop(&text);
            }));
            None
        }
    }
}

/// Unit-returning variant — keeps the `Option` out of callback tails.
fn guard_ui_action(f: impl FnOnce()) {
    let _ = guard_ui_callback(f);
}

/// Exit gate for `SaveHotkeysToRegistry` on the close/exit paths.
/// Hotkey add/edit/delete/toggle only persist on exit, so a failed
/// save (read-only config dir, full disk) used to quit anyway after
/// an `eprintln!` nobody sees in the GUI — every change from the
/// session silently lost. Exit now proceeds only when the save
/// succeeded or `confirm` (the "exit anyway?" prompt) says yes;
/// staying lets the user fix the cause and close again to retry,
/// same surfacing policy as the Settings dialog's save error (U6).
fn should_exit_after_save(
    save: std::io::Result<()>,
    confirm: impl FnOnce(&std::io::Error) -> bool,
) -> bool {
    match save {
        Ok(()) => true,
        Err(e) => {
            openrecorder_engine::err_line!(
                "openrecorder-launcher: cannot save hotkeys: {}",
                bounded_error_line(&e)
            );
            confirm(&e)
        }
    }
}

/// Run the exit save/confirm with the owner latched modal:
/// `dialog_open` so the prompt's nested modal loop can't stack a
/// second owner action, `exit_prompt_open` so a second tray/forwarded
/// Exit arriving during the prompt is recognised as a re-entry (tray
/// Exit itself is not blocked by a modal edit/settings dialog).
/// Both flags are restored to their prior values afterwards — a
/// pre-existing modal dialog stays modal. The restore also runs when
/// the save/prompt panics (the native prompt's modal loop is
/// panic-capable, same as `delete_selected`'s confirm): a latched
/// `dialog_open` left behind would veto the OS close and deaden
/// every owner handler, leaving tray Exit as the only way out.
fn with_exit_prompt_latched<T>(state: &Rc<RefCell<LauncherState>>, f: impl FnOnce() -> T) -> T {
    let was_dialog_open = state.borrow().dialog_open;
    {
        let mut st = state.borrow_mut();
        st.dialog_open = true;
        st.exit_prompt_open = true;
    }
    let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
    {
        let mut st = state.borrow_mut();
        st.dialog_open = was_dialog_open;
        st.exit_prompt_open = false;
    }
    match out {
        Ok(v) => v,
        Err(payload) => std::panic::resume_unwind(payload),
    }
}

/// What the "Minimize to tray" toolbar button does, by shell state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MinimizeToTrayAction {
    /// A modal dialog disables the owner — it cannot be minimised
    /// in any form while the dialog is up.
    Ignore,
    /// A tray icon exists to restore from: hide the window and show
    /// the icon (`MainForm_Resize`).
    HideToTray,
    /// No tray icon to restore from (no tray backend, or tray
    /// creation failed, e.g. no StatusNotifier host on Linux):
    /// hiding would strand the window,
    /// so minimize normally — taskbar/Dock restore still works and
    /// the button is not silently dead.
    Minimize,
}

fn minimize_to_tray_action(dialog_open: bool, have_tray: bool) -> MinimizeToTrayAction {
    if dialog_open {
        MinimizeToTrayAction::Ignore
    } else if have_tray {
        MinimizeToTrayAction::HideToTray
    } else {
        MinimizeToTrayAction::Minimize
    }
}

/// Ticks between tray-creation retries when startup creation
/// failed (100 x 50ms = 5s). Creation failure can be transient —
/// no StatusNotifierWatcher yet on Linux while the shell or its
/// tray extension is still starting, Explorer not up yet on
/// Windows when the launcher autostarts at logon — and the host
/// appearing seconds later must not leave the launcher tray-less
/// (plain-minimise fallback, StartMinimized ignored) for the
/// whole session. A permanently tray-less desktop (stock GNOME
/// without an extension) just retries quietly at this cadence;
/// only the startup failure and the eventual recovery are logged.
const TRAY_CREATION_RETRY_TICKS: u32 = 100;

/// Whether the tick should attempt tray creation again: while no
/// tray exists, or while the existing tray's service is gone (the
/// Linux StatusNotifier service thread ended — that tray can
/// never show an icon again, so keeping it in the slot would
/// degrade minimise-to-tray to a plain minimise for the whole
/// session despite this retry loop), and only once per
/// [`TRAY_CREATION_RETRY_TICKS`] ticks since the last attempt.
/// A merely unavailable tray (watcher offline, transient icon
/// show failure) is NOT recreated: it recovers in place.
fn tray_creation_retry_due(
    have_tray: bool,
    service_gone: bool,
    ticks_since_attempt: u32,
) -> bool {
    (!have_tray || service_gone) && ticks_since_attempt >= TRAY_CREATION_RETRY_TICKS
}

/// The `confirm` prompt for [`should_exit_after_save`] — Yes exits
/// and loses the unsaved hotkey changes, No stays in the launcher.
fn confirm_exit_despite_save_failure(e: &std::io::Error) -> bool {
    openrecorder_ui::dialog_shell::native_message_box(
        "Error",
        &save_hotkeys_confirm_text(e),
        openrecorder_ui::dialog_shell::NativeMessageIcon::Error,
        openrecorder_ui::dialog_shell::NativeMessageButtons::YesNo,
    ) == openrecorder_ui::dialog_shell::NativeMessageResult::Yes
}

/// Surface a launcher dialog that could not be created/shown —
/// previously these clicks only `eprintln!`'d (invisible in the GUI)
/// and appeared to do nothing.
fn report_dialog_failure(what: &str, e: &slint::PlatformError) {
    openrecorder_engine::err_line!(
        "openrecorder-launcher: cannot {what}: {}",
        bounded_error_line(e)
    );
    openrecorder_ui::dialog_shell::native_message_box(
        "Error",
        &format!("Could not {what}: {}", bounded_error_line(e)),
        openrecorder_ui::dialog_shell::NativeMessageIcon::Error,
        openrecorder_ui::dialog_shell::NativeMessageButtons::Ok,
    );
}

fn run_launcher(runtime: LauncherRuntime, args: Vec<String>) -> ExitCode {
    // `StartMinimized && arg[1] != "nominimize"` — computed before the
    // tray icon exists so `NotifyIcon.Visible` starts hidden instead of
    // flashing visible until the post-window `set_visible` below.
    let minimized = runtime.starts_minimized(&args);

    // Bare binaries get the generic executable icon in the Dock /
    // Cmd-Tab — the specified launcher shows its own `MainForm.ico`.
    #[cfg(target_os = "macos")]
    set_dock_icon();

    // Dock-click restore while hidden to the tray: winit's delegate
    // does not implement `applicationShouldHandleReopen:`, so install
    // ours on its class (see `dock_reopen`). The delegate class only
    // exists once the event loop is created, so this early call may
    // be a no-op — the tick retries until it lands.
    #[cfg(target_os = "macos")]
    let _ = openrecorder_ui::dock_reopen::install_dock_reopen_handler();

    // macOS TCC prompts — the launcher needs the same grants as the
    // recorder (global hotkeys + playback injection are CGEventTap work).
    #[cfg(target_os = "macos")]
    {
        use openrecorder_engine::backends::macos::permissions;
        permissions::request_accessibility();
        permissions::request_input_monitoring();
        permissions::request_screen_recording();
    }

    // `InstanceServer` — the WM_SHOWME2 receiver; routes to
    // `request_show`, which our handler marshals onto the UI thread.
    let _server = match LauncherRuntime::bind_instance_server(&runtime) {
        Ok(s) => Some(s),
        Err(e) => {
            openrecorder_engine::err_line!(
                "openrecorder-launcher: instance server unavailable: {}",
                bounded_error_line(&e)
            );
            None
        }
    };

    // `MainForm_Load`: RegisterAllHotkeys.
    runtime.register_all();

    // `MainForm_Resize` hides the window on minimise — and tray-mode
    // means *every* Slint window can be hidden, which would drop
    // Slint's keepalive count to zero and quit the event loop (same
    // bug class as the recorder's record/play swap). The invisible
    // anchor holds one keepalive for the app's lifetime; real exit
    // still goes through `quit_event_loop`/`on_close_requested`.
    let _anchor = strips::spawn_keepalive_anchor();

    let window = match LauncherWindow::new() {
        Ok(w) => w,
        Err(e) => {
            openrecorder_engine::err_line!(
                "openrecorder-launcher: cannot create launcher window: {}",
                bounded_error_line(&e)
            );
            openrecorder_ui::dialog_shell::show_exception_dialog(&format!(
                "openrecorder-launcher: cannot create launcher window: {}",
                bounded_error_line(&e)
            ));
            return ExitCode::FAILURE;
        }
    };
    openrecorder_ui::apply_chrome_theme!(window, openrecorder_ui::strips::chrome_theme());

    // `.mcr` parse failure inside `Replay` -> `Program.Main` catch ->
    // modal `ExceptionForm` -> process exit. Replay can fire on the
    // hotkey input thread, so marshal the dialog onto the UI loop; its
    // close handler quits the event loop like the recorder path.
    {
        let weak = window.as_weak();
        runtime.set_on_fatal(move |text| {
            if weak.upgrade().is_none() {
                return;
            }
            let _ = slint::invoke_from_event_loop(move || {
                // In-loop variant — the nested `run_event_loop` inside
                // `show_exception_dialog` would panic on the already
                // running loop. The dialog builder is itself
                // panic-capable, so this is the last unguarded
                // event-loop closure — wrap it like every other site.
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    openrecorder_ui::dialog_shell::show_exception_dialog_in_loop(&text);
                }));
            });
        });
    }
    // `FormStartPosition.CenterParent` anchor for the launcher dialogs
    // (EditHotkeyForm/SettingsForm) — same mechanism the recorder uses.
    openrecorder_ui::dialog_shell::set_launcher_dialog_parent(&window);

    // Shared UI state — created BEFORE the window-level handlers below
    // so they can gate on `dialog_open` (`ShowDialog` modality: the
    // owner can't be closed/minimised/exited while a dialog is up).
    // `LauncherRuntime` is cheaply cloneable (shared inner) — the local
    // `runtime` below still wires the show/exit command channel.
    let state = Rc::new(RefCell::new(LauncherState::new(runtime.clone())));

    // Custom the desktop UI caption on the launcher window itself: register
    // its NSWindow for the AppKit monitor (drag/close/edge-resize) and
    // install the monitor — this bin has no recorder main window, so
    // every chrome event takes the registered-dialog path.
    #[cfg(target_os = "macos")]
    {
        strips::install_custom_caption_window(&window);
        openrecorder_ui::chrome_monitor::install_caption_monitor(None);
    }

    // Caption min/max (C# MainForm keeps all three buttons): the
    // monitor only consumes close + drag; min/max reach these Slint
    // callbacks on every platform.
    {
        let weak_cap = window.as_weak();
        let state_cap = Rc::clone(&state);
        window.on_minimize(move || {
            guard_ui_action(|| {
                // `ShowDialog` disables the owner — its caption
                // min/max can't fire while a launcher dialog is modal.
                if state_cap.borrow().dialog_open {
                    return;
                }
                if let Some(w) = weak_cap.upgrade() {
                    w.window().set_minimized(true);
                }
            });
        });
    }
    {
        let weak_cap = window.as_weak();
        let state_cap = Rc::clone(&state);
        window.on_maximize_toggle(move || {
            guard_ui_action(|| {
                if state_cap.borrow().dialog_open {
                    return;
                }
                if let Some(w) = weak_cap.upgrade() {
                    let maximized =
                        strips::toggle_window_maximize(w.window(), w.get_window_maximized());
                    w.set_window_maximized(maximized);
                }
            });
        });
    }

    // ---- tray icon (NotifyIcon port) ---------------------------------------
    // `TrayIcon` is `!Send`: created and polled on this UI thread only.
    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    let tray_inner: PlatformTray = match openrecorder_ui::tray::LauncherTray::new() {
        Ok(t) => {
            // `MainForm_Resize` compatibility applied at construction: the
            // NotifyIcon starts `Visible = minimized` — no visible flash.
            // A failed show is not fatal here: the initial-visibility
            // decision below re-checks it before hiding anything.
            let _ = t.set_visible(minimized);
            Some(t)
        }
        Err(e) => {
            openrecorder_engine::err_line!(
                "openrecorder-launcher: tray icon unavailable: {}",
                bounded_error_line(&e)
            );
            None
        }
    };
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    let tray_inner: PlatformTray = None;
    let tray: TraySlot = Rc::new(RefCell::new(tray_inner));

    // ---- runtime show/exit handlers -> UI thread ---------------------------
    let (cmd_tx, cmd_rx) = channel::<LauncherCmd>();
    runtime.set_show_handler({
        let tx = cmd_tx.clone();
        move || {
            let _ = tx.send(LauncherCmd::ShowWindow);
        }
    });
    runtime.set_exit_handler({
        let tx = cmd_tx.clone();
        move || {
            let _ = tx.send(LauncherCmd::Exit);
        }
    });

    // ---- playback strip (PlaybackForm port) -------------------------------
    // The launcher's `Replay` shows the same borderless top-most strip the
    // recorder uses; engine events are marshalled onto the tick below.
    let playback_strip = match openrecorder_ui::PlaybackStrip::new() {
        Ok(strip) => {
            let s = state.borrow().runtime.engine_settings();
            let (pause_tip, stop_tip) = strips::playback_button_tips(&s);
            strip.set_pause_tip(pause_tip.into());
            strip.set_stop_tip(stop_tip.into());
            {
                let runtime = state.borrow().runtime.clone();
                strip.on_pause_resume(move || guard_ui_action(|| runtime.play_pause_toggle()));
            }
            {
                let runtime = state.borrow().runtime.clone();
                strip.on_stop(move || guard_ui_action(|| runtime.play_stop()));
            }
            {
                let runtime = state.borrow().runtime.clone();
                strip.on_close_strip(move || guard_ui_action(|| runtime.playback_strip_close()));
            }
            {
                // OS close (Alt+F4 / WM close once the strip holds
                // focus): the default hide would strand the live
                // run — or a paused / WAIT FOR USER one — with no
                // stop control, because the tick's shown-latch
                // never re-shows the strip. Closing the strip
                // stops playback instead; keep it up while a
                // start is still in flight.
                let runtime = state.borrow().runtime.clone();
                strip.window().on_close_requested(move || {
                    match guard_ui_callback(|| runtime.playback_strip_close_requested()) {
                        Some(true) => slint::CloseRequestResponse::HideWindow,
                        _ => slint::CloseRequestResponse::KeepWindowShown,
                    }
                });
            }
            strips::install_strip_chrome(&strip);
            apply_strip_hc!(&strip, strips::chrome_theme());
            let _ = strip.hide();
            Some(strip)
        }
        Err(e) => {
            openrecorder_engine::err_line!(
                "openrecorder-launcher: cannot create playback strip: {}",
                bounded_error_line(&e)
            );
            None
        }
    };
    let playback_strip_weak = playback_strip.as_ref().map(|s| s.as_weak());

    // ---- shared actions ------------------------------------------------------
    fn show_window(
        window: &LauncherWindow,
        tray: &TraySlot,
        pulse_topmost: bool,
        dialog_open: bool,
        state: &Rc<RefCell<LauncherState>>,
    ) {
        // Modal over a tray-hidden window (exit prompt serviced by
        // a tick inside its nested modal loop, tray Show clicked
        // meanwhile): defer the whole restore — clearing `hidden`
        // and hiding the tray icon below without the gated `show()`
        // would strand the launcher once the modal closes. The
        // tick applies the latched restore when the modal is gone.
        if state
            .borrow_mut()
            .defer_show_if_modal(dialog_open, window.get_hidden(), pulse_topmost)
        {
            return;
        }
        // A direct show supersedes any latched one.
        state.borrow_mut().pending_show = None;
        // `ShowMe`/`showHotkey..._Click`/`notifyIcon1_DoubleClick`:
        // Show() + WindowState.Normal + NotifyIcon.Visible=false.
        let _ = tray; // unused where no tray backend exists
        window.set_hidden(false);
        // `ShowMe` sets `WindowState = FormWindowState.Normal`
        // unconditionally — clear any minimized state a ShowMe/tray
        // event could land in during the OS-minimize tick gap.
        window.window().set_minimized(false);
        // `Show()` on the ShowDialog-disabled owner is a no-op
        // while a modal launcher dialog is up — but the property sets
        // (`WindowState.Normal`, the `TopMost` pulse, tray-icon
        // visibility) still execute. Only the activating parts —
        // `Show()` itself and the `lstHotKeys` default-focus steal —
        // are gated on `dialog_open`.
        if !dialog_open {
            let _ = window.show();
            // C# lstHotKeys (TabIndex 1) is the default-focused control —
            // arrows/Space/type-ahead work before the first click.
            window.invoke_focus_list();
        }
        // Only `ShowMe` pulses `TopMost` in C# (`TopMost = true` then
        // restore — a z-order flicker that never activates or steals
        // key status) — the tray double-click and menu-item paths do a
        // plain Show() and must not raise the window above other
        // topmost windows.
        if pulse_topmost {
            let _ = strips::pulse_topmost(window.window());
        }
        #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
        {
            if let Some(t) = tray.borrow().as_ref() {
                let _ = t.set_visible(false);
            }
        }
    }

    fn exit_app(state: &Rc<RefCell<LauncherState>>) {
        // `exitToolStripMenuItem_Click` -> Application.Exit ->
        // MainForm_FormClosing -> SaveHotkeysToRegistry. Application.Exit
        // also closes PlaybackForm, whose FormClosing runs `_engine.Stop()`
        // (restores the cursor, releases modifier KeyUps, stops the mouse
        // pause poll) before unregistering the playback hotkeys — stop
        // the engine first, same ordering as `playback_strip_close`.
        // A second Exit arriving while the first exit's save/confirm
        // prompt is up (tray menu / forwarded request serviced by the
        // tick inside the prompt's nested modal loop) must not stack
        // a second save/confirm — the first prompt decides.
        if state.borrow().exit_prompt_open {
            return;
        }
        let runtime = state.borrow().runtime.clone();
        // Save BEFORE stopping playback: on a save failure the user
        // may stay (see `should_exit_after_save`), and then nothing
        // should have been torn down. Latch the owner modal around
        // the prompt like `delete_selected` so its modal loop can't
        // stack a second exit/confirm.
        let exit = with_exit_prompt_latched(state, || {
            should_exit_after_save(runtime.save(), confirm_exit_despite_save_failure)
        });
        if !exit {
            return;
        }
        runtime.playback_strip_close();
        let _ = slint::quit_event_loop();
    }

    // `MainForm_FormClosing`: the specified close does NOT cancel — the app
    // exits (only "Minimize to tray" hides). Application.Exit closes
    // PlaybackForm too, so `_engine.Stop()` runs here as well before
    // SaveHotkeysToRegistry + quit.
    {
        let runtime = state.borrow().runtime.clone();
        let state_close = Rc::clone(&state);
        window.window().on_close_requested(move || {
            guard_ui_callback(|| {
                // `ShowDialog` disables the owner — its close can't
                // fire while a launcher dialog is modal. Veto (keep the
                // window shown) rather than ignore: `quit_event_loop`
                // below is the only path that ends the process, so
                // swallowing the request without a response would leave
                // the OS close hanging.
                if state_close.borrow().dialog_open {
                    return slint::CloseRequestResponse::KeepWindowShown;
                }
                // Save failure + "don't exit" vetoes the close so the
                // user can fix the cause and close again to retry —
                // quitting would silently drop every hotkey change
                // from the session (they only persist here).
                if !should_exit_after_save(runtime.save(), confirm_exit_despite_save_failure) {
                    return slint::CloseRequestResponse::KeepWindowShown;
                }
                runtime.playback_strip_close();
                let _ = slint::quit_event_loop();
                slint::CloseRequestResponse::HideWindow
            })
            // A panic keeps the window up rather than losing the close.
            .unwrap_or(slint::CloseRequestResponse::KeepWindowShown)
        });
    }

    // ---- toolbar callbacks ---------------------------------------------------
    {
        let weak = window.as_weak();
        let state_mt = Rc::clone(&state);
        #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
        let tray = Rc::clone(&tray);
        window.on_minimize_to_tray(move || {
            // btnMin_Click -> WindowState.Minimized -> MainForm_Resize:
            // Hide() + _notifyIcon1.Visible = true. (The .slint side
            // already set `hidden = true`.)
            guard_ui_action(|| {
                let Some(win) = weak.upgrade() else { return };
                // `is_available`, not mere construction: on Linux the
                // StatusNotifierWatcher can die mid-session, and
                // hiding to an icon no host displays would strand
                // the window exactly like a failed tray creation.
                #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
                let have_tray = tray.borrow().as_ref().is_some_and(|t| t.is_available());
                #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
                let have_tray = false;
                match minimize_to_tray_action(state_mt.borrow().dialog_open, have_tray) {
                    MinimizeToTrayAction::Ignore => {
                        // `ShowDialog` disables the owner — it can't
                        // be minimised while a dialog is modal. Undo
                        // the .slint-side `hidden = true` so the
                        // property stays consistent with the
                        // still-visible window.
                        win.set_hidden(false);
                    }
                    MinimizeToTrayAction::Minimize => {
                        // Explicit minimise supersedes a deferred show.
                        state_mt.borrow_mut().pending_show = None;
                        // No tray icon to restore from (creation
                        // failed or no tray backend) — hiding would
                        // strand the window, so minimize normally
                        // instead of leaving the button dead. Undo
                        // the .slint-side `hidden = true` first: the
                        // window is iconic, not tray-hidden, and the
                        // tick's minimise-to-tray poll keys on it.
                        win.set_hidden(false);
                        win.window().set_minimized(true);
                    }
                    MinimizeToTrayAction::HideToTray => {
                        state_mt.borrow_mut().pending_show = None;
                        // Show the icon BEFORE hiding, and hide only
                        // if it actually appeared: the Linux watcher
                        // can die between the `have_tray` guard above
                        // and here (its offline handler must see the
                        // icon as shown to queue a restore), and a
                        // failed icon show must degrade to the plain
                        // minimise instead of stranding the window.
                        #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
                        let icon_shown =
                            tray.borrow().as_ref().is_some_and(|t| t.set_visible(true));
                        #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
                        let icon_shown = false;
                        if icon_shown {
                            let _ = win.hide();
                        } else {
                            win.set_hidden(false);
                            win.window().set_minimized(true);
                        }
                    }
                }
            });
        });
    }
    {
        let weak = window.as_weak();
        let state_show = Rc::clone(&state);
        let tray = Rc::clone(&tray);
        window.on_show_requested(move || {
            guard_ui_action(|| {
                // `Show()` on the disabled owner is a no-op while a
                // dialog is modal — and `invoke_focus_list` would steal
                // keyboard focus from it.
                if state_show.borrow().dialog_open {
                    return;
                }
                if let Some(win) = weak.upgrade() {
                    // Tray-layer restore — C# tray paths do a plain
                    // Show(), no TopMost pulse. This callback already
                    // returned early on `dialog_open`, so pass `false`.
                    show_window(&win, &tray, false, false, &state_show);
                }
            });
        });
    }
    {
        let state = Rc::clone(&state);
        window.on_exit_requested(move || {
            guard_ui_action(|| {
                // `ShowDialog` disables the owner — its caption X /
                // exit path can't fire while a dialog is modal (the
                // dialog's own X is the Cancel path).
                if state.borrow().dialog_open {
                    return;
                }
                exit_app(&state);
            });
        });
    }

    // ---- list callbacks -------------------------------------------------------
    {
        let weak = window.as_weak();
        let state = Rc::clone(&state);
        window.on_new_hotkey(move || {
            guard_ui_action(|| {
                let Some(win) = weak.upgrade() else { return };
                if state.borrow().dialog_open {
                    return;
                }
                // btnNew_Click -> MacroHotkeyCollection.Add + OpenForEditing.
                // `Add` is uncapped — `add_entry` always succeeds.
                let index = {
                    let st = state.borrow_mut();
                    st.runtime.add_entry(HotkeyEntry::default())
                };
                state.borrow_mut().refresh_rows(&win);
                // `btnNew_Click`: a non-OK `OpenForEditing` removes the
                // just-added entry — `open_edit_dialog` handles it via
                // `is_new`.
                open_edit_dialog(&state, index, true, win.as_weak());
            });
        });
    }
    {
        let weak = window.as_weak();
        let state = Rc::clone(&state);
        window.on_delete_request(move || {
            guard_ui_action(|| {
                let Some(win) = weak.upgrade() else { return };
                if state.borrow().dialog_open {
                    return;
                }
                delete_selected(&state, &win);
            });
        });
    }
    {
        let state = Rc::clone(&state);
        window.on_play_request(move || {
            guard_ui_action(|| {
                // btnPlay_Click -> SelectedItems[0].Replay — first selected
                // row in VIEW order. A ghost row replays its snapshot —
                // `Tag as MacroHotkey` is the orphaned object whose
                // `Replay()` gates on `File.Exists(Macropath)` the same
                // way. The ghost row id doubles as the playing-index id
                // so the tint lands on the orphan row.
                let st = state.borrow();
                if st.dialog_open {
                    return;
                }
                let Some(&id) = st.view_order.iter().find(|id| st.selection.contains(id)) else {
                    return;
                };
                if is_ghost_row(id) {
                    if let Some(entry) = st.ghosts.get(id - GHOST_ROW_ID_BASE).cloned() {
                        st.runtime.replay_entry(id, &entry);
                    }
                } else {
                    st.runtime.replay_index(id);
                }
            });
        });
    }
    {
        let state = Rc::clone(&state);
        window.on_settings_request(move || {
            guard_ui_action(|| {
                if !state.borrow().dialog_open {
                    open_settings_dialog(&state);
                }
            });
        });
    }
    {
        let weak = window.as_weak();
        let state = Rc::clone(&state);
        window.on_selection_changed(move |row, ctrl, shift| {
            guard_ui_action(|| {
                let Some(win) = weak.upgrade() else { return };
                if state.borrow().dialog_open {
                    return;
                }
                // Mouse/a11y click — an intervening action, unlike
                // `type_ahead`'s own call into `selection_changed`.
                state.borrow_mut().reset_type_ahead();
                selection_changed(&state, &win, row, ctrl, shift);
            });
        });
    }
    {
        // Right click on an already-selected row: the multi-selection
        // is kept, only the focused item (anchor) follows the click —
        // same contract as the recorder's `command-focus-changed`.
        let state = Rc::clone(&state);
        window.on_focus_changed(move |row| {
            guard_ui_action(|| {
                if state.borrow().dialog_open {
                    return;
                }
                focus_changed(&state, row);
            });
        });
    }
    {
        // Marquee (selection rectangle) from the empty client area —
        // comctl32 ListView default, mirroring the recorder's command
        // list. `marquee-started` snapshots before the plain-click
        // sentinel clears; Escape/pointer-cancel restores.
        let state = Rc::clone(&state);
        window.on_marquee_started(move || {
            guard_ui_action(|| marquee_started(&state));
        });
    }
    {
        let weak = window.as_weak();
        let state = Rc::clone(&state);
        window.on_marquee_changed(move |first, last, additive| {
            guard_ui_action(|| {
                let Some(win) = weak.upgrade() else { return };
                marquee_changed(&state, &win, first, last, additive);
            });
        });
    }
    {
        let state = Rc::clone(&state);
        window.on_marquee_finished(move || {
            guard_ui_action(|| marquee_finished(&state));
        });
    }
    {
        let weak = window.as_weak();
        let state = Rc::clone(&state);
        window.on_marquee_cancelled(move || {
            guard_ui_action(|| {
                let Some(win) = weak.upgrade() else { return };
                marquee_cancelled(&state, &win);
            });
        });
    }
    {
        let weak = window.as_weak();
        let state = Rc::clone(&state);
        window.on_row_toggled(move |row, enabled| {
            guard_ui_action(|| {
                let Some(win) = weak.upgrade() else { return };
                let refusal = {
                    let mut st = state.borrow_mut();
                    if st.dialog_open {
                        return;
                    }
                    // Negative row ids are ignored — `max(0)` would silently
                    // toggle row 0 instead.
                    let Some(row) = usize::try_from(row).ok() else {
                        return;
                    };
                    let Some(&idx) = st.view_order.get(row) else {
                        return;
                    };
                    st.reset_type_ahead();
                    let refusal = toggle_row_enabled(&mut st, idx, enabled);
                    // C# lstHotKeys_ItemChecked repaints the row via
                    // FormatListItem — refresh so the tick/enabled state
                    // shows without waiting for an unrelated refresh.
                    // On a duplicate-chord refusal this also reverts
                    // the checkbox before the notice below.
                    st.refresh_rows(&win);
                    refusal
                };
                if let Some(message) = refusal {
                    show_chord_refusal_message(message);
                }
            });
        });
    }
    {
        let state = Rc::clone(&state);
        let weak_win = window.as_weak();
        window.on_edit_requested(move |_row| {
            guard_ui_action(|| {
                let st = state.borrow();
                if st.dialog_open {
                    return;
                }
                // `lstHotKeys_DoubleClick` opens `SelectedItems[0]` — the
                // first selected item in VIEW order, not necessarily the
                // clicked row under a multi-selection — and does NOTHING on
                // an empty selection (`IsListEmpty` guard). The row index
                // is only a hint for which item was clicked; it must not
                // substitute for a missing selection.
                let idx = st
                    .view_order
                    .iter()
                    .find(|e| st.selection.contains(e))
                    .copied();
                if let Some(idx) = idx {
                    open_edit_dialog(&state, idx, false, weak_win.clone());
                }
            });
        });
    }
    {
        let weak = window.as_weak();
        let state = Rc::clone(&state);
        window.on_sort_requested(move |col| {
            guard_ui_action(|| {
                let Some(win) = weak.upgrade() else { return };
                if state.borrow().dialog_open {
                    return;
                }
                let mut st = state.borrow_mut();
                st.reset_type_ahead();
                // lstHotKeys_ColumnClick -> ListViewSorter + Sort() — the
                // sort is applied to the CURRENT items right here; later
                // refreshes keep this order until the next click.
                (st.sort_col, st.sort_asc) = next_sort(st.sort_col, st.sort_asc, col);
                // Announce the new sort state on the column headers
                // (accessible labels; no visual sort arrow exists).
                win.set_sort_column(st.sort_col);
                win.set_sort_ascending(st.sort_asc);
                let entries = st.runtime.entries();
                st.view_order = if st.sort_col >= 0 {
                    // `ListView.Sort` orders EVERY item — ghost rows
                    // included — by the same column text.
                    sorted_row_order(
                        &entries,
                        &st.ghosts,
                        &st.view_order,
                        &st.hidden,
                        st.sort_col,
                        st.sort_asc,
                    )
                } else {
                    // Pre-sort state can't have ghost rows (they need a
                    // prior non-identity view), but keep any that exist
                    // rather than dropping real items.
                    let mut order: Vec<usize> = (0..entries.len()).collect();
                    order.extend(st.view_order.iter().copied().filter(|&i| is_ghost_row(i)));
                    order
                };
                // `ListView.Sort` reorders existing Items only — hidden
                // orphans have no ListViewItem, so a re-sort must not
                // resurrect them (C# keeps them invisible until restart).
                // Ghost ids never collide with `hidden` store indices.
                let hidden = st.hidden.clone();
                st.view_order.retain(|i| !hidden.contains(i));
                st.refresh_rows(&win);
                // Selection/anchor survive the sort (entry ids), but
                // their rows move — reveal the focused/selected row
                // instead of leaving it outside the viewport, where
                // Edit/Delete/Play/Space would act on it invisibly.
                // Minimum scroll: no movement when it stays visible.
                if let Some(id) =
                    sort_reveal_target(&st.view_order, &st.selection, st.focus.or(st.anchor))
                {
                    scroll_to_row_id(&win, &st.view_order, id);
                }
            });
        });
    }
    {
        let weak = window.as_weak();
        let state = Rc::clone(&state);
        window.on_key_navigate(move |key, mods| {
            guard_ui_action(|| {
                let Some(win) = weak.upgrade() else { return };
                if state.borrow().dialog_open {
                    return;
                }
                key_navigate(&state, &win, key, mods);
            });
        });
    }
    {
        let state = Rc::clone(&state);
        let weak_win = window.as_weak();
        window.on_key_toggle(move || {
            guard_ui_action(|| {
                let Some(win) = weak_win.upgrade() else {
                    return;
                };
                if state.borrow().dialog_open {
                    return;
                }
                key_toggle(&state, &win);
            });
        });
    }
    {
        let state = Rc::clone(&state);
        let weak_win = window.as_weak();
        window.on_type_ahead(move |text| {
            guard_ui_callback(|| {
                let Some(win) = weak_win.upgrade() else {
                    return false;
                };
                if state.borrow().dialog_open {
                    return false;
                }
                type_ahead(&state, &win, &text)
            })
            .unwrap_or(false)
        });
    }

    // ---- initial rows + start visibility -------------------------------------
    state.borrow_mut().refresh_rows(&window);
    // `StartMinimized` starts hidden ONLY when a tray icon exists to
    // restore from — with no tray (creation failed, or no tray
    // backend at all) hiding at boot would strand the window
    // forever. Same guard as the minimize-to-tray toolbar button.
    // Availability, not construction: a watcher that died between
    // tray spawn and here displays no icon to restore from, and a
    // failed icon show (checked before the hide below, icon visible
    // iff the form is hidden) must not hide the window either.
    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    let have_tray = tray.borrow().as_ref().is_some_and(|t| {
        let icon_ready = t.set_visible(minimized);
        t.is_available() && (!minimized || icon_ready)
    });
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    let have_tray = tray.borrow().as_ref().is_some();
    if !minimized || !have_tray {
        // Initial show — a normal Show(), not a ShowMe pulse.
        show_window(&window, &tray, false, false, &state);
    } else {
        window.set_hidden(true);
        let _ = window.hide();
    }
    // Backend warnings raised at host creation (the Linux session
    // diagnostic) must not pop a dialog while the launcher is
    // hidden in the tray: they stay queued until the window is
    // presented (see the tick's `window_presented` below).

    // ---- tick: tray events + runtime commands + playing diff ------------------
    // OS file drag-and-drop onto the launcher (`file_drop`): dropping
    // `.mcr` files adds launcher entries; the tick arms delivery and
    // drains the queue.
    let drop_queue = openrecorder_ui::file_drop::new_drop_queue();
    {
        let weak = window.as_weak();
        let state = Rc::clone(&state);
        let tray = Rc::clone(&tray);
        let drop_queue = drop_queue.clone();
        // Strip origin persisted while shown — `set_position`/`hide`
        // are no-ops until the winit window is realised, so both are
        // retried every tick (see main.rs `record_strip_pos`).
        let mut playback_strip_pos: Option<(i32, i32)> = None;
        let mut playback_hide_ticks = 0u32;
        // Ticks since the last tray-creation attempt — the retry
        // cadence for a transient startup tray failure (see
        // `tray_creation_retry_due`).
        let mut tray_retry_ticks = 0u32;
        // Last rows-viewport height seen while presented — the
        // baseline a shrink is measured against (see the tick's
        // resize reveal below). `None` until the first presented
        // tick. Kept (not reset) while tray-hidden/minimised,
        // and only compared on a presented tick, so a restore
        // at a smaller size still reveals a row the shrink
        // clipped instead of the baseline being consumed by
        // the hidden ticks.
        let mut last_list_viewport_h: Option<f32> = None;
        let last_caption_theme = std::cell::Cell::new(strips::chrome_theme());
        let tick = slint::Timer::default();
        tick.start(slint::TimerMode::Repeated, TICK, move || {
            guard_ui_action(|| {
                let Some(win) = weak.upgrade() else { return };

                // Caption chrome tracks the system theme live (throttled
                // inside) — flipping GNOME/KDE/macOS dark mode mid-session
                // recolours the caption without a restart.
                strips::refresh_chrome_dark();
                let theme = strips::chrome_theme();
                if last_caption_theme.get() != theme {
                    last_caption_theme.set(theme);
                    openrecorder_ui::apply_chrome_theme!(win, theme);
                    if let Some(strip) =
                        playback_strip_weak.as_ref().and_then(|w| w.upgrade())
                    {
                        apply_strip_hc!(&strip, theme);
                    }
                }

                // macOS Dock click while hidden to the tray: retry
                // installing the reopen handler until winit's
                // delegate class exists, then drain queued requests
                // into the same restore as the tray "Show" item.
                #[cfg(target_os = "macos")]
                {
                    let _ = openrecorder_ui::dock_reopen::install_dock_reopen_handler();
                    if openrecorder_ui::dock_reopen::take_pending_dock_reopen() {
                        let dialog_open = state.borrow().dialog_open;
                        show_window(&win, &tray, false, dialog_open, &state);
                    }
                }

                // Tray creation retry: startup creation can fail
                // transiently (no StatusNotifierWatcher / Explorer
                // yet) while the host appears seconds later — retry
                // at a throttled cadence instead of running
                // tray-less for the whole session. A tray whose
                // service died mid-session (Linux) is recreated the
                // same way; the tick counter keeps counting while a
                // healthy tray exists, so that recreation is due on
                // the first tick after the death, not 5s later. The
                // recovered icon starts with the same visibility
                // rule as startup (`Visible = hidden`); retry
                // failures stay silent (the startup failure already
                // logged).
                #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
                {
                    tray_retry_ticks = tray_retry_ticks.saturating_add(1);
                    let service_gone =
                        tray.borrow().as_ref().is_some_and(|t| t.is_service_gone());
                    if tray_creation_retry_due(
                        tray.borrow().is_some(),
                        service_gone,
                        tray_retry_ticks,
                    ) {
                        tray_retry_ticks = 0;
                        match openrecorder_ui::tray::LauncherTray::new() {
                            Ok(t) => {
                                let icon_ready = t.set_visible(win.get_hidden());
                                *tray.borrow_mut() = Some(t);
                                openrecorder_engine::err_line!(
                                    "openrecorder-launcher: tray icon available"
                                );
                                if win.get_hidden() && !icon_ready {
                                    // Hidden window, but the recovered
                                    // icon cannot be shown — restore
                                    // rather than strand it.
                                    let dialog_open = state.borrow().dialog_open;
                                    show_window(&win, &tray, false, dialog_open, &state);
                                }
                            }
                            Err(_) if win.get_hidden() => {
                                // The tray service died while the
                                // window was hidden to it and
                                // recreation failed (watcher gone
                                // too): restore the window instead
                                // of stranding it behind an icon
                                // that no longer exists. The dead
                                // tray stays in the slot, so the
                                // retry cadence keeps trying and a
                                // later recovery re-arms
                                // minimise-to-tray.
                                let dialog_open = state.borrow().dialog_open;
                                show_window(&win, &tray, false, dialog_open, &state);
                            }
                            Err(_) => {}
                        }
                    }
                }

                // Tray-icon double-click / "Show" / "Exit" menu.
                #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
                {
                    if let Some(t) = tray.borrow().as_ref() {
                        for event in t.poll_events() {
                            match event {
                                // `ShowMe`-style restore runs its
                                // property sets even while a modal
                                // dialog disables the owner — only the
                                // activating parts are gated inside
                                // `show_window`.
                                TrayEvent::ShowWindow => {
                                    let dialog_open = state.borrow().dialog_open;
                                    show_window(&win, &tray, false, dialog_open, &state);
                                }
                                // `Application.Exit` is NOT blocked by
                                // a modal dialog — the tray Exit path
                                // still quits (same as `LauncherCmd::Exit`).
                                TrayEvent::Exit => exit_app(&state),
                            }
                        }
                    }
                }

                // `MainForm_Resize`: ANY minimise — titlebar button, Win+Down,
                // taskbar — `Hide()`s the form and shows the tray icon. Slint
                // exposes no minimise event, so poll `is_minimized` on the
                // tick; unminimize first so `hide()` leaves a clean state
                // (same end state as the specified `Hide()` — not iconic).
                // Only where a tray backend exists: without one hiding
                // the window would leave no restore path. Same strand guard
                // as the minimize-to-tray toolbar button: if `LauncherTray::new`
                // failed — or the Linux watcher died mid-session — there is
                // no tray icon to restore from, so leave the
                // window iconic (taskbar/Dock restore still works) instead of
                // hiding it.
                #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
                if !state.borrow().dialog_open
                    && !win.get_hidden()
                    && tray.borrow().as_ref().is_some_and(|t| t.is_available())
                    && (win.window().is_minimized()
                        || strips::native_window_minimized(win.window()))
                {
                    // Icon first, hide only on success — same strand
                    // guard as the toolbar button: a watcher dying
                    // between the availability check above and the
                    // hide must queue a restore (its offline handler
                    // keys on the icon being shown), and a failed
                    // icon show leaves the window iconic for the
                    // taskbar/Dock restore instead of hiding it.
                    let icon_shown = tray.borrow().as_ref().is_some_and(|t| t.set_visible(true));
                    if icon_shown {
                        state.borrow_mut().pending_show = None;
                        win.window().set_minimized(false);
                        win.set_hidden(true);
                        let _ = win.hide();
                    }
                }

                // Runtime handlers (instance-server ShowMe, request_exit).
                while let Ok(cmd) = cmd_rx.try_recv() {
                    match cmd {
                        // `ShowMe` -> Show() on the disabled owner is
                        // inert while a dialog is modal, but the
                        // property sets (WindowState.Normal, TopMost
                        // pulse) still execute — `show_window` gates
                        // only the activating parts on `dialog_open`.
                        LauncherCmd::ShowWindow => {
                            let dialog_open = state.borrow().dialog_open;
                            show_window(&win, &tray, true, dialog_open, &state);
                        }
                        LauncherCmd::Exit => exit_app(&state),
                    }
                }

                // Deferred tray/ShowMe restore (see `pending_show`):
                // apply on the first tick with no modal up, so a
                // Show clicked during the exit prompt still restores
                // after a "No" instead of stranding the launcher.
                {
                    let dialog_open = state.borrow().dialog_open;
                    let pending = state.borrow_mut().take_pending_show(dialog_open);
                    if let Some(pulse) = pending {
                        show_window(&win, &tray, pulse, false, &state);
                    }
                }

                // OS file drop: arm delivery (idempotent) and drain.
                openrecorder_ui::file_drop::try_install_file_drop(win.window(), &drop_queue);
                for drop in openrecorder_ui::file_drop::drain_drops(&drop_queue) {
                    handle_launcher_file_drop(&state, &win, drop.paths, drop.overflow);
                }

                // Playing-state / entry-count diff -> row tint refresh.
                if state.borrow().needs_refresh() {
                    state.borrow_mut().refresh_rows(&win);
                }

                // Backend warnings dialog only while the launcher
                // window is currently presented — shown, not
                // tray-hidden/minimized, no modal dialog covering
                // it (see `drain_ui_requests_presented`). Queued
                // warnings surface in the first presented tick's
                // drain, once, instead of floating over a hidden
                // window with no context. Recomputed every tick
                // (after this tick's tray/ShowMe restore and
                // minimize-to-tray conversion above), so
                // minimizing or tray-hiding after the window was
                // shown defers just like start-minimized does. A
                // restore landing while a modal dialog is up does
                // not count: `show_window` skips the actual show
                // then, and the warning must not stack over that
                // dialog.
                let window_presented = !win.get_hidden()
                    && win.window().is_visible()
                    && !state.borrow().dialog_open
                    && !win.window().is_minimized()
                    && !strips::native_window_minimized(win.window());

                // Viewport shrink reveal: shrinking the window keeps
                // the scroll offset, so a focused/selected row near
                // the bottom is cut off and Edit/Delete/Play/Space
                // would act on it invisibly. There is no resize
                // callback, so poll the viewport height here (same
                // pattern as the minimise poll above) and reveal
                // with minimum scroll — but only a row the shrink
                // itself hid (`resize_reveal_target`): a row the
                // user scrolled away from is left alone. Runs even
                // while a dialog is modal (the owner can still be
                // resized by the window manager on some platforms;
                // scrolling behind the dialog is harmless), but not
                // while hidden/minimised, where the height is stale.
                // The native-minimised check matters where Slint's
                // own flag lags the window manager (the recorder
                // tick checks both): without it a minimised tick
                // could consume the baseline against stale height.
                // The baseline is kept across hidden/minimised
                // ticks and only compared once presented again.
                let list_presented = !win.get_hidden()
                    && win.window().is_visible()
                    && !win.window().is_minimized()
                    && !strips::native_window_minimized(win.window());
                if list_presented {
                    let viewport_h = win.get_list_viewport_h();
                    match last_list_viewport_h {
                        None => last_list_viewport_h = Some(viewport_h),
                        Some(old_h) if viewport_h >= old_h => {
                            last_list_viewport_h = Some(viewport_h)
                        }
                        Some(old_h) if old_h - viewport_h > 0.5 => {
                            let st = state.borrow();
                            if let Some(id) = resize_reveal_target(
                                &st.view_order,
                                &st.selection,
                                st.focus.or(st.anchor),
                                old_h,
                                viewport_h,
                                win.get_list_scroll_y(),
                            ) {
                                scroll_to_row_id(&win, &st.view_order, id);
                            }
                            last_list_viewport_h = Some(viewport_h);
                        }
                        // Sub-pixel shrink: keep the baseline so a
                        // slow drag accumulates past the threshold
                        // instead of resetting it every tick.
                        Some(_) => {}
                    }
                }

                // PlaybackForm strip: drain engine events into
                // `PlaybackStripState`, then show/hide + push on change —
                // same 50 ms marshalling point as `main.rs`.
                {
                    let mut st = state.borrow_mut();
                    // `NotifyStarted` fires once per `Replay()` — C#
                    // builds a NEW `PlaybackForm` inside `Replay()`, so
                    // the designer defaults (lblPlayCount="-",
                    // tbtnPlayPause="Pause") apply only to fresh runs.
                    // The strip Play-again (`StartPlayback` on the SAME
                    // form) must NOT re-fire it: lblPlayCount keeps its
                    // stale text and the pause tooltip stays stuck at
                    // "Play(<hk>)"/"Resume(<hk>)". `playback_run_id`
                    // increments only on fresh replays — key on it, not
                    // the `playing` edge (which play-again also trips).
                    // It must run BEFORE this tick's requests/events are
                    // applied: `notify_started` resets play_count/
                    // progress, and the run's first `IterationChanged`
                    // arrives in the same drain; a WAIT FOR USER first
                    // command queues its `PlaybackWaitUser` request in
                    // the same window, and applying that first let
                    // `notify_started` re-enable the pause button for
                    // the whole wait. Stale previous-run events/wait
                    // requests are cleared by `replay()` itself, so
                    // everything drained below belongs to this run.
                    let run_id = st.runtime.playback_run_id();
                    if run_id != 0 && run_id != st.playback_notified_run {
                        st.playback_notified_run = run_id;
                        // `PlaybackForm.NotifyStarted` on `Replay`.
                        let env = st.runtime.playback_env();
                        let play_status = st.runtime.play_status();
                        st.playback_state
                            .notify_started(&play_status, env.hide_play_wnd);
                    }
                    // `IPlaybackHost` UI requests (MESSAGE BOX / IF MESSAGE /
                    // prompts) — service with real dialogs, same as the
                    // recorder's `service_ui_request` but without ShellCtx.
                    for req in st.runtime.drain_ui_requests_presented(window_presented) {
                        // WAIT FOR USER strip transition — the launcher
                        // owns its PlaybackStripState here (the recorder
                        // applies it inside its host callback instead).
                        if let openrecorder_ui::record_play::UiRequest::PlaybackWaitUser {
                            waiting,
                        } = req
                        {
                            if waiting {
                                st.playback_state.pause_play_wait_for_user();
                            } else {
                                let status = st.runtime.play_status();
                                st.playback_state.resume_play_wait_for_user(&status);
                            }
                            continue;
                        }
                        // Panic inside a Slint callback would abort across
                        // the i-slint trampoline — route to the ExceptionForm.
                        if let Err(e) =
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                openrecorder_ui::dialog_shell::service_playback_ui_request(req)
                            }))
                        {
                            openrecorder_ui::dialog_shell::show_exception_dialog_in_loop(
                                &openrecorder_ui::dialog_shell::panic_text(&*e),
                            );
                        }
                    }
                    for event in st.runtime.drain_playback_events() {
                        let env = st.runtime.playback_env();
                        st.playback_state.apply_event(&event, &env);
                    }
                    // `AutoCloseAfterPlayback = true` —
                    // `playback_strip_visible` already returns false once
                    // `playing` flips, so the strip hides on Finished.
                    let want = st.runtime.playback_strip_visible();
                    if want != st.playback_strip_shown {
                        st.playback_strip_shown = want;
                        st.playback_state.visible = want;
                        if let Some(strip) = playback_strip_weak.as_ref().and_then(|w| w.upgrade())
                        {
                            if want {
                                // PlaybackForm ctor placement: WorkingArea
                                // top/left, WorkingArea.Width right basis.
                                // `set_position` before the winit window is
                                // realised is dropped — the origin is stored
                                // and re-applied every tick while shown.
                                let w = st.runtime.screen_width();
                                let (wa_left, wa_top, wa_w) = strips::working_area_origin_extent(w);
                                let (x, y) = strips::playback_strip_origin(
                                    wa_left,
                                    wa_top,
                                    wa_w,
                                    st.runtime.play_rec_forms_on_the_right(),
                                    strip.window().scale_factor(),
                                    st.runtime.screen_coords_physical(),
                                );
                                playback_strip_pos = Some((x, y));
                                // A press held when the strip last hid must not
                                // fire on release in this showing (no-activate
                                // strips may get no deactivation event on hide).
                                strip.invoke_cancel_presses();
                                let _ = strip.show();
                                strips::install_strip_chrome(&strip);
                            }
                        }
                    }
                    if want {
                        // Re-apply the strip origin — see `record_strip_pos`
                        // in main.rs for why this runs every tick.
                        if let (Some(_), Some(strip)) = (
                            playback_strip_pos,
                            playback_strip_weak.as_ref().and_then(|w| w.upgrade()),
                        ) {
                            // Recompute with the current scale factor —
                            // the show-edge origin may carry the
                            // pre-realisation 1.0 default (HiDPI
                            // right-edge overflow; see main.rs).
                            let w = st.runtime.screen_width();
                            let (wa_left, wa_top, wa_w) = strips::working_area_origin_extent(w);
                            let (x, y) = strips::playback_strip_origin(
                                wa_left,
                                wa_top,
                                wa_w,
                                st.runtime.play_rec_forms_on_the_right(),
                                strip.window().scale_factor(),
                                st.runtime.screen_coords_physical(),
                            );
                            playback_strip_pos = Some((x, y));
                            let (px, py) =
                                strips::strip_position_pixels(x, y, strip.window().scale_factor());
                            strip
                                .window()
                                .set_position(slint::PhysicalPosition::new(px, py));
                        }
                    } else {
                        // `hide()` before the winit window exists is a
                        // no-op — retry while unwanted, but throttled:
                        // every-tick `hide()` round-trips the window
                        // server and starved the tick during playback
                        // (same fix as `main.rs`'s shell tick).
                        playback_strip_pos = None;
                        playback_hide_ticks += 1;
                        if playback_hide_ticks == 1 || playback_hide_ticks.is_multiple_of(40) {
                            if let Some(strip) =
                                playback_strip_weak.as_ref().and_then(|w| w.upgrade())
                            {
                                let _ = strip.hide();
                            }
                        }
                    }
                    if want {
                        playback_hide_ticks = 0;
                        if let Some(strip) = playback_strip_weak.as_ref().and_then(|w| w.upgrade())
                        {
                            let s = &st.playback_state;
                            strip.set_status_text(s.status_text.as_str().into());
                            // `StatusText` setter resizes the form to the
                            // AutoSize ToolStrip's content width — same width
                            // push as `main.rs`'s shell tick. Tail positions
                            // anchor to the Text element's real width.
                            strip.set_progress_value(s.progress_value);
                            strip.set_play_count(s.play_count.as_str().into());
                            strip.set_paused(s.paused);
                            strip.set_finished(s.finished);
                            strip.set_pause_enabled(s.pause_enabled);
                            strip.set_abort_enabled(s.abort_enabled);
                            strip.set_exit_enabled(s.exit_enabled);
                            // AutoToolTip compatibility — same dynamic tips as the
                            // recorder strip (Pause/Resume/Play verb).
                            let settings = st.runtime.engine_settings();
                            strip.set_pause_tip(
                                strips::playback_pause_tip(s.pause_text, &settings).into(),
                            );
                            strip.set_stop_tip(strips::playback_button_tips(&settings).1.into());
                            strip.set_close_tip(strips::PLAYBACK_CLOSE_TIP.into());
                        }
                    }
                }
            });
        });
        // `run_event_loop` (not `ComponentHandle::run`) so the window can
        // start hidden for `StartLauncherMinimized` — `run()` always
        // calls `show()` first. `tick` must outlive the loop.
        let _tick = tick;
        // macOS dark mode would otherwise give every window a dark
        // titlebar/traffic lights — the specified behaviour is a light-theme app.
        slint::Timer::single_shot(std::time::Duration::ZERO, move || {
            guard_ui_action(strips::force_light_appearance)
        });
        // Same `Program.Main` catch-all the recorder has: a panic
        // escaping the event loop -> `ExceptionForm` -> exit 0.
        openrecorder_ui::dialog_shell::install_panic_hook();
        let result =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| slint::run_event_loop()));
        // Same quit-path cleanup as the recorder: a RUN CSHARP child
        // or held input must not outlive a clean launcher exit.
        openrecorder_engine::interrupt::run_cleanups();
        match result {
            Ok(Ok(())) => ExitCode::SUCCESS,
            Ok(Err(e)) => {
                openrecorder_engine::err_line!("openrecorder-launcher: {}", bounded_error_line(&e));
                ExitCode::FAILURE
            }
            Err(payload) => {
                let text = openrecorder_ui::dialog_shell::panic_text(&payload);
                openrecorder_ui::dialog_shell::show_exception_dialog(&text);
                ExitCode::SUCCESS
            }
        }
    }
}

/// Whether a `view_order`/selection/anchor id is a ghost row (sorted-
/// delete orphan) rather than a live store index.
fn is_ghost_row(id: usize) -> bool {
    id >= GHOST_ROW_ID_BASE
}

/// Resolve a row id to its entry snapshot — live rows index the store,
/// ghost rows index `ghosts` (`GHOST_ROW_ID_BASE + slot`).
fn row_entry<'a>(
    entries: &'a [HotkeyEntry],
    ghosts: &'a [HotkeyEntry],
    id: usize,
) -> Option<&'a HotkeyEntry> {
    if is_ghost_row(id) {
        ghosts.get(id - GHOST_ROW_ID_BASE)
    } else {
        entries.get(id)
    }
}

/// `ListView.Sort()` order over the CURRENT items — every live store
/// index without a `hidden` orphan slot PLUS the ghost rows already in
/// `view_order` (C# sorts every ListViewItem, orphans included) by the
/// same case-insensitive column text `entry_order_for_sort` uses.
/// Stable like the specified `ListView.Sort` approximation: ties keep their
/// prior DISPLAY order — `view_order` seeds the sort so a second sort
/// on a different column preserves the first sort's tie order exactly
/// like the desktop UI sorting the current item list.
fn sorted_row_order(
    entries: &[HotkeyEntry],
    ghosts: &[HotkeyEntry],
    view_order: &[usize],
    hidden: &BTreeSet<usize>,
    column: i32,
    ascending: bool,
) -> Vec<usize> {
    let col = if column == 1 { 1 } else { 0 };
    // the desktop UI `ListView.Sort()` sorts the items in their CURRENT
    // display order — seed from `view_order` (live indices + ghost ids
    // interleaved as displayed) so equal-key ties keep the order the
    // previous sort/refresh left, not raw store order. Hidden orphan
    // slots have no ListViewItem and are filtered out; ghost ids never
    // collide with `hidden` store indices.
    let mut order: Vec<usize> = view_order
        .iter()
        .copied()
        .filter(|&i| is_ghost_row(i) || !hidden.contains(&i))
        .collect();
    // `view_order` is a permutation of the visible rows; defensively
    // append any live entry it lacks (kept in entry order).
    {
        let present: std::collections::BTreeSet<usize> = order.iter().copied().collect();
        order.extend((0..entries.len()).filter(|i| !hidden.contains(i) && !present.contains(i)));
    }
    // Display text is the sort key (ListViewSorter compares
    // SubItems text); the path's encoded bytes ride along as a
    // tie-break so two names differing only in non-UTF-8 bytes —
    // identical lossy display — order deterministically instead of
    // by prior view position.
    let keys: Vec<(String, Vec<u8>)> = order
        .iter()
        .map(|&id| {
            let e = row_entry(entries, ghosts, id);
            match (col, e) {
                (1, Some(e)) => (
                    fold_launcher_text(&e.path_display()),
                    e.path.as_os_str().as_encoded_bytes().to_vec(),
                ),
                (_, Some(e)) => (fold_launcher_text(&e.hotkey_display()), Vec::new()),
                _ => (String::new(), Vec::new()),
            }
        })
        .collect();
    let mut indexed: Vec<(usize, &(String, Vec<u8>))> =
        order.iter().copied().zip(keys.iter()).collect();
    indexed.sort_by(|(_, a), (_, b)| {
        let ord = a.cmp(b);
        if ascending {
            ord
        } else {
            ord.reverse()
        }
    });
    indexed.into_iter().map(|(id, _)| id).collect()
}

/// `lstHotKeys_ItemChecked`-adjacent selection logic — plain click
/// selects only, Ctrl toggles, Shift extends from the anchor, and
/// Ctrl+Shift adds the anchor range to the existing selection (the
/// desktop UI `ListView` semantics, same as the recorder's command
/// list).
fn selection_changed(
    state: &Rc<RefCell<LauncherState>>,
    window: &LauncherWindow,
    row: i32,
    ctrl: bool,
    shift: bool,
) {
    let mut st = state.borrow_mut();
    let (selection, anchor) =
        click_selection(&st.view_order, &st.selection, st.anchor, row, ctrl, shift);
    st.selection = selection;
    st.anchor = anchor;
    // The clicked row becomes the focused item (Shift+click
    // included — the next Shift+arrow extends from here, not
    // from the anchor). The plain empty-area sentinel clears
    // focus with the selection/anchor; Ctrl/Shift sentinel and
    // out-of-range rows keep it, like the selection.
    if let Ok(row) = usize::try_from(row) {
        if let Some(&id) = st.view_order.get(row) {
            st.focus = Some(id);
        }
    } else if row == -1 && !ctrl && !shift {
        st.focus = None;
    }
    st.refresh_rows(window);
}

/// Right click on an already-selected row — the multi-selection is
/// kept, but the focused item follows the click, and the anchor
/// (Shift range origin) moves with it; leaving it on the
/// last plain/Ctrl-clicked row made a following Shift+click /
/// Shift+arrow range from the wrong row, and Delete/Play then acted
/// on entries the user never ranged over. Same rule as the
/// recorder's `on_focus_changed`. No rows repaint: the Slint side
/// already moved `focused-index` (the focus rect) on mouse-down.
fn focus_changed(state: &Rc<RefCell<LauncherState>>, row: i32) {
    let mut st = state.borrow_mut();
    st.reset_type_ahead();
    st.anchor = focus_changed_anchor(&st.view_order, st.anchor, row);
    st.focus = st.anchor;
}

/// Pure anchor transition for [`focus_changed`] — split out for unit
/// tests. `row` is the VIEW position right-clicked; an out-of-range
/// row keeps the current anchor.
fn focus_changed_anchor(view_order: &[usize], anchor: Option<usize>, row: i32) -> Option<usize> {
    let Ok(row) = usize::try_from(row) else {
        return anchor;
    };
    view_order.get(row).copied().or(anchor)
}

/// Pure click-selection transition for [`selection_changed`] — split
/// out for unit tests. `row` is the VIEW position clicked; `-1` is the
/// empty-area sentinel (a plain left-down below the last row, filtered
/// for Ctrl/Shift Slint-side like `command_list.slint`). Plain click
/// selects only the row and anchors there, Ctrl toggles and anchors,
/// Shift replaces with the anchor..=row VIEW range (anchor kept),
/// Ctrl+Shift adds that range to the existing selection (anchor
/// kept); a missing/stale anchor falls back to the Ctrl/plain click,
/// and selected ids with no row in the view never ride along on Ctrl
/// paths — the recorder's `command_list::click_selection` semantics
/// over entry ids instead of row indices.
fn click_selection(
    view_order: &[usize],
    selection: &BTreeSet<usize>,
    anchor: Option<usize>,
    row: i32,
    ctrl: bool,
    shift: bool,
) -> (BTreeSet<usize>, Option<usize>) {
    // `-1` is the empty-area sentinel: a plain left-down below the
    // last row collapses the selection and drops the anchor (the
    // desktop UI `WM_LBUTTONDOWN` outside any item — same contract as
    // the recorder's `command_list.slint`). Ctrl/Shift empty-area
    // clicks keep the selection; they are filtered Slint-side, so
    // this arm is defensive. Other negative ids are ignored —
    // `max(0)` would silently select row 0.
    if row == -1 {
        return if ctrl || shift {
            (selection.clone(), anchor)
        } else {
            (BTreeSet::new(), None)
        };
    }
    let Ok(row) = usize::try_from(row) else {
        return (selection.clone(), anchor);
    };
    let Some(&idx) = view_order.get(row) else {
        return (selection.clone(), anchor);
    };
    if shift {
        // the desktop UI selects the contiguous VIEW range between the
        // anchor item and the clicked item — under a sort that is a
        // position range in `view_order`, not an entry-index range.
        // A missing/stale anchor (no row in the current view) leaves
        // no range origin: fall through to the Ctrl toggle / plain
        // click below, which re-anchors on the clicked row — keeping
        // the dead anchor would make every later Shift+click select
        // only its own row. Same rule as the recorder's
        // `command_list::click_selection`.
        if let Some(ap) = anchor.and_then(|a| view_order.iter().position(|&e| e == a)) {
            let (lo, hi) = if ap <= row { (ap, row) } else { (row, ap) };
            let mut next: BTreeSet<usize> = view_order[lo..=hi].iter().copied().collect();
            if ctrl {
                // Ctrl+Shift adds the range to the existing selection
                // instead of replacing it, so rows picked with earlier
                // Ctrl+clicks survive; the anchor stays put so the
                // range can be re-extended. Selected ids with no row
                // in the current view are stale (the list shrank
                // under the selection) and must not ride along as
                // phantom selected entries — a ghost row still in
                // the view is a real row and is kept.
                let live: BTreeSet<usize> = view_order.iter().copied().collect();
                next.extend(selection.iter().copied().filter(|i| live.contains(i)));
            }
            return (next, anchor);
        }
    }
    if ctrl {
        // Ctrl+click toggles selection AND moves the anchor to the
        // clicked row — it starts a new range, so a following
        // Shift+click/Shift+arrow ranges from here, not from a stale
        // plain-click anchor (or no anchor, when Ctrl+click is the
        // first interaction). `selection_changed` likewise moves
        // the focused item to the clicked row.
        // Same rule as the recorder's `command_list::click_selection`.
        // Stale selected ids with no row in the current view drop
        // here too, for the same reason as the Ctrl+Shift union
        // above.
        let live: BTreeSet<usize> = view_order.iter().copied().collect();
        let mut next: BTreeSet<usize> = selection
            .iter()
            .copied()
            .filter(|i| live.contains(i))
            .collect();
        if !next.remove(&idx) {
            next.insert(idx);
        }
        (next, Some(idx))
    } else {
        (BTreeSet::from([idx]), Some(idx))
    }
}

/// Pure marquee-selection transition — comctl32 ListView selection
/// rectangle dragged from the empty client area (same semantics as
/// the recorder's `command_list::marquee_selection`, but the launcher
/// selection stores ENTRY ids, so the intersected VIEW rows
/// `first..=last` (`-1/-1` = none) map through `view_order` — sorted
/// views and ghost rows included). Plain marquee replaces the
/// selection; `additive` (Ctrl/Shift currently held, sampled live
/// during the drag) unions with the pre-drag `base` snapshot.
/// Anchor follows the first intersected
/// row, or falls back to the snapshot (additive) / none (plain) when
/// the rectangle intersects nothing. Bounds are intersected with
/// `0..view_order.len()` exactly like the recorder: a rectangle
/// wholly past either end selects nothing rather than clamping onto
/// the nearest row, and a partially negative range selects its
/// in-range rows. Recomputed from `base` on every change, so
/// shrinking the rectangle deselects rows it no longer covers.
fn marquee_selection(
    view_order: &[usize],
    base: &BTreeSet<usize>,
    base_anchor: Option<usize>,
    first: i32,
    last: i32,
    additive: bool,
) -> (BTreeSet<usize>, Option<usize>) {
    // Delegate the bounds intersection to the command list helper so
    // the two lists cannot drift; it returns VIEW rows, mapped here
    // to entry ids through `view_order`.
    let range: Vec<usize> =
        openrecorder_ui::command_list::marquee_selection(&[], first, last, false, view_order.len())
            .into_iter()
            .map(|row| view_order[row])
            .collect();
    let anchor = range
        .first()
        .copied()
        .or(if additive { base_anchor } else { None });
    let mut selection = if additive {
        base.clone()
    } else {
        BTreeSet::new()
    };
    selection.extend(range);
    (selection, anchor)
}

/// Empty-area mouse-down — snapshot for a possible marquee drag.
/// Fires BEFORE the plain-click sentinel clears the selection.
fn marquee_started(state: &Rc<RefCell<LauncherState>>) {
    let mut st = state.borrow_mut();
    if !st.dialog_open {
        st.reset_type_ahead();
    }
    st.marquee_snapshot = if st.dialog_open {
        None
    } else {
        Some((st.selection.clone(), st.anchor, st.focus))
    };
}

/// Marquee rectangle now intersects view rows `first..=last`.
fn marquee_changed(
    state: &Rc<RefCell<LauncherState>>,
    window: &LauncherWindow,
    first: i32,
    last: i32,
    additive: bool,
) {
    let mut st = state.borrow_mut();
    if st.dialog_open {
        return;
    }
    let Some((base, base_anchor, _base_focus)) = st.marquee_snapshot.clone() else {
        return;
    };
    let (selection, anchor) =
        marquee_selection(&st.view_order, &base, base_anchor, first, last, additive);
    st.selection = selection;
    st.anchor = anchor;
    st.focus = anchor;
    st.refresh_rows(window);
}

/// Marquee released — keep the live selection, drop the snapshot.
fn marquee_finished(state: &Rc<RefCell<LauncherState>>) {
    state.borrow_mut().marquee_snapshot = None;
}

/// Escape / pointer-cancel mid-marquee — restore the snapshot.
fn marquee_cancelled(state: &Rc<RefCell<LauncherState>>, window: &LauncherWindow) {
    let mut st = state.borrow_mut();
    if let Some((selection, anchor, focus)) = st.marquee_snapshot.take() {
        st.selection = selection;
        st.anchor = anchor;
        st.focus = focus;
        st.refresh_rows(window);
    }
}

/// View position keyboard actions start from: the focused item
/// (callers pass `focus.or(anchor)`) when it still has a row, else
/// the first selected row in
/// VIEW order — the same pick Play/Edit and the sort reveal make.
/// The anchor can be gone while a multi-selection survives (the
/// anchored row was deleted, or a marquee selected rows without
/// anchoring); falling back to the smallest selected entry id
/// instead would start arrows/type-ahead/Space from a row further
/// down the sorted view than the first selected row the user sees.
fn focus_position(
    view_order: &[usize],
    selection: &BTreeSet<usize>,
    anchor: Option<usize>,
) -> Option<usize> {
    anchor
        .and_then(|a| view_order.iter().position(|&e| e == a))
        .or_else(|| view_order.iter().position(|e| selection.contains(e)))
}

/// `ListView` keyboard navigation (`lstHotKeys` has no KeyDown handler —
/// the grid's native arrow/space processing applies): plain arrows collapse
/// the selection onto the moved item, Shift extends/shrinks the range
/// between the anchor and the moved focused item, Ctrl moves only the
/// focused item. Focus and anchor are tracked apart (`focus`/`anchor`)
/// so repeated Shift+arrows keep extending from the focused end.
/// PageUp/PageDown step by the visible row count.
fn key_navigate(state: &Rc<RefCell<LauncherState>>, window: &LauncherWindow, key: i32, mods: i32) {
    // Arrow/Page/Home/End ends any live search, even clamped at
    // the edge with no visible move.
    state.borrow_mut().reset_type_ahead();
    let (new_row, ctrl, shift) = {
        let st = state.borrow();
        if st.view_order.is_empty() {
            return;
        }
        // Focus position = anchor, else first selected. With neither,
        // the desktop UI has no focused item yet: the first arrow press lands
        // ON row 0 (not row 1) — model that with `has_focus` below.
        let focus_pos = focus_position(&st.view_order, &st.selection, st.focus.or(st.anchor));
        let has_focus = focus_pos.is_some();
        let cur = focus_pos.unwrap_or(0) as i32;
        // Page step = visible rows (17px pitch — the desktop UI ListView
        // font-driven item height, same as command_list.slint).
        let page = (window.get_list_viewport_h() / LAUNCHER_ROW_H)
            .floor()
            .max(1.0) as i32;
        let len = st.view_order.len() as i32;
        let new = if !has_focus {
            // No focused item: arrows/Home land on row 0, End/Page on last.
            if key == 4 {
                0
            } else if key == 5 || matches!(key, 2 | 3) {
                len - 1
            } else {
                0
            }
        } else {
            match key {
                0 => cur - 1,
                1 => cur + 1,
                2 => cur - page,
                3 => cur + page,
                4 => 0,
                _ => len - 1,
            }
            .clamp(0, len - 1)
        };
        // `mods` bits 1=Ctrl 2=Shift (3=Ctrl+Shift): Shift wins over
        // Ctrl — comctl32 LISTVIEW_KeySelection extends the selection
        // from the anchor on Ctrl+Shift+nav instead of moving focus
        // only (same rule as the recorder's `navigate_key`).
        let shift = mods & 2 != 0;
        let ctrl = mods & 1 != 0 && !shift;
        (new, ctrl, shift)
    };
    window.set_scroll_request(new_row);
    if ctrl {
        // Focus-rect-only move: shift the focused item, leave the
        // selection AND the anchor alone — a following
        // Shift+arrow ranges from the original anchor through
        // this row, not from this row.
        let idx = state.borrow().view_order[new_row as usize];
        state.borrow_mut().focus = Some(idx);
        // No rows rebuild on this path, so push the focus-rect row
        // directly — it is the only visible sign the focus moved.
        window.set_focused_index(new_row);
        return;
    }
    if shift {
        // A missing/stale anchor (its row was deleted while the
        // selection survived) resolves to the focused row / first
        // selected row and is recorded, like the recorder's
        // `shift_anchor` — collapsing onto the target would lose
        // the surviving selection, and leaving it unset would
        // re-resolve from the row focus just moved to.
        let mut st = state.borrow_mut();
        let anchor_live = st.anchor.is_some_and(|a| st.view_order.contains(&a));
        if !anchor_live {
            st.anchor = st.focus.filter(|f| st.view_order.contains(f)).or_else(|| {
                st.view_order
                    .iter()
                    .copied()
                    .find(|id| st.selection.contains(id))
            });
        }
    }
    // `selection_changed` moves `focus` to the target row (the
    // range end Shift+arrow extends/shrinks from next press);
    // the anchor only moves on the plain path.
    selection_changed(state, window, new_row, false, shift);
}

/// Whether a type-ahead buffer is live (non-empty, within the 1s
/// incremental-search window) — only a live buffer lends script
/// context to the next key event's chars.
fn type_ahead_active(buf: &str, at: std::time::Instant) -> bool {
    !buf.is_empty() && at.elapsed() <= std::time::Duration::from_millis(1000)
}

/// `ListView` with `CheckBoxes=true`: Space toggles the focused item's
/// state image (`ItemChecked` -> `IsEnabled` setter). Space is never
/// a search character here — the Hotkey column text (`Ctrl+F9`,
/// `F10`) contains no space, unlike the command list's names — so
/// Space right after a type-ahead jump toggles the landed row
/// instead of extending the buffer into a needle that can never
/// match.
fn key_toggle(state: &Rc<RefCell<LauncherState>>, window: &LauncherWindow) {
    // The toggle is an intervening action: it ends any live search.
    state.borrow_mut().reset_type_ahead();
    let (pos, idx) = {
        let st = state.borrow();
        let pos = focus_position(&st.view_order, &st.selection, st.focus.or(st.anchor));
        let idx = pos.and_then(|p| st.view_order.get(p).copied());
        (pos, idx)
    };
    let (Some(pos), Some(idx)) = (pos, idx) else {
        return;
    };
    // Reveal the row being toggled, like arrow/type-ahead nav and
    // the recorder's command-list Space (comctl32
    // `LISTVIEW_KeySelection` EnsureVisible): wheel scrolling does
    // not move the focused row, so without this Space flipped a
    // checkbox far outside the viewport with no visible feedback.
    // Minimum-scroll, so a visible row does not move.
    window.set_scroll_request(pos as i32);
    // Read the enabled state from whichever table owns the row id —
    // live rows index the store, ghost rows index `ghosts` (the old
    // `entries().get(ghost_id)` always missed and read `true`).
    let enabled = {
        let st = state.borrow();
        let entries = st.runtime.entries();
        row_entry(&entries, &st.ghosts, idx)
            .map(|e| e.enabled)
            .unwrap_or(true)
    };
    let refusal = {
        let mut st = state.borrow_mut();
        toggle_row_enabled(&mut st, idx, !enabled)
    };
    state.borrow_mut().refresh_rows(window);
    if let Some(message) = refusal {
        show_chord_refusal_message(message);
    }
}

/// The chars of one key event that may feed the type-ahead
/// buffer, judged against the live prefix (empty when no search
/// is live). Control chars and the private-use strings Slint
/// emits for named keys never feed it, and neither does the
/// shared invisible set (soft hyphen, bidi marks, zero-width
/// format chars, tag chars, Hangul fillers, the braille blank,
/// stray variation selectors, ...) or any space (plain Space,
/// NBSP and the other Unicode spaces): the Hotkey column text
/// carries none of them, so a typed one could only poison the
/// prefix — every later visible char would extend a needle
/// that can never match until the 1s timeout. (Plain Space is
/// the checkbox-toggle key and normally never reaches here;
/// dropping it also covers a space inside a multi-char key
/// event.) Script-context spelling stays typeable, as on the
/// menu type-ahead: a variation selector after its base, a
/// filler or braille blank beside its script, a well-formed
/// flag tag sequence, and ZWNJ/ZWJ unconditionally (typed
/// between two letters, the following letter has not arrived
/// yet, so joining context cannot be judged here). Neighbours
/// are the live prefix plus this event's own chars.
fn type_ahead_chars(text: &str, live_prefix: &str) -> Vec<char> {
    let prefix: Vec<char> = live_prefix.chars().collect();
    let combined: Vec<char> = prefix.iter().copied().chain(text.chars()).collect();
    let keep_tag = openrecorder_engine::display_text::flag_tag_keep_mask(&combined);
    combined[prefix.len()..]
        .iter()
        .enumerate()
        .filter(|(off, c)| {
            let i = prefix.len() + off;
            !c.is_whitespace()
                && !c.is_control()
                && !matches!(
                    c,
                    '\u{e000}'..='\u{f8ff}'
                        | '\u{f0000}'..='\u{ffffd}'
                        | '\u{100000}'..='\u{10fffd}'
                )
                && (matches!(c, '\u{200c}' | '\u{200d}')
                    || keep_tag[i]
                    || !openrecorder_engine::display_text::escapes_in_context(
                        **c,
                        i.checked_sub(1).map(|j| combined[j]),
                        combined.get(i + 1).copied(),
                        true,
                    ))
        })
        .map(|(_, c)| *c)
        .collect()
}

/// `ListView` incremental search (type-ahead): printable chars build a
/// prefix buffer that resets after a pause, and each keystroke selects the
/// next row (wrapping, starting after the current item) whose Hotkey
/// column text (column 0 — the item text the desktop UI matches on) starts
/// with the buffer, case-insensitively. The Macro column is NOT
/// searched — matching the the desktop UI incremental-search behaviour.
/// Returns true when the key text was printable and consumed — Slint
/// only accepts the key event on true, so arrows/Space/Enter (which
/// arrive as PUA/control text) still reach the KeyBindings.
fn type_ahead(state: &Rc<RefCell<LauncherState>>, window: &LauncherWindow, text: &str) -> bool {
    let mut st = state.borrow_mut();
    // An expired buffer is no prefix at all: its chars must not
    // lend script context to this event, and it is cleared
    // below once a typeable char actually arrives.
    let live_prefix = if type_ahead_active(&st.type_buf, st.type_at) {
        st.type_buf.clone()
    } else {
        String::new()
    };
    let chars = type_ahead_chars(text, &live_prefix);
    if chars.is_empty() {
        // Nothing typeable arrived: fall through unconsumed
        // without touching the buffer or its timer, so an
        // invisible-only key neither starts a search nor
        // extends a live one.
        return false;
    }
    if st.view_order.is_empty() {
        return true;
    }
    if st.type_at.elapsed() > std::time::Duration::from_millis(1000) {
        st.type_buf.clear();
    }
    st.type_at = std::time::Instant::now();
    type_ahead_extend(&mut st.type_buf, &chars);
    let needle = st.type_buf.clone();
    let entries = st.runtime.entries();
    // Start searching AFTER the focused/anchored row, wrap around.
    // No anchor/selection stays `None`: the search then starts AT
    // the first row instead of after it.
    let cur = focus_position(&st.view_order, &st.selection, st.focus.or(st.anchor));
    let texts = type_ahead_texts(&entries, &st.ghosts, &st.view_order);
    if let Some(row) = type_ahead_target(&texts, &needle, cur) {
        drop(st);
        window.set_scroll_request(row as i32);
        selection_changed(state, window, row as i32, false, false);
    }
    true
}

/// Fold typed chars into the type-ahead buffer. Every char counts —
/// a key event can carry several (IME commit, dead-key composition),
/// and taking only the first silently searched a shorter prefix than
/// the user typed. Each char is folded in full
/// ([`fold_launcher_text`]): truncating a
/// multi-char lowercase expansion (e.g. 'İ' -> "i̇") to its first
/// char made the needle match rows it should not ("I..."), and a
/// fold-only variant (`ſ`, `ı`) must search as its regular letter
/// (`s`, `i`) like the sort keys do. A run of
/// the same char restarts the search so "sss" cycles S-items (the
/// desktop UI incremental-search behaviour). A space never enters
/// the buffer (no Hotkey text contains one; it is the toggle key)
/// — `type_ahead_chars` already drops it, this is defensive.
fn type_ahead_extend(buf: &mut String, chars: &[char]) {
    for &c in chars {
        if c == ' ' {
            continue;
        }
        let lc = fold_launcher_text(&c.to_string());
        // A buffer that is only repetitions of this same folded
        // unit restarts (cycle), whether the unit is one char
        // (`s`) or a decomposed letter (`é` -> `e` + combining
        // acute): judging by single chars alone made the second
        // `é` extend to a two-letter needle that matches nothing
        // instead of cycling like its plain-letter peers.
        if !buf.is_empty()
            && !lc.is_empty()
            && buf.len() % lc.len() == 0
            && buf
                .as_bytes()
                .chunks(lc.len())
                .all(|chunk| chunk == lc.as_bytes())
        {
            buf.clear();
        }
        buf.push_str(&lc);
    }
}

/// Hotkey column texts in view (display/sorted) order — the rows
/// incremental search walks. Ghost rows match on their snapshot's
/// stale hotkey text and disabled (unchecked) rows still match:
/// incremental search reads the item text verbatim, and the
/// checkbox state does not disable the item. Hidden orphans have
/// no row in `view_order`, so they never match.
fn type_ahead_texts(
    entries: &[HotkeyEntry],
    ghosts: &[HotkeyEntry],
    view_order: &[usize],
) -> Vec<String> {
    view_order
        .iter()
        .map(|&id| {
            row_entry(entries, ghosts, id)
                .map(|e| e.hotkey_display())
                .unwrap_or_default()
        })
        .collect()
}

/// Pure type-ahead target over the Hotkey column texts: the next row
/// after `cur` (wrapping) whose text starts with `needle`,
/// case-insensitively. Extending the buffer ("c" -> "ct") stays on
/// `cur` while it still matches — searching after it on every
/// keystroke ping-pongs between same-prefix rows ("Ctrl+F9" /
/// "Ctrl+F10") and never settles. A fresh or same-char-restarted
/// buffer (one char) still cycles. `cur: None` (nothing
/// focused/selected) starts AT the first row — defaulting to row 0
/// and searching after it skipped a matching first row until
/// wrap-around. Same rule as the command list.
fn type_ahead_target(texts: &[String], needle: &str, cur: Option<usize>) -> Option<usize> {
    let n = texts.len();
    if n == 0 {
        return None;
    }
    let cur = cur.filter(|&c| c < n);
    // Fold the needle here too (idempotent on the buffer
    // `type_ahead_extend` built) so the pure target is
    // case-insensitive however the caller spelled it.
    let needle = fold_launcher_text(needle);
    // Extended means more than one typed unit, not more than one
    // char: a decomposed letter (`e` + combining acute) or the
    // `İ` expansion (`i` + combining dot) is a single unit and
    // must cycle like a plain letter instead of staying put.
    if openrecorder_ui::menu_nav::type_ahead_is_extended(&needle) {
        if let Some(cur) = cur {
            if fold_launcher_text(&texts[cur]).starts_with(&needle) {
                return Some(cur);
            }
        }
    }
    let start = cur.map(|c| c + 1).unwrap_or(0);
    (0..n)
        .map(|off| (start + off) % n)
        .find(|&row| fold_launcher_text(&texts[row]).starts_with(&needle))
}

/// `lstHotKeys_ItemChecked` -> `MacroHotkey.IsEnabled` for row id `idx`
/// — a live store index or a ghost row id. Ghost rows flip BOTH the
/// bin-side snapshot (display) and the runtime ghost (OS chord +
/// dispatch), like C#'s `IsEnabled` setter on the orphaned
/// `MacroHotkey`. Before this, `set_enabled(ghost_id)` missed the
/// store lookup and the checkbox silently reverted. Returns the
/// refusal text when enabling was refused (the entry stays
/// disabled; the caller
/// refreshes so the checkbox reverts, then shows the refusal text):
/// a duplicate chord ([`launcher_dialogs::DUPLICATE_CHORD_MESSAGE`])
/// or the main window's Record / Step-by-step chord
/// ([`main_hotkey_conflict`], checked against the shared settings
/// as currently persisted so a chord changed in the recorder since
/// the launcher started is honoured — the runtime backstop uses
/// its engine snapshot).
fn toggle_row_enabled(st: &mut LauncherState, idx: usize, enabled: bool) -> Option<&'static str> {
    if enabled {
        let chord = if is_ghost_row(idx) {
            st.ghosts
                .get(idx - GHOST_ROW_ID_BASE)
                .filter(|g| !g.enabled)
                .map(|g| (g.vk, g.modifier))
        } else {
            st.runtime
                .entries()
                .get(idx)
                .filter(|e| !e.enabled)
                .map(|e| (e.vk, e.modifier))
        };
        if let Some((vk, modifier)) = chord {
            if let Some(message) =
                main_hotkey_conflict(vk, modifier, &openrecorder_engine::load_settings())
            {
                return Some(message);
            }
        }
    }
    let accepted = if is_ghost_row(idx) {
        let slot = idx - GHOST_ROW_ID_BASE;
        // The runtime ghost is keyed by the row id (`ListViewItem.Tag`
        // identity) — chord fields can alias between ghost rows.
        if st.ghosts.get(slot).is_some() {
            let accepted = st.runtime.set_ghost_enabled(idx, enabled);
            if accepted {
                if let Some(g) = st.ghosts.get_mut(slot) {
                    g.enabled = enabled;
                }
            }
            accepted
        } else {
            true
        }
    } else {
        st.runtime.set_enabled(idx, enabled)
    };
    if accepted {
        None
    } else {
        // The runtime refused: a duplicate chord, or its engine
        // snapshot still holds a Record / Step-by-step chord the
        // persisted settings have since moved off — name that
        // conflict when the snapshot sees one.
        let chord = if is_ghost_row(idx) {
            st.ghosts
                .get(idx - GHOST_ROW_ID_BASE)
                .map(|g| (g.vk, g.modifier))
        } else {
            st.runtime.entries().get(idx).map(|e| (e.vk, e.modifier))
        };
        Some(
            chord
                .and_then(|(vk, modifier)| {
                    main_hotkey_conflict(vk, modifier, &st.runtime.engine_settings())
                })
                .unwrap_or(launcher_dialogs::DUPLICATE_CHORD_MESSAGE),
        )
    }
}

/// Chord-refusal notice for the enable checkbox — same
/// single-arg MessageBox shape as the edit dialog's rejections.
fn show_chord_refusal_message(message: &str) {
    openrecorder_ui::dialog_shell::native_message_box(
        "",
        message,
        openrecorder_ui::dialog_shell::NativeMessageIcon::None,
        openrecorder_ui::dialog_shell::NativeMessageButtons::Ok,
    );
}

/// View position of row id `id`, as the Slint `scroll-request`
/// row index — `None` when the id has no row (hidden orphan, or a
/// stale id after a delete).
fn view_position_of(view_order: &[usize], id: usize) -> Option<i32> {
    view_order
        .iter()
        .position(|&v| v == id)
        .and_then(|pos| i32::try_from(pos).ok())
}

/// Reveal row id `id` with the minimum scroll (the Slint
/// `scroll-request` handler's EnsureVisible). New entries append
/// at the END of the view even under an active sort, so selecting
/// a just-added row (file drop, New-hotkey OK) leaves it below the
/// viewport whenever the list is longer than the window — the
/// selection then acts on a row the user cannot see. Call AFTER
/// `refresh_rows` so the rows model already includes the new row
/// (the handler bounds-checks against its length).
fn scroll_to_row_id(window: &LauncherWindow, view_order: &[usize], id: usize) {
    if let Some(row) = view_position_of(view_order, id) {
        window.set_scroll_request(row);
    }
}

/// Row id a re-sort should reveal: the focused item (callers pass
/// `focus.or(anchor)`) when it still has a row, else the first
/// selected row in VIEW order, else
/// `None` (nothing selected — keep the viewport where the user left
/// it). Selection/anchor are entry ids, so they survive the sort,
/// but their view positions move: without a reveal the selected row
/// can land outside the viewport and Edit/Delete/Play/Space then act
/// on a row the user cannot see. The reveal is minimum-scroll
/// (`scroll_to_row_id`), so a selection that stays visible does not
/// move the viewport at all.
fn sort_reveal_target(
    view_order: &[usize],
    selection: &BTreeSet<usize>,
    anchor: Option<usize>,
) -> Option<usize> {
    anchor
        .filter(|&a| view_order.contains(&a))
        .or_else(|| view_order.iter().copied().find(|id| selection.contains(id)))
}

/// Every focused/selected row as `(view row, id)`, in view order.
/// The delete/shrink reveals examine ALL of these, not just
/// [`sort_reveal_target`]'s single pick: an anchor the user had
/// scrolled away from (or one still visible) must not mask a
/// selected survivor the operation itself just hid. Each
/// candidate still has to pass that operation's
/// hid-it-itself guard, so a row already scrolled away from is
/// never yanked back.
fn reveal_candidates<'a>(
    view_order: &'a [usize],
    selection: &'a BTreeSet<usize>,
    anchor: Option<usize>,
) -> impl Iterator<Item = (usize, usize)> + 'a {
    view_order
        .iter()
        .enumerate()
        .filter(move |(_, id)| Some(**id) == anchor || selection.contains(id))
        .map(|(row, &id)| (row, id))
}

/// Row pitch of the launcher list (mirrors `row-h` in
/// launcher_window.slint; also the PageUp/PageDown step basis).
const LAUNCHER_ROW_H: f32 = 17.0;

/// Row id a viewport SHRINK should reveal, or `None` to leave the
/// scroll position alone. Shrinking the window keeps the scroll
/// offset, so a focused/selected row near the viewport bottom is
/// cut off and Edit/Delete/Play/Space then act on a row the user
/// cannot see (same invisible-selection trap the re-sort reveal
/// fixed). Reveal only when the shrink itself hid the row: it was
/// (at least partly) visible at `old_h` and is no longer fully
/// visible at `new_h`, given the current `scroll_y`. A row the
/// user had already scrolled away from stays put — resizing must
/// not fight a manual scroll — and a row that stays fully visible
/// needs no scroll at all. Every focused/selected row is a
/// candidate ([`reveal_candidates`]): an anchor still visible, or
/// scrolled away from, must not mask a selected row the shrink
/// clipped. When several candidates were clipped, the bottommost
/// is revealed — its bottom-align keeps the ones above it visible
/// too (when they fit the shrunken viewport).
///
/// A span wider than the shrunken viewport cannot all be shown,
/// and bottom-aligning its bottommost candidate would scroll the
/// anchor (the focused row Space and the next arrow act on) off
/// the top — the same invisible-target trap, traded for the
/// selection's far end. So an anchor that was visible before the
/// shrink bounds the reveal: the bottommost clipped candidate
/// whose bottom-align does not reduce the anchor's visible extent
/// wins (the whole span when it fits, the nearest reachable part
/// of it when it does not), and if no clipped candidate can be
/// shown without hiding the anchor, the scroll stays put and the
/// anchor stays visible. An anchor already scrolled away from
/// bounds nothing. The reveal itself is minimum-scroll
/// (`scroll_to_row_id`), pinning the row to the viewport bottom
/// for the rest of a drag-shrink.
fn resize_reveal_target(
    view_order: &[usize],
    selection: &BTreeSet<usize>,
    anchor: Option<usize>,
    old_h: f32,
    new_h: f32,
    scroll_y: f32,
) -> Option<usize> {
    // Sub-pixel height jitter is not a shrink (the tick keeps its
    // baseline then, so a slow drag still accumulates past this).
    if !(new_h < old_h - 0.5) {
        return None;
    }
    let clipped: Vec<(usize, usize)> = reveal_candidates(view_order, selection, anchor)
        .filter(|&(row, _)| {
            let row_top = row as f32 * LAUNCHER_ROW_H;
            let row_bottom = row_top + LAUNCHER_ROW_H;
            let was_visible = row_bottom > scroll_y + 0.5 && row_top < scroll_y + old_h - 0.5;
            let now_clipped = row_bottom > scroll_y + new_h + 0.5;
            was_visible && now_clipped
        })
        .collect();
    // Furthest scroll the reveal may take without reducing the
    // anchor's visible extent: scrolling down to the anchor's top
    // keeps a fully visible anchor fully visible (top-aligned);
    // an anchor already partly clipped at the top loses visible
    // extent to any downward scroll, so the bound is the current
    // offset. No bound when the anchor had no row or was already
    // scrolled away from before the shrink.
    let anchor_bound = anchor
        .and_then(|a| view_order.iter().position(|&id| id == a))
        .filter(|&row| {
            let row_top = row as f32 * LAUNCHER_ROW_H;
            row_top + LAUNCHER_ROW_H > scroll_y + 0.5 && row_top < scroll_y + old_h - 0.5
        })
        .map(|row| {
            let row_top = row as f32 * LAUNCHER_ROW_H;
            (row_top.max(scroll_y), row_top)
        });
    let Some((bound, anchor_top)) = anchor_bound else {
        return clipped.last().map(|&(_, id)| id);
    };
    // Bottommost clipped candidate whose bottom-align stays
    // within the bound and still reaches the anchor: a candidate
    // above the anchor bottom-aligns above it, which only keeps
    // the anchor in view while the viewport is at least a row
    // tall (then the anchor is itself clipped and bottommost).
    // The anchor itself, when clipped, always qualifies while a
    // row fits the viewport; a viewport shorter than one row can
    // show no candidate fully, so reveal the clipped anchor
    // partly rather than a selection end fully hiding it.
    clipped
        .iter()
        .rev()
        .find(|&&(row, _)| {
            let scroll = (row as f32 + 1.0) * LAUNCHER_ROW_H - new_h;
            scroll <= bound + 0.5 && anchor_top < scroll + new_h - 0.5
        })
        .map(|&(_, id)| id)
        .or_else(|| {
            clipped
                .iter()
                .find(|&&(_, id)| Some(id) == anchor)
                .map(|&(_, id)| id)
        })
}

/// Row id a DELETE should reveal, or `None` to leave the scroll
/// position alone. Deleting rows shifts every surviving row below
/// them up while the scroll offset stays put, so a focused/selected
/// survivor near the viewport top (the anchor when it was not itself
/// selected, or a ghost-converted selection) can slide above the
/// viewport — Edit/Delete/Play/Space then act on a row the user
/// cannot see, the same trap the re-sort/shrink reveals fixed.
/// Reveal only when the delete itself hid the row: it shifted up
/// (a removed row sat at/above it), was (at least partly) visible
/// before, and is clipped at the viewport top after. A row the
/// user had already scrolled away from — or had left partly
/// clipped at the top, with the delete only removing rows below
/// it — stays put: deleting must not fight a manual scroll.
/// Every focused/selected row is a candidate
/// ([`reveal_candidates`]): an anchor scrolled away from, or
/// still visible after shifting, must not mask a selected
/// survivor (ghost-converted or not) the delete hid. When
/// several candidates were hidden, the topmost is revealed — its
/// top-align brings the ones below it back into view too (they
/// were all visible before, so they fit the same viewport —
/// apart from partly clipped edge rows, whose span can exceed
/// it). As with the shrink reveal, an anchor visible before the
/// delete bounds the reveal: top-aligning a hidden candidate
/// must not scroll the focused row off the viewport bottom, so
/// the topmost hidden candidate whose top-align keeps the anchor
/// visible wins, and if none can, the scroll stays put. An
/// anchor already scrolled away from bounds nothing.
/// `deleted_positions` are the view positions actually removed,
/// descending (the delete loop's order; a partial delete passes
/// only the processed prefix, an aborted one none at all).
///
/// Failing that, a delete that shrinks the content past the scroll
/// offset strands the viewport beyond the last row (the Flickable
/// does not clamp `content-y` when the content shrinks): reveal the
/// first row at/past the maximum scroll offset, whose
/// minimum-scroll EnsureVisible clamps the viewport back to the
/// content bottom. Manual scrolling cannot pass that maximum, so
/// the clamp never fights the user. The reveal itself is
/// minimum-scroll (`scroll_to_row_id`).
fn delete_reveal_target(
    view_order: &[usize],
    selection: &BTreeSet<usize>,
    anchor: Option<usize>,
    deleted_positions: &[usize],
    scroll_y: f32,
    viewport_h: f32,
) -> Option<usize> {
    // Nothing removed (aborted delete), nothing left, or no laid-out
    // viewport yet (`list-viewport-h` is list height minus the 21px
    // header, so pre-layout it is negative; NaN fails the comparison
    // too): the delete hid nothing, leave the scroll alone.
    if view_order.is_empty() || deleted_positions.is_empty() || !(viewport_h > 0.5) {
        return None;
    }
    // Pre-delete view position of a surviving row: each removed
    // row at/above it pushed it one row up. Deleted positions are
    // descending, so walk them ascending; a removed row below
    // the survivor never counts (positions are distinct rows).
    let before_of = |row: usize| {
        let mut before = row;
        for &pos in deleted_positions.iter().rev() {
            if pos <= before {
                before += 1;
            }
        }
        before
    };
    // Candidates the delete itself hid, in view order (topmost
    // first).
    let hidden: Vec<(usize, usize)> = reveal_candidates(view_order, selection, anchor)
        .filter(|&(row, _)| {
            let before = before_of(row);
            let before_top = before as f32 * LAUNCHER_ROW_H;
            let was_visible = before_top + LAUNCHER_ROW_H > scroll_y + 0.5
                && before_top < scroll_y + viewport_h - 0.5;
            let now_clipped_top = row as f32 * LAUNCHER_ROW_H < scroll_y - 0.5;
            // `before > row`: the delete actually shifted this row up.
            // Without it, a row already partly clipped at the top would
            // be revealed by a delete that only removed rows below it.
            before > row && was_visible && now_clipped_top
        })
        .collect();
    if !hidden.is_empty() {
        // Least scroll the reveal may take without pushing the
        // anchor off the viewport bottom: top-aligning at or
        // below `anchor_bottom - viewport_h` keeps the anchor
        // fully visible. Only an anchor visible before the delete
        // bounds the reveal; a scrolled-away anchor bounds
        // nothing. (An anchor the delete itself hid is a hidden
        // candidate and satisfies the bound while a row fits the
        // viewport; shorter than one row, reveal it partly rather
        // than a selection end fully hiding it.)
        let anchor_bound = anchor
            .and_then(|a| view_order.iter().position(|&id| id == a))
            .filter(|&row| {
                let before_top = before_of(row) as f32 * LAUNCHER_ROW_H;
                before_top + LAUNCHER_ROW_H > scroll_y + 0.5
                    && before_top < scroll_y + viewport_h - 0.5
            })
            .map(|row| {
                let row_bottom = (row as f32 + 1.0) * LAUNCHER_ROW_H;
                (row_bottom - viewport_h, row_bottom)
            });
        let Some((bound, anchor_bottom)) = anchor_bound else {
            return hidden.first().map(|&(_, id)| id);
        };
        // Topmost hidden candidate whose top-align stays within
        // the bound and does not pass the anchor: a candidate
        // below the anchor top-aligns below it, which only keeps
        // the anchor in view while the viewport is at least a
        // row tall (then the anchor is itself hidden and
        // topmost).
        let target = hidden
            .iter()
            .find(|&&(row, _)| {
                let scroll = row as f32 * LAUNCHER_ROW_H;
                scroll >= bound - 0.5 && anchor_bottom > scroll + 0.5
            })
            .map(|&(_, id)| id)
            .or_else(|| {
                hidden
                    .iter()
                    .find(|&&(_, id)| Some(id) == anchor)
                    .map(|&(_, id)| id)
            });
        if target.is_some() {
            return target;
        }
        // No hidden candidate fits alongside the anchor: fall
        // through to the stranded-viewport clamp below, which
        // only scrolls back to the content bottom and keeps the
        // (unhidden) anchor in view.
    }
    let content_h = view_order.len() as f32 * LAUNCHER_ROW_H;
    let max_scroll = (content_h - viewport_h).max(0.0);
    if scroll_y > max_scroll + 0.5 {
        let row = ((max_scroll / LAUNCHER_ROW_H).ceil() as usize).min(view_order.len() - 1);
        return Some(view_order[row]);
    }
    None
}

/// OS file drop onto the launcher: add an entry (no hotkey yet, like
/// `btnNew_Click`'s blank entry with the path filled in) for every
/// dropped `.mcr` that is not already listed; everything not added is
/// named in a notice. Refused while an edit/settings dialog is modal
/// (the owner is disabled — the drop must not mutate under it).
/// Persistence follows the existing add path: entries save on exit
/// (`SaveHotkeysToRegistry`), not per-add.
fn handle_launcher_file_drop(
    state: &Rc<RefCell<LauncherState>>,
    window: &LauncherWindow,
    paths: Vec<std::path::PathBuf>,
    overflow: usize,
) {
    let notice = |text: String| {
        openrecorder_ui::dialog_shell::message_dialog()
            .set_title("OpenMacroRecorder")
            .set_level(rfd::MessageLevel::Warning)
            .set_description(text)
            .show();
    };
    if state.borrow().dialog_open {
        notice("Close the open dialog before dropping macro files onto the launcher.".to_string());
        return;
    }
    let existing: Vec<std::path::PathBuf> = state
        .borrow()
        .runtime
        .entries()
        .into_iter()
        .map(|e| e.path)
        .collect();
    let mut plan = openrecorder_ui::file_drop::plan_launcher_drop(&paths, &existing);
    if let Some(notice) = openrecorder_ui::file_drop::overflow_notice(overflow) {
        plan.notices.push(notice);
    }
    if !plan.add.is_empty() {
        let mut st = state.borrow_mut();
        let mut added = Vec::new();
        for path in &plan.add {
            // Verbatim, non-UTF-8 names included: the entry store
            // is `PathBuf`-typed and replays the file dropped.
            let entry = HotkeyEntry {
                path: path.clone(),
                ..HotkeyEntry::default()
            };
            added.push(st.runtime.add_entry(entry));
        }
        st.reset_type_ahead();
        // Select the new rows so the drop's effect is visible (and
        // Edit/Delete act on them immediately) — and scroll the
        // first one into view: appended rows land below the
        // viewport on a long list, where a selection alone shows
        // nothing.
        let first_added = added.first().copied();
        st.selection = added.into_iter().collect();
        st.anchor = st.selection.iter().next().copied();
        st.focus = st.anchor;
        st.refresh_rows(window);
        if let Some(id) = first_added {
            scroll_to_row_id(window, &st.view_order, id);
        }
    }
    if !plan.notices.is_empty() {
        notice(openrecorder_ui::file_drop::notices_text(&plan.notices));
    }
}

/// `btnDelete_Click`: one "Are you sure?" confirm for the whole
/// selection, then `HotkeyCollection.RemoveAt(val.Index)` per selected
/// `ListViewItem` iterated BACKWARDS. `val.Index` is the position in
/// the (possibly sorted) ListView — NOT the entry index — so under a
/// non-default sort C# deletes whichever entries sit at those INSERTION
/// positions. Replicated bug-for-bug: descending view positions keep
/// the insertion indices valid as rows are removed.
fn delete_selected(state: &Rc<RefCell<LauncherState>>, window: &LauncherWindow) {
    // The confirm dialog intervenes even when the user cancels.
    state.borrow_mut().reset_type_ahead();
    let positions: Vec<usize> = {
        let st = state.borrow();
        let mut v: Vec<usize> = st
            .selection
            .iter()
            .filter_map(|e| st.view_order.iter().position(|x| x == e))
            .collect();
        v.sort_unstable_by(|a, b| b.cmp(a));
        v
    };
    if positions.is_empty() {
        return;
    }
    // `MessageBox.Show("Are you sure?", "Confirm", YesNo, Question)` —
    // exact Question icon on Windows via `native_message_box` (rfd
    // has no Question level, UI-10/H13). The modal loop runs nested
    // on macOS — mark the owner modal so a second Delete keypress
    // can't stack another confirm.
    state.borrow_mut().dialog_open = true;
    // rfd's modal loop is panic-capable: an unwind must not latch
    // `dialog_open` (every owner handler early-returns on it) — reset
    // before resuming so `guard_ui_action`'s ExceptionForm still leaves
    // a usable window.
    let confirmed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        openrecorder_ui::dialog_shell::native_message_box(
            "Confirm",
            "Are you sure?",
            openrecorder_ui::dialog_shell::NativeMessageIcon::Question,
            openrecorder_ui::dialog_shell::NativeMessageButtons::YesNo,
        )
    }));
    state.borrow_mut().dialog_open = false;
    let confirmed = match confirmed {
        Ok(v) => v,
        Err(payload) => std::panic::resume_unwind(payload),
    };
    if confirmed != openrecorder_ui::dialog_shell::NativeMessageResult::Yes {
        return;
    }
    let mut st = state.borrow_mut();
    // `LauncherRuntime` is cheaply cloneable (shared inner) — clone it
    // so the field destructure below can mutably borrow the view state
    // for the whole loop.
    let runtime = st.runtime.clone();
    let mut store_len = st.runtime.entries().len();
    let LauncherState {
        view_order,
        hidden,
        ghosts,
        selection,
        anchor,
        focus,
        ..
    } = &mut *st;
    // `HotkeyCollection.RemoveAt(val.Index)` throws
    // ArgumentOutOfRangeException on the FIRST out-of-range view
    // position (ghost rows can push `view_order` past the store
    // length) — unhandled, it surfaces through the exception path and
    // the REMAINING selected items are NOT deleted that click.
    let mut remove_out_of_range = false;
    // View positions actually removed (descending, like `positions`)
    // — the reveal below must only count rows this delete took.
    let mut deleted_positions: Vec<usize> = Vec::new();
    for &pos in &positions {
        // `HotkeyCollection.RemoveAt(val.Index)`: `val.Index` is the
        // ListView ROW index, used directly as a HotkeyCollection index
        // — under a non-default sort this removes whichever entry sits
        // at that insertion position (the documented C# bug, kept
        // bug-for-bug; positions are descending view rows).
        //
        // Snapshot the doomed store entry BEFORE removal — it is the
        // `Tag` of whichever ListViewItem survives as a ghost row.
        let deleted = runtime.entries().get(pos).cloned();
        let Some(deleted) = deleted else {
            // Abort the whole delete like the specified throw — entries
            // already removed above stay removed (the specified partial
            // progress too); the rest of `positions` is skipped.
            remove_out_of_range = true;
            break;
        };
        // The row actually removed (`Items.Remove(val)`) — when it is
        // a ghost row, its orphan loses its last reference and the
        // runtime must free its chord (see `remove_ghost`); captured
        // before the remap rewrites `view_order`.
        let victim = view_order.get(pos).copied();
        let after = store_len.saturating_sub(1);
        // View-side remap runs FIRST: it decides whether a ghost row is
        // created and returns its id, which the runtime needs for the
        // playing-index remap inside `remove_entry_remap`.
        let ghost_row = apply_delete_remap(
            view_order,
            hidden,
            ghosts,
            selection,
            anchor,
            focus,
            pos,
            after,
            Some(&deleted),
        );
        runtime.remove_entry_remap(pos, ghost_row);
        // Deleting a ghost row frees its orphan's chord (and purges
        // its queued presses) — after `remove_entry_remap`, so a
        // same-chord ghost/entry created by THIS delete is seen as
        // the chord's new holder and not torn down. The bin-side
        // snapshot slot stays (other ghost ids index into it); only
        // the view row is gone.
        if let Some(victim) = victim.filter(|&v| is_ghost_row(v)) {
            runtime.remove_ghost(victim);
        }
        store_len = after;
        deleted_positions.push(pos);
    }
    st.refresh_rows(window);
    // Surviving rows shifted up under a fixed scroll offset: reveal
    // the focused/selected survivor this delete hid above the
    // viewport (or clamp a viewport stranded past the shrunken
    // content) — minimum scroll, and a row already scrolled away
    // from is left alone (`delete_reveal_target`).
    if let Some(id) = delete_reveal_target(
        &st.view_order,
        &st.selection,
        st.focus.or(st.anchor),
        &deleted_positions,
        window.get_list_scroll_y(),
        window.get_list_viewport_h(),
    ) {
        scroll_to_row_id(window, &st.view_order, id);
    }
    if remove_out_of_range {
        // Surface the specified `ArgumentOutOfRangeException` through the same
        // ExceptionForm path as the other fatal errors — its close
        // quits the event loop, matching the specified process exit after an
        // unhandled `btnDelete_Click` exception.
        openrecorder_ui::dialog_shell::show_exception_dialog_in_loop(
            "System.ArgumentOutOfRangeException: Index was out of range. \
             Must be non-negative and less than the size of the collection.",
        );
    }
}

/// One `btnDelete_Click` iteration's index bookkeeping
/// (`HotkeyCollection.RemoveAt(val.Index)` + `Items.Remove(val)`),
/// factored out for unit tests. Runs BEFORE the store removal so the
/// ghost-row id it allocates can be handed to
/// [`LauncherRuntime::remove_entry_remap`]; `deleted` is the store
/// entry `RemoveAt(pos)` is about to drop (`None` only in tests — the
/// caller aborts the whole delete on an out-of-range `pos` like the
/// `RemoveAt` throw, so `apply_delete_remap` never sees it).
///
/// `pos` is BOTH the store index removed from the collection (the specified
/// `val.Index` bug — a view position used as a collection index) AND
/// the view position whose `ListViewItem` is removed. `view_order[pos]`
/// is the entry id of that removed row: when it differs from `pos`,
/// the entry survives in the store with no `ListViewItem` — C# leaves
/// that `MacroHotkey` invisible (still holding its OS registration)
/// until process restart, so its post-shift index goes into `hidden`
/// and `refresh_rows`/re-sorts keep it hidden for the session.
///
/// GHOST ROWS: `Items.Remove(val)` drops ONLY the clicked item — any
/// OTHER `ListViewItem` whose `Tag` is the deleted `MacroHotkey` (a
/// `view_order` slot still holding live id `pos`) stays VISIBLE with
/// its stale text and replayable via the orphaned object until restart.
/// The store-index shift can't represent that (the id `pos` would
/// collide with the entry shifting into the slot), so the surviving
/// row's id is replaced by `GHOST_ROW_ID_BASE + ghosts.len()` and the
/// entry snapshot pushed onto `ghosts` BEFORE the shift — ghost ids
/// are immune to it. Returns the ghost row id for the runtime's
/// playing-index remap, or `None`.
///
/// `selection`/`anchor` hold row ids and get the same store-index
/// shift (ghost ids exempt). `Items.Remove(val)` deselects the
/// removed item, so the removed row's id `victim` leaves the
/// selection/anchor; an anchor on a removed row becomes `None` (focus
/// then falls back to the selection via `key_navigate`/`type_ahead`).
/// A selected/anchored GHOST-bound row keeps its state under the new
/// ghost id. `store_len` is the entry count AFTER `remove_entry` — a
/// stale `victim >= store_len` (a row still pointing at an entry an
/// earlier iteration already deleted) is not an orphan.
#[allow(clippy::too_many_arguments)]
fn apply_delete_remap(
    view_order: &mut Vec<usize>,
    hidden: &mut BTreeSet<usize>,
    ghosts: &mut Vec<HotkeyEntry>,
    selection: &mut BTreeSet<usize>,
    anchor: &mut Option<usize>,
    focus: &mut Option<usize>,
    pos: usize,
    store_len: usize,
    deleted: Option<&HotkeyEntry>,
) -> Option<usize> {
    debug_assert!(pos < view_order.len());
    // `val` — the ListViewItem at view position `pos` — wraps row id
    // `view_order[pos]`, captured BEFORE the store-index shift.
    let victim = view_order[pos];
    view_order.remove(pos);
    // The surviving item tagged with the deleted `MacroHotkey` (live id
    // `pos` at some other view position) becomes a ghost row. Identity
    // deletes (`victim == pos`) remove that item too — no ghost.
    let mut ghost_row = None;
    if let Some(entry) = deleted {
        if let Some(j) = view_order.iter().position(|&v| v == pos) {
            let id = GHOST_ROW_ID_BASE + ghosts.len();
            ghosts.push(entry.clone());
            view_order[j] = id;
            ghost_row = Some(id);
        }
    }
    for i in view_order.iter_mut() {
        if *i < GHOST_ROW_ID_BASE && *i > pos {
            *i -= 1;
        }
    }
    // Same store-index shift for the hidden set: the deleted slot drops
    // out (a later delete CAN remove an orphan for real — `RemoveAt`
    // doesn't care whether the entry had a row), survivors above it
    // move down.
    *hidden = hidden
        .iter()
        .filter_map(|&h| {
            if h == pos {
                None
            } else if h > pos {
                Some(h - 1)
            } else {
                Some(h)
            }
        })
        .collect();
    // The removed row's id `victim` leaves the selection (C#
    // `Items.Remove` deselects it); the deleted store id `pos` either
    // becomes the ghost id (the row survives selected) or leaves too.
    // Live ids above `pos` shift down; ghost ids never move.
    let mut next_selection = BTreeSet::new();
    for &i in selection.iter() {
        if i == victim {
            continue;
        }
        if i == pos {
            match ghost_row {
                Some(g) => {
                    next_selection.insert(g);
                }
                None => {}
            }
        } else if i < GHOST_ROW_ID_BASE && i > pos {
            next_selection.insert(i - 1);
        } else {
            next_selection.insert(i);
        }
    }
    *selection = next_selection;
    // Anchor and focus remap identically: the removed row's id
    // leaves, the deleted store id follows its ghost row (or
    // leaves), live ids above the deleted slot shift down.
    let remap_id = |id: Option<usize>| {
        id.and_then(|a| {
            if a == victim {
                None
            } else if a == pos {
                ghost_row
            } else if a < GHOST_ROW_ID_BASE && a > pos {
                Some(a - 1)
            } else {
                Some(a)
            }
        })
    };
    *anchor = remap_id(*anchor);
    *focus = remap_id(*focus);
    // The row at view position `pos` lost its ListViewItem. If its entry
    // isn't the store entry just deleted (`victim != pos`), is a live
    // store id, and still exists in the store (`victim' < store_len`),
    // the entry is now an orphan — record its POST-shift index so
    // refresh/sort keep it hidden until restart, like C#.
    if victim != pos && victim < GHOST_ROW_ID_BASE {
        let orphan = if victim > pos { victim - 1 } else { victim };
        if orphan < store_len {
            hidden.insert(orphan);
        }
    }
    ghost_row
}

/// `EditHotkeyForm`/`SettingsForm` `ShowDialog` open transition:
/// latch `dialog_open` (the in-process owner freeze) AND disable
/// the launcher window at the OS level — `EnableWindow(FALSE)` on
/// Windows, dim overlay on macOS, no-op on Linux (the X11 modal
/// transient is applied per dialog after `show()`); see
/// `dialog_shell::launcher_owner_disable_acquire`. Every open must
/// pair with [`launcher_dialog_closed`] on all close paths.
fn launcher_dialog_opened(state: &RefCell<LauncherState>) {
    let mut st = state.borrow_mut();
    st.dialog_open = true;
    st.reset_type_ahead();
    drop(st);
    openrecorder_ui::dialog_shell::launcher_owner_disable_acquire();
}

/// Close counterpart of [`launcher_dialog_opened`] — clears
/// `dialog_open` BEFORE the caller hides the form (a `hide` panic
/// must not latch either flag) and re-enables the launcher window.
/// Saturating, so panic-recovery paths may call it after an inner
/// close already did.
fn launcher_dialog_closed(state: &RefCell<LauncherState>) {
    let mut st = state.borrow_mut();
    st.dialog_open = false;
    st.reset_type_ahead();
    drop(st);
    openrecorder_ui::dialog_shell::launcher_owner_disable_release();
}

/// `btnNew_Click`'s / `lstHotKeys_DoubleClick`'s `OpenForEditing` ->
/// `EditHotkeyForm.ShowDialog`. `is_new` marks the `btnNew_Click` path:
/// C# removes the just-added `MacroHotkey` when the dialog result isn't
/// OK — Cancel AND the window's X button both count (ShowDialog X =
/// Cancel).
fn open_edit_dialog(
    state: &Rc<RefCell<LauncherState>>,
    index: usize,
    is_new: bool,
    window_weak: slint::Weak<LauncherWindow>,
) {
    let form = match LauncherEditHotkeyForm::new() {
        Ok(f) => f,
        Err(e) => {
            // Same cleanup as Cancel/show-failure: without it the
            // `btnNew_Click` placeholder survives as a stray empty
            // row that then persists on exit.
            cancel_new_entry(state, index, is_new, &window_weak);
            report_dialog_failure("create edit dialog", &e);
            return;
        }
    };
    openrecorder_ui::bind_chrome_dark!(form);
    // Ghost rows edit their snapshot — `EditedMacroHotkey` is the
    // orphaned `MacroHotkey` (absent from `HotkeyCollection`, so the
    // edit never reaches the store or a re-registration).
    let ghost_slot = is_ghost_row(index).then(|| index - GHOST_ROW_ID_BASE);
    let entry = {
        let st = state.borrow();
        row_entry(&st.runtime.entries(), &st.ghosts, index)
            .cloned()
            .unwrap_or_default()
    };
    launcher_dialogs::HotkeyDraft::load_entry(&entry, &form);
    // The verbatim path behind the (possibly lossy) field text: the
    // entry's own path when the field cannot hold its name
    // (non-UTF-8, a CR/LF the single-line field destroys, or a
    // spelling paste healing would rewrite — see
    // `launcher_dialogs::verbatim_seed_path`) until Browse replaces
    // it with the picked file, paired with the field text as first
    // displayed so Browse can tell an untouched field from an edit
    // to a spelling that normalises alike. The draft honours the
    // verbatim path only while the field still shows its display
    // spelling, so a hotkey-only edit of such an entry — or a
    // non-UTF-8 pick — commits the file actually named instead of
    // the mangled display text.
    let browse_seed = Rc::new(RefCell::new(launcher_dialogs::EditBrowseSeed::new(
        form.get_path_text().to_string(),
        launcher_dialogs::verbatim_seed_path(&entry),
    )));

    // `MacroHotkey.OpenForEditing`: `UnregisterAllHotkeys()` before
    // `ShowDialog`, `RegisterAllHotkeys()` after — hotkeys must not fire
    // while the edit dialog captures a chord. The dialog suspend
    // goes further than `unregister_all`: ghost (deleted-entry)
    // chords and the playback abort/pause pair drop too, and
    // nothing re-arms under the dialog.
    launcher_dialog_opened(&state);
    // `dialog_open` must not latch if the unregister/dialog
    // wiring/`show()` panics (rfd/Slint fault) — recover (unlatch +
    // re-arm hotkeys + drop btnNew placeholder) before the payload
    // reaches `guard_ui_action`'s ExceptionForm so the owner window
    // stays usable.
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        state.borrow().runtime.suspend_hotkeys_for_dialog();
        edit_dialog_modal(
            state,
            &form,
            index,
            is_new,
            ghost_slot,
            &window_weak,
            &browse_seed,
        )
    }));
    if let Err(payload) = result {
        recover_edit_dialog_open_failure(state, index, is_new, &window_weak);
        std::panic::resume_unwind(payload);
    }
}

/// Recovery for a panic while opening the edit dialog (suspend /
/// wiring / `show()`): restore the same state the Cancel/show-failure
/// paths restore before the payload reaches `guard_ui_action`'s
/// ExceptionForm — unlatch `dialog_open`, resume the hotkeys the
/// dialog suspend dropped (otherwise every launcher hotkey stays
/// dead until some later re-arm), and drop the btnNew
/// placeholder so it doesn't persist on exit.
fn recover_edit_dialog_open_failure(
    state: &Rc<RefCell<LauncherState>>,
    index: usize,
    is_new: bool,
    window_weak: &slint::Weak<LauncherWindow>,
) {
    launcher_dialog_closed(state);
    state.borrow().runtime.resume_hotkeys_after_dialog();
    cancel_new_entry(state, index, is_new, window_weak);
}

/// The `ShowDialog` body of [`open_edit_dialog`] — callback wiring +
/// `form.show()`, split out so the caller can `catch_unwind` it and
/// unlatch `dialog_open` on panic.
fn edit_dialog_modal(
    state: &Rc<RefCell<LauncherState>>,
    form: &LauncherEditHotkeyForm,
    index: usize,
    is_new: bool,
    ghost_slot: Option<usize>,
    window_weak: &slint::Weak<LauncherWindow>,
    browse_seed: &Rc<RefCell<launcher_dialogs::EditBrowseSeed>>,
) {
    {
        let weak = form.as_weak();
        let state = Rc::clone(state);
        let window_weak = window_weak.clone();
        let browse_seed = Rc::clone(browse_seed);
        form.on_ok(move || {
            guard_ui_action(|| {
                let Some(form) = weak.upgrade() else { return };
                let runtime = state.borrow().runtime.clone();
                // A panic in the commit/close tail must not leave
                // `dialog_open` latched (every owner handler
                // early-returns and the close veto wedges the window)
                // nor the hotkeys `unregister_all` dropped — the
                // recovery below unlatches, re-arms and hides before
                // the outer guard surfaces the ExceptionForm.
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let mut draft = launcher_dialogs::HotkeyDraft::from_form(&form);
                    draft.verbatim_path = browse_seed
                        .borrow()
                        .verbatim_path()
                        .map(|p| p.to_path_buf());
                    // Pair the verbatim path with the display
                    // spelling it was captured under, so editing
                    // the field to the healed namesake spelling
                    // (padding/quotes/CR removed) commits the
                    // file now shown instead of the verbatim one.
                    draft.verbatim_display = Some(browse_seed.borrow().display().to_string());
                    // Ghost row: `commit_edit` writes the store — a ghost
                    // has no store slot, so commit onto the snapshot like
                    // C#'s `EditedMacroHotkey` field writes + `FormatListItem`.
                    let committed = match ghost_slot {
                        Some(slot) => {
                            // `MacroHotkey.KeyCode`/`Modifiers` setters call
                            // `Hotkey.Reregister` — the runtime ghost drops
                            // the old OS registration and arms the new one,
                            // keyed by the ghost ROW id (the snapshot slot's
                            // `ListViewItem.Tag` identity — updating only the
                            // snapshot would leave dispatch stale, and chord
                            // fields can alias between ghost rows).
                            let mut st = state.borrow_mut();
                            let res = match st.ghosts.get(slot).cloned() {
                                Some(current) => {
                                    // Same duplicate-chord refusal as
                                    // a live entry: an enabled ghost
                                    // moved onto another enabled
                                    // entry's chord would arm (or
                                    // shadow) first-wins silently.
                                    // Validated BEFORE the path, like
                                    // `commit_edit`: an invalid-path
                                    // failure sticks the draft fields
                                    // onto the snapshot below, so a
                                    // conflicting chord must be
                                    // reported first or it would be
                                    // written (and re-armed) anyway.
                                    let live = runtime.entries();
                                    match launcher_dialogs::validate_no_duplicate_chord(
                                        &current,
                                        &draft,
                                        live.iter().chain(
                                            st.ghosts
                                                .iter()
                                                .enumerate()
                                                .filter(|(i, _)| *i != slot)
                                                .map(|(_, g)| g),
                                        ),
                                    )
                                    .and_then(|()| {
                                        launcher_dialogs::validate_no_main_hotkey_conflict(
                                            &current,
                                            &draft,
                                            &openrecorder_engine::load_settings(),
                                        )
                                    }) {
                                        Err(e) => Err(e),
                                        Ok(()) => {
                                            let mut edited = current.clone();
                                            match draft.commit(&mut edited) {
                                                Err(e) => Err(e),
                                                Ok(()) => {
                                                    if let Some(entry) = st.ghosts.get_mut(slot) {
                                                        *entry = edited;
                                                    }
                                                    Ok(())
                                                }
                                            }
                                        }
                                    }
                                }
                                None => Ok(()),
                            };
                            if res.is_ok() {
                                if let Some(entry) = st.ghosts.get(slot) {
                                    runtime.ghost_update(index, entry);
                                }
                            }
                            res
                        }
                        None => commit_edit(
                            &runtime,
                            index,
                            &draft,
                            &openrecorder_engine::load_settings(),
                        ),
                    };
                    match committed {
                        Ok(()) => {
                            // Clear `dialog_open` BEFORE `hide()`: a panic in
                            // hide would otherwise latch the owner-modal flag
                            // and wedge every owner handler.
                            launcher_dialog_closed(&state);
                            let _ = form.hide();
                            runtime.resume_hotkeys_after_dialog();
                            // `MacroHotkey.OpenForEditing` OK path calls
                            // `FormatListItem(item)` unconditionally — the row
                            // refreshes for edits too, not just `btnNew_Click`.
                            // Only the New path also does
                            // `SelectedItems.Clear()` + `val.Selected = true` +
                            // `FocusedItem = val`.
                            let mut st = state.borrow_mut();
                            if is_new {
                                st.selection.clear();
                                st.selection.insert(index);
                                st.anchor = Some(index);
                                st.focus = Some(index);
                            }
                            if let Some(win) = window_weak.upgrade() {
                                st.refresh_rows(&win);
                                if is_new {
                                    // The appended row sits at the
                                    // end of the view — reveal the
                                    // row just selected/focused
                                    // instead of leaving it below
                                    // the viewport on a long list.
                                    scroll_to_row_id(&win, &st.view_order, index);
                                }
                            }
                        }
                        Err(message) => {
                            // `btnOK_Click` assigns the fields BEFORE the
                            // preventClosing check cancels the close — the
                            // invalid values stick on the entry (no re-register;
                            // hotkeys stay down until the dialog closes). For a
                            // ghost row the mutation sticks on the snapshot.
                            // A chord-conflict refusal (duplicate entry,
                            // or the main window's Record / Step-by-step
                            // chord) is the exception: sticking the
                            // fields would store/arm exactly the
                            // conflict being refused, so nothing is
                            // written and the dialog stays open to pick
                            // a different hotkey.
                            let duplicate = message == launcher_dialogs::DUPLICATE_CHORD_MESSAGE
                                || message == RECORD_CHORD_CONFLICT_MESSAGE
                                || message == STEP_CHORD_CONFLICT_MESSAGE;
                            if !duplicate {
                                match ghost_slot {
                                    Some(slot) => {
                                        // The failed-OK field writes fire the
                                        // same `Hotkey.Reregister` setters —
                                        // rebind the runtime ghost too, not
                                        // just the display snapshot.
                                        let mut st = state.borrow_mut();
                                        if let Some(entry) = st.ghosts.get_mut(slot) {
                                            draft.apply_unchecked(entry);
                                            runtime.ghost_update(index, entry);
                                        }
                                    }
                                    None => {
                                        let mut mutated = runtime
                                            .entries()
                                            .get(index)
                                            .cloned()
                                            .unwrap_or_default();
                                        draft.apply_unchecked(&mut mutated);
                                        runtime.store_entry(index, mutated);
                                    }
                                }
                            }
                            // `MessageBox.Show("Please enter a valid path.")` —
                            // the single-arg overload: empty caption, no icon,
                            // OK only (exact on Windows via
                            // `native_message_box`, UI-10/H13).
                            openrecorder_ui::dialog_shell::native_message_box(
                                "",
                                message,
                                openrecorder_ui::dialog_shell::NativeMessageIcon::None,
                                openrecorder_ui::dialog_shell::NativeMessageButtons::Ok,
                            );
                            if !duplicate {
                                form.invoke_focus_path();
                            }
                        }
                    }
                }));
                if let Err(payload) = result {
                    launcher_dialog_closed(&state);
                    runtime.resume_hotkeys_after_dialog();
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let _ = form.hide();
                    }));
                    std::panic::resume_unwind(payload);
                }
            });
        });
    }
    {
        let weak = form.as_weak();
        let state = Rc::clone(state);
        let window_weak = window_weak.clone();
        form.on_cancel(move || {
            guard_ui_action(|| {
                launcher_dialog_closed(&state);
                if let Some(form) = weak.upgrade() {
                    let _ = form.hide();
                }
                state.borrow().runtime.resume_hotkeys_after_dialog();
                cancel_new_entry(&state, index, is_new, &window_weak);
            });
        });
    }
    {
        // The window's X button is a `ShowDialog` Cancel in the desktop UI.
        let state = Rc::clone(state);
        let window_weak = window_weak.clone();
        form.window().on_close_requested(move || {
            guard_ui_callback(|| {
                launcher_dialog_closed(&state);
                state.borrow().runtime.resume_hotkeys_after_dialog();
                cancel_new_entry(&state, index, is_new, &window_weak);
                slint::CloseRequestResponse::HideWindow
            })
            .unwrap_or(slint::CloseRequestResponse::KeepWindowShown)
        });
    }
    {
        let weak = form.as_weak();
        let browse_seed = Rc::clone(browse_seed);
        form.on_browse(move || {
            guard_ui_action(|| {
                // `btnBrowse_Click`: InitialDirectory =
                // GetDirectoryName(tbPath.Text), filter "Macro files|*.mcr".
                // While the field still shows the display spelling
                // captured for the verbatim path behind it — as the
                // single-line field hands it back, LF already turned
                // into a space — seed from that path's real
                // directory; text edited away from that display
                // seeds from the typed spelling, even one that
                // normalises alike (see
                // `launcher_dialogs::EditBrowseSeed`).
                let Some(form) = weak.upgrade() else { return };
                let text = form.get_path_text();
                let dir = browse_seed.borrow().seed_dir(text.as_ref());
                if let Some(path) = openrecorder_ui::dialog_shell::pick_file_dialog(
                    &[("Macro files", &["mcr"])],
                    dir.as_deref(),
                    Some(launcher_dialogs::MACRO_FILE_DEFAULT_EXT),
                    "Open",
                ) {
                    // The field shows the lossy spelling; the picked
                    // file itself rides verbatim into the draft, so
                    // OK stores (and replay opens) the file actually
                    // picked, non-UTF-8 name included. The display
                    // spelling is read back from the field so the
                    // next Browse judges untouched against what the
                    // field actually holds for this pick.
                    form.set_path_text(path.to_string_lossy().into_owned().into());
                    let display = form.get_path_text().to_string();
                    browse_seed.borrow_mut().record_pick(path, display);
                }
            });
        });
    }
    match form.show() {
        Ok(()) => {
            // `ShowDialog` + `StartPosition.CenterParent` compatibility —
            // centre on the launcher window and raise to modal level.
            openrecorder_ui::dialog_shell::center_dialog(form);
            strips::install_fixed_dialog_chrome(form);
            openrecorder_ui::dialog_shell::apply_linux_x11_modality(form);
            // the desktop UI focuses the first tabbable control on open —
            // `tbPath` (TabIndex 1; label1 is non-focusable).
            form.invoke_focus_path();
        }
        Err(e) => {
            launcher_dialog_closed(&state);
            state.borrow().runtime.resume_hotkeys_after_dialog();
            // Same cleanup the Cancel/X paths run — without it the
            // `btnNew_Click` placeholder entry would survive as a
            // stray empty row.
            cancel_new_entry(&state, index, is_new, window_weak);
            report_dialog_failure("show edit dialog", &e);
        }
    }
}

/// `btnNew_Click`'s `else` branch: `OpenForEditing != OK` removes the
/// appended `MacroHotkey` (`lstHotKeys.Items.Remove` +
/// `HotkeyCollection.RemoveAt(Count - 1)`) — only for the New path;
/// editing an existing entry never deletes it.
fn cancel_new_entry(
    state: &Rc<RefCell<LauncherState>>,
    index: usize,
    is_new: bool,
    window_weak: &slint::Weak<LauncherWindow>,
) {
    if !is_new {
        return;
    }
    let mut st = state.borrow_mut();
    st.runtime.remove_entry(index);
    st.selection.retain(|&i| i != index);
    if st.anchor == Some(index) {
        st.anchor = None;
    }
    if st.focus == Some(index) {
        st.focus = None;
    }
    if let Some(win) = window_weak.upgrade() {
        st.refresh_rows(&win);
    }
}

/// `toolStripButton1_Click` -> `SettingsForm.ShowDialog`.
fn open_settings_dialog(state: &Rc<RefCell<LauncherState>>) {
    launcher_dialog_opened(&state);
    // `dialog_open` must not latch if the draft load/`show()` panics —
    // reset it before the payload reaches `guard_ui_action`'s
    // ExceptionForm so the owner window stays usable (same guard as
    // `open_edit_dialog`).
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // No launcher chord may fire while Settings is open: the
        // dialog captures a new abort chord, and pressing an entry
        // chord (live or ghost) to capture it would launch that
        // macro instead, while pressing the current abort chord
        // would abort a live run. Same suspend/resume pairing as
        // the edit dialog; every close path re-arms via
        // `close_settings_dialog`.
        state.borrow().runtime.suspend_hotkeys_for_dialog();
        settings_dialog_modal(state)
    }));
    if let Err(payload) = result {
        close_settings_dialog(&state);
        std::panic::resume_unwind(payload);
    }
}

/// Close counterpart of [`open_settings_dialog`]'s suspend:
/// unlatch `dialog_open` and resume the suspended hotkeys. Used
/// by every Settings close path (OK, Cancel, window X,
/// create/show failure, panic recovery) — but not by the
/// conflict/persist error arms, which keep the dialog open and
/// the hotkeys suspended. The resume is depth-counted and a
/// no-op at depth 0, so a panic path that runs after an inner
/// close already resumed is harmless.
fn close_settings_dialog(state: &RefCell<LauncherState>) {
    launcher_dialog_closed(state);
    state.borrow().runtime.resume_hotkeys_after_dialog();
}

/// The `ShowDialog` body of [`open_settings_dialog`] — form build +
/// callback wiring + `form.show()`, split out so the caller can
/// `catch_unwind` it and unlatch `dialog_open` on panic.
fn settings_dialog_modal(state: &Rc<RefCell<LauncherState>>) {
    let form = match LauncherSettingsForm::new() {
        Ok(f) => f,
        Err(e) => {
            close_settings_dialog(&state);
            report_dialog_failure("create settings dialog", &e);
            return;
        }
    };
    openrecorder_ui::bind_chrome_dark!(form);
    let draft = launcher_dialogs::settings_draft_for_runtime(&state.borrow().runtime);
    launcher_dialogs::apply_settings_draft_to_form(&draft, &form);

    {
        let weak = form.as_weak();
        let state = Rc::clone(state);
        // Seed values at dialog open: the commit compares the
        // submitted draft against these so fields the user left
        // untouched defer to the current state instead of
        // overwriting a foreign edit with the stale seed.
        let seed = draft.clone();
        form.on_ok(move || {
            guard_ui_action(|| {
                let Some(form) = weak.upgrade() else { return };
                // Same latch guard as the edit dialog: a panic in
                // `commit_settings` must not leave `dialog_open` set.
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let draft = settings_draft_from_form(&form);
                    let runtime = state.borrow().runtime.clone();
                    match commit_settings(&runtime, &seed, &draft) {
                        Ok(()) => {
                            close_settings_dialog(&state);
                            let _ = form.hide();
                        }
                        Err(LauncherSettingsCommitError::Conflict(message)) => {
                            // Same as the main Settings dialog: show
                            // the conflict verbatim and keep the
                            // dialog open so the abort chord can be
                            // changed; nothing was saved.
                            openrecorder_ui::dialog_shell::native_message_box(
                                "Error",
                                message,
                                openrecorder_ui::dialog_shell::NativeMessageIcon::Error,
                                openrecorder_ui::dialog_shell::NativeMessageButtons::Ok,
                            );
                        }
                        Err(LauncherSettingsCommitError::Persist(e)) => {
                            // U6: never close as if saved — tell the
                            // user (earlier steps rolled back, or
                            // the error names what could not be)
                            // and keep the dialog open so
                            // OK can be retried after fixing the
                            // cause (read-only config, full disk...).
                            openrecorder_engine::err_line!(
                                "openrecorder-launcher: cannot save settings: {}",
                                bounded_error_line(&e)
                            );
                            openrecorder_ui::dialog_shell::native_message_box(
                                "Error",
                                &save_settings_error_text(&e),
                                openrecorder_ui::dialog_shell::NativeMessageIcon::Error,
                                openrecorder_ui::dialog_shell::NativeMessageButtons::Ok,
                            );
                        }
                    }
                }));
                if let Err(payload) = result {
                    close_settings_dialog(&state);
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let _ = form.hide();
                    }));
                    std::panic::resume_unwind(payload);
                }
            });
        });
    }
    {
        let weak = form.as_weak();
        let state = Rc::clone(state);
        form.on_cancel(move || {
            guard_ui_action(|| {
                close_settings_dialog(&state);
                if let Some(form) = weak.upgrade() {
                    let _ = form.hide();
                }
            });
        });
    }
    {
        let state = Rc::clone(state);
        form.window().on_close_requested(move || {
            guard_ui_callback(|| {
                close_settings_dialog(&state);
                slint::CloseRequestResponse::HideWindow
            })
            .unwrap_or(slint::CloseRequestResponse::KeepWindowShown)
        });
    }
    match form.show() {
        Ok(()) => {
            openrecorder_ui::dialog_shell::center_dialog(&form);
            // C# SettingsForm does NOT set ShowInTaskbar=false (unlike
            // EditHotkeyForm) — keep it on the taskbar.
            strips::install_fixed_taskbar_dialog_chrome(&form);
            openrecorder_ui::dialog_shell::apply_linux_x11_modality(&form);
            // the desktop UI focuses the first tabbable control — `cbAutoStart`.
            form.invoke_focus_primary();
        }
        Err(e) => {
            close_settings_dialog(&state);
            report_dialog_failure("show settings dialog", &e);
        }
    }
}

/// `NSApplication.setApplicationIconImage` with the launcher icon —
/// the same image the caption and tray show (`app_icon.png`, converted
/// from `assets/launcher/app.ico`).
#[cfg(target_os = "macos")]
fn set_dock_icon() {
    use objc2::{AnyThread, MainThreadMarker};
    use objc2_app_kit::{NSApplication, NSImage};
    use objc2_foundation::NSData;
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let bytes = include_bytes!("../../../../assets/launcher/Icons/app_icon.png");
    let data = NSData::with_bytes(bytes);
    let Some(img) = NSImage::initWithData(NSImage::alloc(), &data) else {
        return;
    };
    // SAFETY: main thread, NSApp exists by the time `main` runs.
    unsafe {
        NSApplication::sharedApplication(mtm).setApplicationIconImage(Some(&img));
    }
}

#[cfg(test)]
mod tests {
    use super::{
        apply_delete_remap, click_selection, delete_reveal_target, focus_changed,
        focus_changed_anchor, focus_position, forward_exit_code, marquee_selection,
        marquee_started, minimize_to_tray_action, recover_edit_dialog_open_failure,
        resize_reveal_target, row_entry, should_exit_after_save, sort_reveal_target,
        sorted_row_order, tray_creation_retry_due, type_ahead_active, type_ahead_chars,
        type_ahead_extend, type_ahead_target, type_ahead_texts, view_position_of,
        with_exit_prompt_latched, HotkeyEntry, LauncherRuntime, LauncherState,
        MinimizeToTrayAction, TRAY_CREATION_RETRY_TICKS,
    };
    use openrecorder_ui::launcher_runtime::GHOST_ROW_ID_BASE;
    use std::cell::RefCell;
    use std::collections::BTreeSet;
    use std::process::ExitCode;
    use std::rc::Rc;
    use std::sync::Arc;

    #[test]
    fn gui_setup_loads_run_after_single_instance_forward() {
        // A second launcher instance only forwards ShowMe to the
        // running one and exits, so nothing it does not need for the
        // forward may run before the acquire/forward decision: font
        // registration walks the system font trees and initialises
        // the Slint platform backend (which panics with no display,
        // so a headless second launch would die before forwarding),
        // the chrome-theme probe spawns a portal watcher thread on
        // Linux, and loading settings / the launcher store sweeps
        // the config dir and — on Windows, when a JSON store is
        // missing or unusable — imports the legacy registry values
        // and writes the store back, which can clobber a save the
        // running instance just made. All of it is only needed by a
        // process that will run the UI, and still has to land before
        // the UI runs (fonts/scale before the first window). The
        // autostart self-heal is the deliberate exception: it runs
        // before the check so even a forwarding launch repoints a
        // stale logon entry at this exe.
        let src = include_str!("openrecorder-launcher.rs");
        let acquire = src
            .find("LauncherRuntime::try_acquire_instance()")
            .expect("single-instance acquire call site");
        let heal = src
            .find("heal_stale_auto_start_registration();")
            .expect("autostart self-heal call site");
        assert!(
            heal < acquire,
            "autostart self-heal must stay before the instance check \
             so a forwarding launch still repoints a stale entry"
        );
        let run = src
            .find("run_launcher(runtime, args)")
            .expect("run_launcher call site");
        for (what, needle) in [
            ("chrome-theme probe", "init_chrome_dark();"),
            ("startup font registration", "register_startup_fonts();"),
            (
                "settings load / UI scale export",
                "apply_ui_scale(&openrecorder_engine::load_settings())",
            ),
            (
                "launcher runtime load",
                "let runtime = LauncherRuntime::new();",
            ),
        ] {
            let at = src
                .find(needle)
                .unwrap_or_else(|| panic!("{what} call site"));
            assert!(
                at > acquire,
                "{what} must run after the single-instance forward \
                 decision, not before it"
            );
            assert!(at < run, "{what} must still run before the UI runs");
        }
    }

    #[test]
    fn second_instance_forward_failure_exits_failure_not_success() {
        // Same contract as the recorder: a second launcher whose
        // ShowMe forward never reached the running instance did not
        // bring it to front, so exiting 0 would report success for
        // a launch that visibly did nothing (the stderr line is
        // invisible from a GUI launch).
        assert_eq!(forward_exit_code(true), ExitCode::SUCCESS);
        assert_eq!(forward_exit_code(false), ExitCode::FAILURE);
    }

    #[test]
    fn playback_strip_registers_os_close_handler() {
        // Alt+F4 / WM close reaches the playback strip once it
        // holds focus, and Slint's default response hides the
        // window — stranding a live/paused/waiting run with no
        // stop control, since the tick's shown-latch never
        // re-shows it. The stop-first behaviour lives in
        // `LauncherRuntime::playback_strip_close_requested`
        // (unit-tested there); this pins the wiring that routes
        // the OS close into it, since a dropped registration
        // would silently restore the stranding and no headless
        // test can create the Slint window to observe it.
        // Needles are assembled so this test's own source does
        // not match.
        let src = include_str!("openrecorder-launcher.rs");
        let registration = concat!("strip.window().", "on_close_requested");
        assert_eq!(
            src.matches(registration).count(),
            1,
            "the playback strip must register an OS-close handler"
        );
        let call = format!(
            "guard_ui_callback(|| runtime.{}())",
            "playback_strip_close_requested"
        );
        assert!(src.contains(&call), "OS close must be wired, guarded");
        // Only an explicit `true` (run stopped, nothing starting)
        // may hide; a refusal or a panicking callback keeps the
        // strip — and its stop control — shown.
        let hide = concat!("Some(true) => slint::CloseRequestResponse::", "HideWindow");
        let keep = concat!("_ => slint::CloseRequestResponse::", "KeepWindowShown");
        assert!(src.contains(hide), "strip hide mapping");
        assert!(src.contains(keep), "strip keep-shown mapping");
    }

    #[test]
    fn type_ahead_buffer_liveness_window() {
        // A buffer is live only while non-empty and inside the
        // 1s incremental-search window.
        let now = std::time::Instant::now();
        assert!(type_ahead_active("ctrl", now));
        assert!(!type_ahead_active("", now));
        assert!(!type_ahead_active(
            "ctrl",
            now - std::time::Duration::from_secs(2)
        ));
    }

    /// Space right after a type-ahead jump must toggle the landed
    /// row's checkbox: the Hotkey column text (`Ctrl+F9`, `F10`)
    /// never contains a space, so feeding Space into the search
    /// buffer only built a needle that can never match and left
    /// the checkbox untoggled until the buffer timed out.
    #[test]
    fn space_after_type_ahead_toggles_checkbox() {
        openrecorder_ui::ui_test_harness::run_on_ui_thread(
            space_after_type_ahead_toggles_checkbox_body,
        );
    }

    fn space_after_type_ahead_toggles_checkbox_body() {
        use openrecorder_engine::backends::MockHost;
        use openrecorder_engine::settings::Settings;
        use openrecorder_ui::launcher::LauncherStore;
        let runtime = LauncherRuntime::with_hosts(
            LauncherStore {
                entries: vec![entry(0x41, "a.mcr"), entry(121, "f10.mcr")],
                start_minimized: true,
            },
            Arc::new(MockHost::new()),
            Box::new(MockHost::new()),
            Settings::default(),
        );
        let state = Rc::new(RefCell::new(LauncherState::new(runtime)));
        let window = super::LauncherWindow::new().unwrap();
        state.borrow_mut().refresh_rows(&window);
        // Type-ahead lands on the F10 row with a live buffer.
        assert!(super::type_ahead(&state, &window, "f"));
        assert_eq!(state.borrow().anchor, Some(1));
        assert_eq!(state.borrow().type_buf, "f");
        // Space toggles that row off and ends the search.
        super::key_toggle(&state, &window);
        assert!(
            !state.borrow().runtime.entries()[1].enabled,
            "Space after a search jump must toggle the checkbox"
        );
        assert!(state.borrow().type_buf.is_empty());
        // A space inside a multi-char key event likewise never
        // enters the buffer (no Hotkey text contains one).
        assert_eq!(type_ahead_chars(" 1", "f"), ['1']);
    }

    /// Wheel scrolling does not move the focused row, so Space can
    /// toggle a checkbox the user cannot see. Like the recorder's
    /// command list (comctl32 `LISTVIEW_KeySelection` calls
    /// EnsureVisible after the key selection), Space must reveal
    /// the focused row it toggles — arrow/type-ahead already do
    /// via `scroll-request`, the toggle did not.
    #[test]
    fn space_toggle_reveals_focused_row_after_wheel() {
        openrecorder_ui::ui_test_harness::run_on_ui_thread(
            space_toggle_reveals_focused_row_after_wheel_body,
        );
    }

    fn space_toggle_reveals_focused_row_after_wheel_body() {
        use openrecorder_engine::backends::MockHost;
        use openrecorder_engine::settings::Settings;
        use openrecorder_ui::launcher::LauncherStore;
        let runtime = LauncherRuntime::with_hosts(
            LauncherStore {
                entries: (0..40)
                    .map(|i| entry(0x41 + i, &format!("m{i}.mcr")))
                    .collect(),
                start_minimized: true,
            },
            Arc::new(MockHost::new()),
            Box::new(MockHost::new()),
            Settings::default(),
        );
        let state = Rc::new(RefCell::new(LauncherState::new(runtime)));
        let window = super::LauncherWindow::new().unwrap();
        state.borrow_mut().refresh_rows(&window);
        // Focus row 1, then simulate the wheel having scrolled it
        // out of view: no reveal is pending.
        super::selection_changed(&state, &window, 1, false, false);
        window.set_scroll_request(-1);
        super::key_toggle(&state, &window);
        assert!(
            !state.borrow().runtime.entries()[1].enabled,
            "Space must toggle the focused row"
        );
        assert_eq!(
            window.get_scroll_request(),
            1,
            "Space must reveal the focused row it toggles"
        );
    }

    #[test]
    fn type_ahead_extending_prefix_stays_on_match() {
        let texts: Vec<String> = ["Ctrl+F9", "Ctrl+F10", "Shift+F9"]
            .iter()
            .map(|t| t.to_string())
            .collect();
        // "c" cycles to the next Ctrl row; extending to "ct"/"ctrl"
        // stays on it instead of ping-ponging to the other Ctrl row.
        assert_eq!(type_ahead_target(&texts, "c", Some(0)), Some(1));
        assert_eq!(type_ahead_target(&texts, "ct", Some(1)), Some(1));
        assert_eq!(type_ahead_target(&texts, "ctrl", Some(1)), Some(1));
        // Nothing focused/selected: the search starts AT the first
        // row — defaulting the anchor to row 0 and searching after
        // it skipped a matching first row until wrap-around (the
        // command list had the same bug). Extended prefixes with
        // no anchor likewise land on the first match.
        assert_eq!(type_ahead_target(&texts, "c", None), Some(0));
        assert_eq!(type_ahead_target(&texts, "ct", None), Some(0));
        assert_eq!(type_ahead_target(&texts, "s", None), Some(2));
        // No match / empty list.
        assert_eq!(type_ahead_target(&texts, "zzz", Some(1)), None);
        assert_eq!(type_ahead_target(&[], "c", None), None);
    }

    #[test]
    fn type_ahead_wraps_from_last_row_and_cycles_repeated_char() {
        let texts: Vec<String> = ["Ctrl+F9", "Shift+F9", "Ctrl+F10"]
            .iter()
            .map(|t| t.to_string())
            .collect();
        // Selection on the last row: a fresh char wraps to the
        // first match; the only match being the current row wraps
        // back onto itself; an extended prefix that no longer
        // matches the current row searches onward (wrapping).
        assert_eq!(type_ahead_target(&texts, "c", Some(2)), Some(0));
        assert_eq!(type_ahead_target(&texts, "s", Some(1)), Some(1));
        assert_eq!(type_ahead_target(&texts, "shift", Some(2)), Some(1));
        assert_eq!(type_ahead_target(&texts, "ctrl", Some(2)), Some(2));
        // A stale out-of-range anchor behaves like no anchor.
        assert_eq!(type_ahead_target(&texts, "c", Some(99)), Some(0));
        // Repeated same char restarts the buffer each time, so
        // "ccc" cycles through the Ctrl rows and wraps.
        let mut buf = String::new();
        let mut cur = None;
        for want in [0, 2, 0] {
            type_ahead_extend(&mut buf, &['c']);
            assert_eq!(buf, "c");
            cur = type_ahead_target(&texts, &buf, cur);
            assert_eq!(cur, Some(want));
        }
        // Case does not break the run: 'C' after 'c' still cycles.
        type_ahead_extend(&mut buf, &['C']);
        assert_eq!(buf, "c");
    }

    #[test]
    fn type_ahead_extend_keeps_every_char_and_full_lowercase() {
        // A multi-char key event (IME commit) folds in whole —
        // taking only the first char searched a shorter prefix.
        let mut buf = String::new();
        type_ahead_extend(&mut buf, &['C', 't', 'r']);
        assert_eq!(buf, "ctr");
        // A space never enters the buffer (it is the toggle key
        // and no Hotkey text contains one), leading or mid-buffer.
        let mut buf = String::new();
        type_ahead_extend(&mut buf, &[' ', 'c']);
        assert_eq!(buf, "c");
        type_ahead_extend(&mut buf, &[' ']);
        assert_eq!(buf, "c");
        // Diacritics fold case-insensitively and canonically
        // decompose, so a precomposed needle matches a decomposed
        // row spelling and vice versa; a multi-char lowercase
        // expansion is kept whole: 'İ' -> "i̇" must not match an
        // "I..." row the way the truncated "i" did.
        let mut buf = String::new();
        type_ahead_extend(&mut buf, &['É']);
        assert_eq!(buf, "e\u{301}");
        let texts: Vec<String> = ["E\u{301}clair", "Iota", "İstanbul"]
            .iter()
            .map(|t| t.to_string())
            .collect();
        assert_eq!(type_ahead_target(&texts, &buf, None), Some(0));
        assert_eq!(type_ahead_target(&texts, "É", None), Some(0));
        // Repeating the same precomposed letter restarts/cycles
        // like a plain letter instead of extending to a
        // two-letter needle, and the single decomposed unit
        // cycles in the target instead of staying on the match.
        type_ahead_extend(&mut buf, &['é']);
        assert_eq!(buf, "e\u{301}");
        let texts: Vec<String> = ["Éclair", "Épée", "Iota"]
            .iter()
            .map(|t| t.to_string())
            .collect();
        assert_eq!(type_ahead_target(&texts, &buf, Some(0)), Some(1));
        let texts: Vec<String> = ["Éclair", "Iota", "İstanbul"]
            .iter()
            .map(|t| t.to_string())
            .collect();
        let mut buf = String::new();
        type_ahead_extend(&mut buf, &['İ']);
        assert_eq!(buf, "i̇");
        assert_eq!(type_ahead_target(&texts, &buf, None), Some(2));
        // Fold-only variants search as their regular letter, like
        // the sort keys: `ſ` finds S rows (and a following `s`
        // restarts/cycles as the same char), `ı` finds I rows.
        let texts: Vec<String> = ["Shift+X", "Ctrl+Y", "Iota"]
            .iter()
            .map(|t| t.to_string())
            .collect();
        let mut buf = String::new();
        type_ahead_extend(&mut buf, &['ſ']);
        assert_eq!(buf, "s");
        assert_eq!(type_ahead_target(&texts, &buf, None), Some(0));
        type_ahead_extend(&mut buf, &['s']);
        assert_eq!(buf, "s");
        let mut buf = String::new();
        type_ahead_extend(&mut buf, &['ı']);
        assert_eq!(buf, "i");
        assert_eq!(type_ahead_target(&texts, &buf, None), Some(2));
    }

    #[test]
    fn type_ahead_chars_drop_invisible_set_and_keep_script_context() {
        // The Hotkey column text carries none of the shared
        // invisible set, so a typed one (soft hyphen, bidi mark,
        // tag char, Hangul filler, braille blank, stray
        // variation selector, ...) must not enter the buffer,
        // where it would poison the prefix until the timeout.
        // An event with nothing typeable yields no chars, which
        // `type_ahead` turns into an unconsumed fall-through
        // that touches neither buffer nor timer. Spaces (plain
        // and lookalikes) and private-use text (named keys, every
        // plane) drop the same way: no Hotkey text contains a
        // space, and plain Space is the checkbox-toggle key.
        for invisible in [
            "\u{00ad}",
            "\u{034f}",
            "\u{061c}",
            "\u{17b4}",
            "\u{180b}",
            "\u{180e}",
            "\u{200b}",
            "\u{200e}",
            "\u{200f}",
            "\u{2028}",
            "\u{202e}",
            "\u{2061}",
            "\u{2060}",
            "\u{feff}",
            "\u{fff9}",
            "\u{e0067}",
            "\u{3164}",
            "\u{115f}",
            "\u{2800}",
            "\u{fe0f}",
            "\u{e0100}",
            "\u{13430}",
            "\u{1bca0}",
            "\u{1d173}",
            // Space lookalikes are not the Space key.
            "\u{00a0}",
            "\u{1680}",
            "\u{2003}",
            "\u{202f}",
            "\u{205f}",
            "\u{3000}",
            // Named-key private-use text, BMP and supplementary.
            "\u{e000}",
            "\u{f8ff}",
            "\u{f0000}",
            "\u{10fffd}",
        ] {
            assert!(
                type_ahead_chars(invisible, "").is_empty(),
                "{invisible:?} must fall through"
            );
            // Mid-search the same holds, except a variation
            // selector: after the prefix's last letter it has a
            // base and stays, as pinned below.
            if !matches!(invisible, "\u{fe0f}" | "\u{e0100}") {
                assert!(
                    type_ahead_chars(invisible, "ctrl").is_empty(),
                    "{invisible:?} must not extend a live search"
                );
            }
        }
        // A stray selector after a Space or a dropped zero-width
        // char drops too, and the Space itself never feeds the
        // buffer.
        assert!(type_ahead_chars(" \u{fe0f}", "").is_empty());
        assert!(type_ahead_chars("\u{00ad} ", "").is_empty());
        assert!(type_ahead_chars(" ", "ctrl").is_empty());
        assert_eq!(type_ahead_chars("a\u{200b}\u{fe0f}", ""), ['a']);

        // An invisible char inside a multi-char event drops out
        // of the middle, so the visible spelling still searches
        // and matches.
        let mut buf = String::from("s");
        let chars = type_ahead_chars("a\u{202e}v", &buf);
        type_ahead_extend(&mut buf, &chars);
        assert_eq!(buf, "sav");
        let texts: Vec<String> = ["Save", "Shift+F9"].iter().map(|t| t.to_string()).collect();
        assert_eq!(type_ahead_target(&texts, &buf, None), Some(0));

        // Kept as written, matching the menu type-ahead: a
        // variation selector after its base (in the event or in
        // the live prefix), a flag tag sequence, braille
        // spacing, a Hangul filler beside a Hangul letter, and
        // joiners typed between letters as separate keystrokes.
        assert_eq!(
            type_ahead_chars("\u{2764}\u{fe0f}", ""),
            ['\u{2764}', '\u{fe0f}']
        );
        assert_eq!(type_ahead_chars("\u{fe0f}", "\u{2764}"), ['\u{fe0f}']);
        let england = "\u{1f3f4}\u{e0067}\u{e0062}\u{e0065}\u{e006e}\u{e0067}\u{e007f}";
        assert_eq!(
            type_ahead_chars(england, ""),
            england.chars().collect::<Vec<_>>()
        );
        assert_eq!(
            type_ahead_chars("\u{2801}\u{2800}\u{2803}", ""),
            ['\u{2801}', '\u{2800}', '\u{2803}']
        );
        assert_eq!(
            type_ahead_chars("\u{3131}\u{3164}", ""),
            ['\u{3131}', '\u{3164}']
        );
        assert_eq!(type_ahead_chars("\u{3164}", "\u{3131}"), ['\u{3164}']);
        assert_eq!(type_ahead_chars("\u{200c}", "\u{645}"), ['\u{200c}']);
        assert_eq!(type_ahead_chars("\u{200d}", "\u{1f468}"), ['\u{200d}']);
    }

    #[test]
    fn type_ahead_texts_follow_view_order_including_ghost_and_disabled() {
        // Sorted view rows: ghost "Y", disabled live "Z", live "X".
        // Entry 0 ("A") is a hidden orphan — absent from view_order,
        // so it can never match. Disabled (unchecked) and ghost
        // rows keep their item text and stay searchable.
        let mut disabled = entry(0x5A, "z.mcr");
        disabled.enabled = false;
        let entries = vec![entry(0x41, "a.mcr"), entry(0x58, "x.mcr"), disabled];
        let ghosts = vec![entry(0x59, "y.mcr")];
        let view_order = vec![GHOST_ROW_ID_BASE, 2, 1];
        let texts = type_ahead_texts(&entries, &ghosts, &view_order);
        assert_eq!(texts, ["Y", "Z", "X"]);
        assert_eq!(type_ahead_target(&texts, "y", None), Some(0));
        assert_eq!(type_ahead_target(&texts, "z", None), Some(1));
        assert_eq!(type_ahead_target(&texts, "a", None), None);
    }

    #[test]
    fn type_ahead_buffer_resets_on_user_intervention() {
        // The incremental-search buffer must not survive an
        // intervening user action: typing "ab", clicking another
        // row, then typing "c" searches "c" from the clicked row,
        // not "abc". Only the 1s timeout used to clear the
        // buffer. The window-bound sites (row click, sort,
        // checkbox, arrow/Space keys, delete, dialog open/close)
        // are pinned at source level below; the windowless ones
        // are exercised directly.
        use openrecorder_engine::backends::MockHost;
        use openrecorder_engine::settings::Settings;
        use openrecorder_ui::launcher::LauncherStore;

        fn live_buffer_state() -> Rc<RefCell<LauncherState>> {
            let runtime = LauncherRuntime::with_hosts(
                LauncherStore {
                    entries: vec![entry(0x41, "a.mcr"), entry(0x42, "b.mcr")],
                    start_minimized: true,
                },
                Arc::new(MockHost::new()),
                Box::new(MockHost::new()),
                Settings::default(),
            );
            let state = Rc::new(RefCell::new(LauncherState::new(runtime)));
            let mut st = state.borrow_mut();
            st.type_buf = "ab".to_string();
            st.type_at = std::time::Instant::now();
            drop(st);
            state
        }

        // Right-click focus move on an already-selected row.
        let state = live_buffer_state();
        focus_changed(&state, 1);
        assert!(
            state.borrow().type_buf.is_empty(),
            "focus move must reset the type-ahead buffer"
        );

        // Marquee drag start (empty-area mouse-down).
        let state = live_buffer_state();
        marquee_started(&state);
        assert!(
            state.borrow().type_buf.is_empty(),
            "marquee start must reset the type-ahead buffer"
        );

        // Source pin for the sites that need a live window (or a
        // native dialog) to exercise: row click, sort, checkbox
        // toggle, arrow/Page/Home/End, Space toggle, delete,
        // file drop, dialog open and close each reset the buffer
        // — and `type_ahead` itself must NOT, or its own
        // selection move would clear the buffer it just built
        // and multi-char search would restart every keystroke.
        // Needles are assembled so this test's own source does
        // not match.
        let src = include_str!("openrecorder-launcher.rs");
        let reset = concat!("reset_type", "_ahead");
        let sites = src.matches(reset).count();
        assert!(
            sites >= 12,
            "every intervention site must reset the buffer, found {sites}"
        );
        let type_ahead_fn = src
            .split(concat!("fn type", "_ahead("))
            .nth(1)
            .and_then(|rest| rest.split(concat!("fn type", "_ahead_extend")).next())
            .expect("type_ahead fn body");
        assert!(
            !type_ahead_fn.contains(reset),
            "type_ahead must not reset its own buffer"
        );

        // Play and minimise/restore must NOT reset either: they
        // leave selection and rows untouched, so a search prefix
        // typed just before still anchors on the same row.
        for (start, end) in [
            (
                concat!("on_play", "_request"),
                concat!("on_settings", "_request"),
            ),
            (
                concat!("on_minimize", "("),
                concat!("on_maximize", "_toggle"),
            ),
            (
                concat!("on_minimize_to", "_tray"),
                concat!("on_show", "_requested"),
            ),
        ] {
            let handler = src
                .split(start)
                .nth(1)
                .and_then(|rest| rest.split(end).next())
                .expect("handler body");
            assert!(
                !handler.contains(reset),
                "{start} must keep the type-ahead buffer"
            );
        }
    }

    fn entry(vk: i32, path: &str) -> HotkeyEntry {
        HotkeyEntry {
            vk,
            modifier: 0,
            path: path.into(),
            enabled: true,
            registered: false,
            extra: Default::default(),
        }
    }

    /// Sorted-view delete: view row 4 wraps entry index 2 while store
    /// index 4 is removed (`RemoveAt(val.Index)` bug). Entry 2 survives
    /// orphaned -> `hidden`; the deleted store index and the removed
    /// row's entry both leave `selection`/`anchor`.
    #[test]
    fn sorted_delete_hides_orphan_and_deselects_removed_row() {
        let mut view_order = vec![3, 1, 4, 0, 2];
        let mut hidden = BTreeSet::new();
        let mut ghosts = Vec::new();
        let mut selection = BTreeSet::from([2, 4]);
        let mut anchor = Some(4);
        // pos=4: victim = view_order[4] = 2; store_len after removal = 4.
        // `deleted=None` simulates an out-of-range RemoveAt — no ghost.
        let ghost = apply_delete_remap(
            &mut view_order,
            &mut hidden,
            &mut ghosts,
            &mut selection,
            &mut anchor,
            &mut None,
            4,
            4,
            None,
        );
        assert_eq!(ghost, None);
        assert!(ghosts.is_empty());
        assert_eq!(view_order, vec![3, 1, 4, 0]);
        assert_eq!(hidden, BTreeSet::from([2]));
        // i==pos (4) and i==victim (2) both leave; nothing left to shift.
        assert!(selection.is_empty());
        assert_eq!(anchor, None);
    }

    /// Identity order: the row's entry IS the deleted store entry —
    /// no orphan, `hidden` stays empty.
    #[test]
    fn identity_delete_leaves_no_orphan() {
        let mut view_order: Vec<usize> = (0..5).collect();
        let mut hidden = BTreeSet::new();
        let mut ghosts = Vec::new();
        let mut selection = BTreeSet::from([2, 4]);
        let mut anchor = Some(4);
        let ghost = apply_delete_remap(
            &mut view_order,
            &mut hidden,
            &mut ghosts,
            &mut selection,
            &mut anchor,
            &mut None,
            2,
            4,
            Some(&entry(0x58, "a.mcr")),
        );
        assert_eq!(ghost, None);
        assert!(ghosts.is_empty());
        // Slot 2 drops; surviving entry indices above store idx 2
        // shift down: rows now show entries {0,1,2,3} = old {0,1,3,4}.
        assert_eq!(view_order, vec![0, 1, 2, 3]);
        assert!(hidden.is_empty());
        // Entry 2 deleted (was selected + anchor candidate); entry 4
        // survives and shifts down to 3.
        assert_eq!(selection, BTreeSet::from([3]));
        assert_eq!(anchor, Some(3));
    }

    /// Hidden indices ride the same store-index shift: a hidden slot at
    /// the deleted index dies with it, survivors above shift down, and
    /// the new orphan joins at its post-shift index.
    #[test]
    fn hidden_indices_shift_with_store_index() {
        // Store len 5, rows for entries {0,2,4}; entries 1 and 3 are
        // already hidden orphans.
        let mut view_order = vec![0, 2, 4];
        let mut hidden = BTreeSet::from([1, 3]);
        let mut ghosts = Vec::new();
        let mut selection = BTreeSet::new();
        let mut anchor = None;
        // pos=1 removes store idx 1 — which happens to BE a hidden
        // orphan, so it leaves `hidden`; the row at view pos 1 wraps
        // entry 2 -> new orphan at post-shift index 1; old hidden 3 -> 2.
        // `deleted=Some` but no view_order slot holds live id 1 (it's a
        // hidden orphan) -> no ghost row, like C# (no ListViewItem has
        // that Tag).
        let ghost = apply_delete_remap(
            &mut view_order,
            &mut hidden,
            &mut ghosts,
            &mut selection,
            &mut anchor,
            &mut None,
            1,
            4,
            Some(&entry(0x59, "gone.mcr")),
        );
        assert_eq!(ghost, None);
        assert!(ghosts.is_empty());
        assert_eq!(view_order, vec![0, 3]);
        assert_eq!(hidden, BTreeSet::from([1, 2]));
    }

    /// A `victim` already deleted by an earlier iteration (stale
    /// view_order value >= store_len) must NOT create a phantom hidden
    /// index that would swallow a live entry.
    #[test]
    fn stale_victim_does_not_hide_live_entry() {
        // After a prior delete, view_order can still hold an index that
        // fell off the store (refresh_rows' retain cleans it later).
        // pos=2 removes store idx 2; the row's stale victim=4 is gone.
        let mut view_order = vec![3, 1, 4, 0];
        let mut hidden = BTreeSet::new();
        let mut ghosts = Vec::new();
        let mut selection = BTreeSet::new();
        let mut anchor = None;
        let ghost = apply_delete_remap(
            &mut view_order,
            &mut hidden,
            &mut ghosts,
            &mut selection,
            &mut anchor,
            &mut None,
            2,
            3,
            Some(&entry(0x5A, "x.mcr")),
        );
        // No view_order slot holds live id 2 (the deleted store entry)
        // — its ListViewItem was the removed row itself, so no ghost.
        assert_eq!(ghost, None);
        assert!(ghosts.is_empty());
        assert_eq!(view_order, vec![2, 1, 0]);
        assert!(hidden.is_empty());
    }

    /// The audit's duplicate-row case: sorted view [2,0,1], delete view
    /// pos 0 -> store index 0 is removed while the row bound to entry 0
    /// (view slot 1) keeps its ListViewItem in C#. It must become a
    /// ghost row with the deleted entry's snapshot — NOT collapse into
    /// a duplicate live id.
    #[test]
    fn sorted_delete_keeps_orphan_row_as_ghost() {
        let mut view_order = vec![2, 0, 1];
        let mut hidden = BTreeSet::new();
        let mut ghosts = Vec::new();
        let mut selection = BTreeSet::from([0, 2]);
        let mut anchor = Some(0);
        let deleted = entry(0x58, "ghost.mcr");
        // pos=0: victim = view_order[0] = 2; store_len after = 2.
        let ghost = apply_delete_remap(
            &mut view_order,
            &mut hidden,
            &mut ghosts,
            &mut selection,
            &mut anchor,
            &mut None,
            0,
            2,
            Some(&deleted),
        );
        assert_eq!(ghost, Some(GHOST_ROW_ID_BASE));
        // Row order: [ghost(old entry 0), live new-0 (old entry 1)].
        // Old entry 2 lost its row but survives in the store -> hidden.
        assert_eq!(view_order, vec![GHOST_ROW_ID_BASE, 0]);
        assert_eq!(ghosts, vec![deleted]);
        assert_eq!(hidden, BTreeSet::from([1]));
        // Selection: victim 2 (the removed row's entry) dropped; the
        // ghost-bound row's id 0 followed it to the ghost id.
        assert_eq!(selection, BTreeSet::from([GHOST_ROW_ID_BASE]));
        // Anchor 0 is the ghost-bound row (not the removed victim) —
        // it follows the row to the ghost id.
        assert_eq!(anchor, Some(GHOST_ROW_ID_BASE));
        // The ghost snapshot resolves display fields like a live row.
        let entries: Vec<HotkeyEntry> = vec![entry(0x59, "b.mcr")];
        let e = row_entry(&entries, &ghosts, view_order[0]).unwrap();
        assert_eq!(e.path, std::path::Path::new("ghost.mcr"));
        assert_eq!(e.vk, 0x58);
    }

    /// A second sorted delete stacks ghost ids without colliding, and
    /// ghost ids survive later store-index shifts untouched.
    #[test]
    fn ghost_ids_survive_later_deletes() {
        let mut view_order = vec![GHOST_ROW_ID_BASE, 2, 0, 1];
        let mut hidden = BTreeSet::new();
        let mut ghosts = vec![entry(0x58, "g0.mcr")];
        let mut selection = BTreeSet::new();
        let mut anchor = None;
        // pos=1 removes store idx 1; row at slot 1 wraps entry 2.
        let ghost = apply_delete_remap(
            &mut view_order,
            &mut hidden,
            &mut ghosts,
            &mut selection,
            &mut anchor,
            &mut None,
            1,
            2,
            Some(&entry(0x59, "g1.mcr")),
        );
        // Live id 1 sits at view slot 3 -> second ghost row.
        assert_eq!(ghost, Some(GHOST_ROW_ID_BASE + 1));
        assert_eq!(ghosts.len(), 2);
        // pos=1 removes view slot 1 (victim=2). Remaining [G,0,1]; the
        // live id 1 at slot 2 becomes ghost+1; live id 0 stays (0 < pos).
        assert_eq!(
            view_order,
            vec![GHOST_ROW_ID_BASE, 0, GHOST_ROW_ID_BASE + 1]
        );
        // victim=2 -> orphan post-shift = 1 < store_len 2 -> hidden.
        assert_eq!(hidden, BTreeSet::from([1]));
    }

    /// `sorted_row_order` sorts ghost rows by their snapshot text
    /// alongside live entries — `ListView.Sort` orders every item.
    #[test]
    fn sorted_row_order_includes_ghost_rows() {
        let entries = vec![
            entry(0x5A, "z.mcr"), // "Z"
            entry(0x58, "a.mcr"), // "X"
        ];
        let ghosts = vec![entry(0x59, "m.mcr")]; // "Y"
        let ghost_id = GHOST_ROW_ID_BASE;
        let view_order = vec![0, ghost_id, 1];
        let hidden = BTreeSet::new();
        // Hotkey column ascending: X(0x58), Y(0x59 ghost), Z(0x5A) ->
        // live ids [1, 0] interleaved with the ghost by display text.
        let order = sorted_row_order(&entries, &ghosts, &view_order, &hidden, 0, true);
        assert_eq!(order, vec![1, ghost_id, 0]);
        // Macro column descending: z.mcr, m.mcr(ghost), a.mcr.
        let order = sorted_row_order(&entries, &ghosts, &view_order, &hidden, 1, false);
        assert_eq!(order, vec![0, ghost_id, 1]);
    }

    /// Sort keys are the displayed text, case-insensitively: digits
    /// order lexicographically (`macro10` before `macro2`), a
    /// case-only duplicate pair orders deterministically, a
    /// non-ASCII name orders by its decomposed base letter
    /// (`émacro` with the e-names, not past `missing`), and an entry
    /// whose file is missing still displays and sorts by its path
    /// text (only Play gates on existence). Equal hotkey text keeps
    /// the prior display order in BOTH directions (stable sort).
    #[test]
    fn sorted_row_order_text_keys_duplicates_unicode_missing() {
        let entries = vec![
            entry(0x58, "macro10.mcr"),
            entry(0x58, "Macro2.mcr"),
            entry(0x58, "macro2.mcr"),
            entry(0x58, "émacro.mcr"),
            entry(0x58, "missing-sort-pin.mcr"),
        ];
        assert!(!entries[4].macro_file_exists());
        assert_eq!(entries[4].path_display(), "missing-sort-pin.mcr");
        let hidden = BTreeSet::new();
        let view_order: Vec<usize> = (0..entries.len()).collect();
        let asc = sorted_row_order(&entries, &[], &view_order, &hidden, 1, true);
        assert_eq!(asc, vec![3, 0, 1, 2, 4]);
        let desc = sorted_row_order(&entries, &[], &view_order, &hidden, 1, false);
        assert_eq!(desc, vec![4, 2, 1, 0, 3]);
        // Every hotkey displays "X": ties keep the prior display
        // order ascending AND descending.
        let prior = vec![2, 0, 1, 4, 3];
        assert_eq!(
            sorted_row_order(&entries, &[], &prior, &hidden, 0, true),
            prior
        );
        assert_eq!(
            sorted_row_order(&entries, &[], &prior, &hidden, 0, false),
            prior
        );
    }

    /// Fold-only case variants group with their regular letter:
    /// plain lowercasing left `ſ`/`ı` untouched, so `ſ.mcr` sorted
    /// past `t.mcr` away from `S.mcr` and `ı.mcr` past `j.mcr`
    /// away from `I.mcr`. The ghost row folds by its snapshot the
    /// same way and keeps its prior place among exact ties in
    /// both directions (stable sort).
    #[test]
    fn sorted_row_order_folds_case_variant_letters() {
        let entries = vec![
            entry(0x58, "ſ.mcr"),
            entry(0x58, "t.mcr"),
            entry(0x58, "S.mcr"),
            entry(0x58, "ı.mcr"),
            entry(0x58, "j.mcr"),
            entry(0x58, "I.mcr"),
        ];
        let ghosts = vec![entry(0x58, "ſ.mcr")];
        let ghost_id = GHOST_ROW_ID_BASE;
        let hidden = BTreeSet::new();
        let view_order = vec![0, 1, 2, 3, 4, 5, ghost_id];
        let asc = sorted_row_order(&entries, &ghosts, &view_order, &hidden, 1, true);
        assert_eq!(asc, vec![5, 3, 4, 2, 0, ghost_id, 1]);
        let desc = sorted_row_order(&entries, &ghosts, &view_order, &hidden, 1, false);
        assert_eq!(desc, vec![1, 0, ghost_id, 2, 4, 3, 5]);
    }

    /// One visible macro name in its canonical spellings sorts as
    /// one name: the precomposed `Ế.mcr` used to land past
    /// `f.mcr` while its decomposed twin sorted beside `e.mcr`,
    /// and an NBSP name sorted away from its plain-space twin.
    /// Fold ties order by the encoded-bytes tie-break, so the
    /// order is deterministic in both directions.
    #[test]
    fn sorted_row_order_groups_canonical_spellings() {
        let entries = vec![
            entry(0x58, "f.mcr"),
            entry(0x58, "Ế.mcr"),
            entry(0x58, "e.mcr"),
            entry(0x58, "E\u{302}\u{301}.mcr"),
            entry(0x58, "a\u{a0}b.mcr"),
            entry(0x58, "a b.mcr"),
            entry(0x58, "a!b.mcr"),
        ];
        let hidden = BTreeSet::new();
        let view_order: Vec<usize> = (0..entries.len()).collect();
        // a b / a NBSP b (fold tie, bytes order), a!b, e, the two
        // Ế spellings (fold tie, bytes order), f.
        let asc = sorted_row_order(&entries, &[], &view_order, &hidden, 1, true);
        assert_eq!(asc, vec![5, 4, 6, 2, 3, 1, 0]);
        let desc = sorted_row_order(&entries, &[], &view_order, &hidden, 1, false);
        assert_eq!(desc, vec![0, 1, 3, 2, 6, 4, 5]);
    }

    /// With the anchor gone but a multi-selection surviving (the
    /// anchored row was deleted, or a marquee selected without
    /// anchoring), keyboard actions start from the first selected
    /// row in VIEW order — under a sort that is not the smallest
    /// selected entry id.
    #[test]
    fn focus_position_falls_back_to_first_selected_in_view_order() {
        // Sorted view: entry 2 shows first, entry 0 second.
        let view_order = vec![2, 0, 1];
        let selection = BTreeSet::from([0, 2]);
        assert_eq!(focus_position(&view_order, &selection, None), Some(0));
        // A live anchor wins over the selection fallback.
        assert_eq!(focus_position(&view_order, &selection, Some(1)), Some(2));
        // An anchor with no row (hidden orphan) falls back too.
        assert_eq!(focus_position(&view_order, &selection, Some(9)), Some(0));
        // Nothing selected or anchored: no focus position.
        assert_eq!(focus_position(&view_order, &BTreeSet::new(), None), None);
    }

    /// A plain click on the empty list area below the last row clears
    /// the selection and the anchor (the desktop UI `ListView`
    /// `WM_LBUTTONDOWN` outside any item) — otherwise Play keeps
    /// replaying the stale selection and an empty-area double-click
    /// opens the editor on it. Ctrl/Shift empty-area clicks keep the
    /// selection, like the recorder's command list.
    #[test]
    fn empty_area_click_clears_selection() {
        let view_order = vec![2, 0, 1];
        let selection = BTreeSet::from([0, 2]);
        let (sel, anchor) = click_selection(&view_order, &selection, Some(2), -1, false, false);
        assert!(sel.is_empty());
        assert_eq!(anchor, None);
        // Ctrl/Shift are filtered Slint-side, but the transition must
        // not clear if they ever arrive with the sentinel.
        for (ctrl, shift) in [(true, false), (false, true)] {
            let (sel, anchor) = click_selection(&view_order, &selection, Some(2), -1, ctrl, shift);
            assert_eq!(sel, selection);
            assert_eq!(anchor, Some(2));
        }
        // Row clicks still behave: plain replaces + anchors, Ctrl
        // toggles + anchors on the clicked row (here entry 2, which
        // was already the anchor).
        let (sel, anchor) = click_selection(&view_order, &selection, Some(2), 2, false, false);
        assert_eq!(sel, BTreeSet::from([1]));
        assert_eq!(anchor, Some(1));
        let (sel, anchor) = click_selection(&view_order, &selection, Some(2), 0, true, false);
        assert_eq!(sel, BTreeSet::from([0]));
        assert_eq!(anchor, Some(2));
    }

    /// Ctrl+click starts a new range: it moves the anchor (selection
    /// mark / focused item) to the clicked row, like the recorder's
    /// command list — otherwise a following Shift+click ranges from a
    /// stale anchor (or, when Ctrl+click is the first interaction,
    /// from no anchor at all and selects only the Shift-clicked row),
    /// and Space/arrow/type-ahead fall back to the smallest selected
    /// entry id instead of the row the user last clicked. Sorted view
    /// rows show entries [2, 0, 1, 3].
    #[test]
    fn ctrl_click_anchors_following_shift_range() {
        let view_order = vec![2, 0, 1, 3];
        // Ctrl+click as the first interaction anchors on entry 0...
        let (sel, anchor) = click_selection(&view_order, &BTreeSet::new(), None, 1, true, false);
        assert_eq!(sel, BTreeSet::from([0]));
        assert_eq!(anchor, Some(0));
        // ...so Shift+click on the last row selects rows 1..=3.
        let (sel, anchor) = click_selection(&view_order, &sel, anchor, 3, false, true);
        assert_eq!(sel, BTreeSet::from([0, 1, 3]));
        assert_eq!(anchor, Some(0));
        // A Ctrl+click after a plain click re-anchors too: the range
        // runs from the Ctrl-clicked row, not the plain-clicked one.
        let (sel, anchor) = click_selection(&view_order, &BTreeSet::new(), None, 0, false, false);
        let (sel, anchor) = click_selection(&view_order, &sel, anchor, 2, true, false);
        assert_eq!(sel, BTreeSet::from([1, 2]));
        assert_eq!(anchor, Some(1));
        let (sel, _) = click_selection(&view_order, &sel, anchor, 3, false, true);
        assert_eq!(sel, BTreeSet::from([1, 3]));
    }

    /// Ctrl+Shift+click adds the anchor..=clicked VIEW range to the
    /// existing selection instead of replacing it, like the
    /// recorder's command list: rows picked with earlier Ctrl+clicks
    /// must survive, and the anchor stays put so the range can be
    /// re-extended. A stale/missing anchor leaves no range origin, so
    /// Ctrl+Shift falls back to the Ctrl toggle and plain Shift to a
    /// plain click — both anchoring on the clicked row, or every
    /// later Shift+click would keep selecting only its own row.
    /// Selected ids with no row in the current view are stale (the
    /// list shrank under the selection) and must not ride along on
    /// Ctrl paths as phantom selected entries; a ghost row still in
    /// the view is a real row and survives. Sorted view rows show
    /// entries [4, 0, 1, 2, 3].
    #[test]
    fn ctrl_shift_click_adds_range_and_drops_stale_rows() {
        let view_order = vec![4, 0, 1, 2, 3];
        // Entry 4 (row 0) was Ctrl-picked, anchor is entry 1 (row 2):
        // Ctrl+Shift on the last row unions rows 2..=4 with {4, 1}.
        let (sel, anchor) =
            click_selection(&view_order, &BTreeSet::from([4, 1]), Some(1), 4, true, true);
        assert_eq!(sel, BTreeSet::from([1, 2, 3, 4]));
        assert_eq!(anchor, Some(1));
        // Anchor kept: a following plain Shift+click re-extends from
        // entry 1 and replaces with just that range.
        let (sel, anchor) = click_selection(&view_order, &sel, anchor, 3, false, true);
        assert_eq!(sel, BTreeSet::from([1, 2]));
        assert_eq!(anchor, Some(1));
        // Same upwards, overlapping the existing selection.
        let (sel, anchor) =
            click_selection(&view_order, &BTreeSet::from([3, 1]), Some(1), 0, true, true);
        assert_eq!(sel, BTreeSet::from([0, 1, 3, 4]));
        assert_eq!(anchor, Some(1));
        // Stale anchor: Ctrl+Shift toggles like Ctrl+click (existing
        // picks survive) and re-anchors on the clicked row.
        let (sel, anchor) =
            click_selection(&view_order, &BTreeSet::from([4]), Some(99), 1, true, true);
        assert_eq!(sel, BTreeSet::from([0, 4]));
        assert_eq!(anchor, Some(0));
        // No anchor (Shift+click as the first interaction): selects
        // only the clicked row but anchors there, so the next
        // Shift+click ranges from it instead of starting over.
        let (sel, anchor) =
            click_selection(&view_order, &BTreeSet::from([4]), None, 2, false, true);
        assert_eq!(sel, BTreeSet::from([1]));
        assert_eq!(anchor, Some(1));
        let (sel, anchor) = click_selection(&view_order, &sel, anchor, 4, false, true);
        assert_eq!(sel, BTreeSet::from([1, 2, 3]));
        assert_eq!(anchor, Some(1));
        // Stale selected ids (no row in the view) drop on Ctrl and
        // Ctrl+Shift paths instead of riding along as phantoms.
        let (sel, _) = click_selection(
            &view_order,
            &BTreeSet::from([4, 99]),
            Some(4),
            1,
            true,
            false,
        );
        assert_eq!(sel, BTreeSet::from([0, 4]));
        let (sel, _) = click_selection(
            &view_order,
            &BTreeSet::from([4, 99]),
            Some(1),
            4,
            true,
            true,
        );
        assert_eq!(sel, BTreeSet::from([1, 2, 3, 4]));
        // A ghost row still in the view is not stale: Ctrl+clicking
        // another row keeps it selected.
        let ghost = GHOST_ROW_ID_BASE;
        let view_order = vec![ghost, 0, 1];
        let (sel, _) = click_selection(
            &view_order,
            &BTreeSet::from([ghost]),
            Some(ghost),
            2,
            true,
            false,
        );
        assert_eq!(sel, BTreeSet::from([1, ghost]));
    }

    /// Right-click on an already-selected row keeps the
    /// multi-selection but moves the anchor (focused item) to that
    /// row, like the recorder's command list — otherwise a following
    /// Shift+click/Shift+arrow ranges from the stale plain-click
    /// anchor and Delete/Play act on entries outside the intended
    /// range, and Space/arrow/type-ahead start from the wrong row.
    /// Sorted view rows show entries [2, 0, 1, 3].
    #[test]
    fn right_click_on_selected_row_moves_anchor_only() {
        let view_order = vec![2, 0, 1, 3];
        // Plain click row 0, Shift+click row 2: rows 0..=2 selected,
        // anchor still entry 2 (row 0).
        let (sel, anchor) = click_selection(&view_order, &BTreeSet::new(), None, 0, false, false);
        let (sel, anchor) = click_selection(&view_order, &sel, anchor, 2, false, true);
        assert_eq!(sel, BTreeSet::from([0, 1, 2]));
        assert_eq!(anchor, Some(2));
        // Right-click the selected row 2: selection untouched, anchor
        // moves to entry 1.
        let anchor = focus_changed_anchor(&view_order, anchor, 2);
        assert_eq!(anchor, Some(1));
        // Shift+click the last row now ranges rows 2..=3 only, not
        // the whole list from the stale row-0 anchor.
        let (sel, anchor) = click_selection(&view_order, &sel, anchor, 3, false, true);
        assert_eq!(sel, BTreeSet::from([1, 3]));
        assert_eq!(anchor, Some(1));
        // Out-of-range rows keep the current anchor.
        assert_eq!(focus_changed_anchor(&view_order, anchor, -1), Some(1));
        assert_eq!(focus_changed_anchor(&view_order, anchor, 99), Some(1));
    }

    /// Right-click on an UNSELECTED row selects under the cursor
    /// exactly like a left click (the Slint side routes it through
    /// `selection-changed` with the live modifiers, pinned in
    /// `dialog_shell`'s right-click parity test): plain collapses
    /// the multi-selection onto that row and anchors there, Ctrl
    /// toggles it into the selection and re-anchors, Shift ranges
    /// from the existing anchor without moving it. A Ctrl/Shift
    /// right-click on an already-selected row never reaches this
    /// path — the Slint branch sends `focus-changed` instead, so it
    /// cannot toggle the row off or re-range. Sorted view rows show
    /// entries [2, 0, 1, 3].
    #[test]
    fn right_click_on_unselected_row_selects_under_cursor() {
        let view_order = vec![2, 0, 1, 3];
        // Plain right-click row 1 (entry 0) with rows 0+2 selected:
        // selection collapses to entry 0, anchor follows — Delete
        // then removes only that row, Play replays only it.
        let (sel, anchor) = click_selection(
            &view_order,
            &BTreeSet::from([2, 1]),
            Some(2),
            1,
            false,
            false,
        );
        assert_eq!(sel, BTreeSet::from([0]));
        assert_eq!(anchor, Some(0));
        // Ctrl+right-click the unselected last row (entry 3): it
        // joins the selection and becomes the anchor, so a following
        // Shift+click ranges from there.
        let (sel, anchor) = click_selection(&view_order, &sel, anchor, 3, true, false);
        assert_eq!(sel, BTreeSet::from([0, 3]));
        assert_eq!(anchor, Some(3));
        // Shift+right-click the unselected first row (entry 2):
        // range from the anchor row to it, anchor unmoved.
        let (sel, anchor) = click_selection(&view_order, &sel, anchor, 0, false, true);
        assert_eq!(sel, BTreeSet::from([0, 1, 2, 3]));
        assert_eq!(anchor, Some(3));
    }

    /// Shift+arrow after a right-click on a selected row ranges
    /// from the right-clicked row: the focus move makes it both the
    /// keyboard position (`key_navigate` derives the focus row from
    /// the anchor, pinned below) and the range anchor, so
    /// Shift+Down extends one row past it instead of re-ranging from
    /// the stale plain-click anchor (which would reselect rows the
    /// user had already ranged over, and Delete would take them
    /// too). The arrow step itself is `key_navigate` computing
    /// anchor_pos +/- 1 and handing it to the same shift transition
    /// exercised here; a live-window version needs the X11 xkb
    /// library this VM lacks, like the other harness tests.
    #[test]
    fn shift_arrow_after_right_click_ranges_from_clicked_row() {
        let view_order = vec![0, 1, 2, 3, 4];
        // Plain click row 0, Shift+click row 2: rows 0..=2 selected,
        // anchor still row 0.
        let (sel, anchor) = click_selection(&view_order, &BTreeSet::new(), None, 0, false, false);
        let (sel, anchor) = click_selection(&view_order, &sel, anchor, 2, false, true);
        assert_eq!(sel, BTreeSet::from([0, 1, 2]));
        assert_eq!(anchor, Some(0));
        // Right-click the selected row 2: selection (the Delete/Play
        // target set) untouched, anchor moves to row 2.
        let anchor = focus_changed_anchor(&view_order, anchor, 2);
        assert_eq!(sel, BTreeSet::from([0, 1, 2]));
        assert_eq!(anchor, Some(2));
        // Shift+Down: target row is anchor_pos + 1 = 3, range 2..=3.
        let (sel, anchor) = click_selection(&view_order, &sel, anchor, 3, false, true);
        assert_eq!(sel, BTreeSet::from([2, 3]));
        assert_eq!(anchor, Some(2));
        // Shift+Up: target row is anchor_pos - 1 = 1, range 1..=2.
        let (sel, anchor) = click_selection(&view_order, &sel, anchor, 1, false, true);
        assert_eq!(sel, BTreeSet::from([1, 2]));
        assert_eq!(anchor, Some(2));
        // Source pin: `key_navigate` really does take its keyboard
        // position from `focus_position` (anchor first, selection
        // only as fallback — pinned directly by
        // `focus_position_falls_back_to_first_selected_in_view_order`),
        // which is what makes the right-click focus move steer the
        // next arrow press.
        let src = include_str!("openrecorder-launcher.rs");
        let nav = src
            .split(concat!("fn key", "_navigate("))
            .nth(1)
            .and_then(|rest| rest.split(concat!("fn type", "_ahead_active(")).next())
            .expect("key_navigate fn body");
        assert!(
            nav.contains("focus_position(&st.view_order, &st.selection, st.focus.or(st.anchor))"),
            "key_navigate must derive its focus position from the focused row"
        );
    }

    /// Shift+arrow must extend/shrink the range from the FOCUSED
    /// end, not re-derive the step from the anchor: the focused
    /// item and the selection anchor are different ListView state
    /// (the recorder keeps `current` and `selection_anchor`
    /// apart). With only the anchor tracked, the second
    /// Shift+Down recomputed anchor+1 and the range never grew
    /// past one row, Shift+Up then ranged ABOVE the anchor
    /// instead of shrinking, a plain Down jumped back to
    /// anchor+1, and Ctrl+Down (focus-only move) dragged the
    /// anchor along so the next Shift+Down ranged from the
    /// focused row instead of the original anchor — Delete/Play
    /// then acted on a different set than the user ranged over.
    #[test]
    fn shift_arrow_extends_and_shrinks_from_focused_end() {
        openrecorder_ui::ui_test_harness::run_on_ui_thread(
            shift_arrow_extends_and_shrinks_from_focused_end_body,
        );
    }

    fn shift_arrow_extends_and_shrinks_from_focused_end_body() {
        use openrecorder_engine::backends::MockHost;
        use openrecorder_engine::settings::Settings;
        use openrecorder_ui::launcher::LauncherStore;
        let runtime = LauncherRuntime::with_hosts(
            LauncherStore {
                entries: (0..5)
                    .map(|i| entry(0x41 + i, &format!("m{i}.mcr")))
                    .collect(),
                start_minimized: true,
            },
            Arc::new(MockHost::new()),
            Box::new(MockHost::new()),
            Settings::default(),
        );
        let state = Rc::new(RefCell::new(LauncherState::new(runtime)));
        let window = super::LauncherWindow::new().unwrap();
        state.borrow_mut().refresh_rows(&window);
        // Plain click row 1, then Shift+Down twice: rows 1..=3.
        super::selection_changed(&state, &window, 1, false, false);
        super::key_navigate(&state, &window, 1, 2);
        assert_eq!(state.borrow().selection, BTreeSet::from([1, 2]));
        super::key_navigate(&state, &window, 1, 2);
        assert_eq!(
            state.borrow().selection,
            BTreeSet::from([1, 2, 3]),
            "second Shift+Down must extend past the first"
        );
        assert_eq!(state.borrow().anchor, Some(1));
        // Shift+Up shrinks back toward the anchor.
        super::key_navigate(&state, &window, 0, 2);
        assert_eq!(state.borrow().selection, BTreeSet::from([1, 2]));
        // Plain Down steps from the focused end (row 2), not the anchor.
        super::key_navigate(&state, &window, 1, 0);
        assert_eq!(state.borrow().selection, BTreeSet::from([3]));
        // Ctrl+Down moves only the focus; the following Shift+Down
        // still ranges from the anchor (row 1) through the new
        // focused end (row 3).
        super::selection_changed(&state, &window, 1, false, false);
        super::key_navigate(&state, &window, 1, 1);
        assert_eq!(state.borrow().selection, BTreeSet::from([1]));
        assert_eq!(state.borrow().anchor, Some(1));
        super::key_navigate(&state, &window, 1, 2);
        assert_eq!(state.borrow().selection, BTreeSet::from([1, 2, 3]));
        assert_eq!(state.borrow().anchor, Some(1));
    }

    /// Marquee (selection rectangle) drag from the empty client area —
    /// comctl32 ListView default, same as the recorder's command list.
    /// The rectangle reports VIEW rows; the selection stores entry ids,
    /// so a sorted view (and ghost rows) must map through `view_order`.
    /// Plain replaces, Ctrl/Shift unions with the pre-drag snapshot,
    /// an empty rectangle clears (plain) / keeps (additive).
    #[test]
    fn marquee_selection_maps_view_rows_to_entry_ids() {
        // Sorted view: rows show entries [2, 0, 1]; pre-drag selection
        // is entry 2 (row 0), anchor entry 2.
        let view_order = vec![2, 0, 1];
        let base = BTreeSet::from([2]);
        // Plain marquee over rows 1..=2 replaces with entries {0, 1},
        // anchor = first intersected row's entry.
        let (sel, anchor) = marquee_selection(&view_order, &base, Some(2), 1, 2, false);
        assert_eq!(sel, BTreeSet::from([0, 1]));
        assert_eq!(anchor, Some(0));
        // Ctrl marquee unions with the snapshot instead.
        let (sel, anchor) = marquee_selection(&view_order, &base, Some(2), 1, 2, true);
        assert_eq!(sel, BTreeSet::from([0, 1, 2]));
        assert_eq!(anchor, Some(0));
        // Empty rectangle: plain clears + drops anchor, additive keeps
        // the snapshot untouched (Escape restore relies on the same
        // snapshot in the handler).
        let (sel, anchor) = marquee_selection(&view_order, &base, Some(2), -1, -1, false);
        assert!(sel.is_empty());
        assert_eq!(anchor, None);
        let (sel, anchor) = marquee_selection(&view_order, &base, Some(2), -1, -1, true);
        assert_eq!(sel, base);
        assert_eq!(anchor, Some(2));
        // Bounds past the end intersect the view; ghost ids pass through.
        let ghost = GHOST_ROW_ID_BASE + 0;
        let view_order = vec![0, ghost];
        let (sel, anchor) = marquee_selection(&view_order, &BTreeSet::new(), None, 0, 99, false);
        assert_eq!(sel, BTreeSet::from([0, ghost]));
        assert_eq!(anchor, Some(0));

        // Bounds intersect the row range exactly like the command
        // list (sorted view [2, 0, 1] again): a partially negative
        // range selects its in-range rows, while a rectangle wholly
        // past either end selects nothing instead of clamping onto
        // the first/last row.
        let view_order = vec![2, 0, 1];
        let (sel, anchor) = marquee_selection(&view_order, &base, Some(2), -3, 1, false);
        assert_eq!(sel, BTreeSet::from([0, 2]));
        assert_eq!(anchor, Some(2));
        let (sel, anchor) = marquee_selection(&view_order, &base, Some(2), 3, 9, false);
        assert!(sel.is_empty());
        assert_eq!(anchor, None);
        let (sel, anchor) = marquee_selection(&view_order, &base, Some(2), -9, -6, false);
        assert!(sel.is_empty());
        assert_eq!(anchor, None);
        // Additive wholly-past-end keeps the snapshot and its anchor;
        // inverted bounds intersect nothing either.
        let (sel, anchor) = marquee_selection(&view_order, &base, Some(2), 3, 9, true);
        assert_eq!(sel, base);
        assert_eq!(anchor, Some(2));
        let (sel, anchor) = marquee_selection(&view_order, &base, Some(2), 2, 1, false);
        assert!(sel.is_empty());
        assert_eq!(anchor, None);
        // Shrink recomputes from the same snapshot: a wide rectangle
        // narrowed mid-drag deselects rows it no longer covers
        // (plain), while additive keeps the snapshot rows.
        let (sel, _) = marquee_selection(&view_order, &base, Some(2), 0, 2, false);
        assert_eq!(sel, BTreeSet::from([0, 1, 2]));
        let (sel, anchor) = marquee_selection(&view_order, &base, Some(2), 0, 0, false);
        assert_eq!(sel, BTreeSet::from([2]));
        assert_eq!(anchor, Some(2));
        let (sel, _) = marquee_selection(&view_order, &base, Some(2), 1, 1, true);
        assert_eq!(sel, BTreeSet::from([0, 2]));
    }

    /// Tray creation can fail at startup for a transient reason —
    /// no StatusNotifierWatcher yet on Linux (shell/extension still
    /// starting), Explorer not up yet on Windows at logon — while
    /// the host appears seconds later. The launcher must retry
    /// creation from the tick instead of running tray-less for the
    /// whole session (minimise-to-tray degraded to plain minimise,
    /// StartMinimized ignored) until a manual restart. Guard the
    /// wiring at source level: the tick body must attempt
    /// `LauncherTray::new` again, not only the startup path.
    #[test]
    fn tick_retries_tray_creation_after_startup_failure() {
        let bin = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src/bin/openrecorder-launcher.rs");
        let text = std::fs::read_to_string(bin).unwrap();
        // `concat!` so the guard strings themselves do not count as
        // call sites / definitions in the source being checked.
        let attempts = text
            .matches(concat!("openrecorder_ui::tray::LauncherTray::", "new()"))
            .count();
        assert!(
            attempts >= 2,
            "tray creation is only attempted at startup ({attempts} call site); \
             a transient startup failure loses the tray for the whole session"
        );
        assert!(
            text.contains(concat!("fn tray_creation_retry_", "due")),
            "tick never checks whether a tray-creation retry is due"
        );
    }

    /// A tray whose service died mid-session (the Linux
    /// StatusNotifier service thread ended) can never show an
    /// icon again: if the creation retry only fired while the
    /// slot was empty, that dead tray would sit in the slot and
    /// minimise-to-tray would stay degraded to a plain minimise
    /// for the whole session — and a window already hidden to
    /// the tray would be stranded behind an icon that no longer
    /// exists. Recreation must be due for a dead tray at the
    /// same cadence as for a missing one, while a healthy tray
    /// is never recreated (a watcher-offline tray recovers in
    /// place and must not churn registrations).
    #[test]
    fn tray_creation_retry_covers_dead_service() {
        // Missing tray: due once the cadence elapses.
        assert!(!tray_creation_retry_due(false, false, 0));
        assert!(tray_creation_retry_due(
            false,
            false,
            TRAY_CREATION_RETRY_TICKS
        ));
        // Dead tray in the slot: same cadence, not never.
        assert!(!tray_creation_retry_due(true, true, 0));
        assert!(tray_creation_retry_due(
            true,
            true,
            TRAY_CREATION_RETRY_TICKS
        ));
        // Healthy tray: never recreated, however long it lives.
        assert!(!tray_creation_retry_due(true, false, u32::MAX));
    }

    /// Save-on-exit failure must not silently quit and drop every
    /// hotkey change made this session (the old code only eprintln'd,
    /// invisible in the GUI): exit proceeds only on save success or
    /// an explicit "exit anyway" confirmation.
    #[test]
    fn save_failure_blocks_exit_until_confirmed() {
        use std::cell::Cell;
        let asked = Cell::new(false);
        assert!(should_exit_after_save(Ok(()), |_| {
            asked.set(true);
            false
        }));
        assert!(!asked.get(), "no prompt when the save succeeded");

        let err = || {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "ro",
            ))
        };
        assert!(!should_exit_after_save(err(), |_| false));
        assert!(should_exit_after_save(err(), |_| true));
    }

    fn state_for_exit_latch_test() -> Rc<RefCell<LauncherState>> {
        let runtime = LauncherRuntime::with_hosts(
            openrecorder_ui::launcher::LauncherStore {
                entries: Vec::new(),
                start_minimized: true,
            },
            Arc::new(openrecorder_engine::backends::MockHost::new()),
            Box::new(openrecorder_engine::backends::MockHost::new()),
            openrecorder_engine::Settings::default(),
        );
        Rc::new(RefCell::new(LauncherState::new(runtime)))
    }

    /// The exit save/confirm runs with the owner latched modal, and
    /// the latch must come off afterwards even when the save or the
    /// prompt panics (the native prompt's modal loop is panic-capable,
    /// same as `delete_selected`'s confirm): a latched `dialog_open`
    /// left behind vetoes the OS close and deadens every owner
    /// handler, so the window could never be closed or used again —
    /// only a tray Exit retry would remain. A dialog that was already
    /// modal before the exit attempt stays modal.
    #[test]
    fn exit_prompt_latch_restores_after_panic() {
        let state = state_for_exit_latch_test();
        // Latched while the prompt runs, restored on the normal path.
        let latched = with_exit_prompt_latched(&state, || {
            let st = state.borrow();
            (st.dialog_open, st.exit_prompt_open)
        });
        assert_eq!(latched, (true, true));
        assert!(!state.borrow().dialog_open);
        assert!(!state.borrow().exit_prompt_open);

        // Panic inside the prompt: flags restored before it resumes.
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            with_exit_prompt_latched(&state, || panic!("prompt blew up"))
        }));
        assert!(panicked.is_err());
        assert!(
            !state.borrow().dialog_open,
            "panic in exit prompt latched dialog_open"
        );
        assert!(
            !state.borrow().exit_prompt_open,
            "panic in exit prompt latched exit_prompt_open"
        );

        // Pre-existing modal dialog survives an exit attempt + panic.
        state.borrow_mut().dialog_open = true;
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            with_exit_prompt_latched(&state, || panic!("prompt blew up"))
        }));
        assert!(panicked.is_err());
        assert!(state.borrow().dialog_open);
        assert!(!state.borrow().exit_prompt_open);
    }

    /// Tray "Show" (or double-click / ShowMe) landing while a modal
    /// is up — reachable via the exit save/confirm prompt, whose
    /// nested modal loop lets the tick poll the tray while the
    /// launcher is still hidden to it — must not clear `hidden` and
    /// hide the tray icon without showing the window: answering
    /// "No" to the exit prompt would then strand the launcher with
    /// neither window nor tray icon. The restore is deferred until
    /// the modal closes instead; a show for an already-presented
    /// owner (dialog over a shown window) keeps the immediate
    /// property-set behaviour and latches nothing.
    #[test]
    fn tray_show_while_modal_and_tray_hidden_is_deferred_not_stranded() {
        let state = state_for_exit_latch_test();
        {
            let mut st = state.borrow_mut();
            // Modal up, window hidden to the tray: defer, keep pulse.
            assert!(st.defer_show_if_modal(true, true, true));
            // Still modal: not yet applicable, and not consumed.
            assert_eq!(st.take_pending_show(true), None);
            assert_eq!(st.take_pending_show(true), None);
            // Modal closed: the deferred restore applies once.
            assert_eq!(st.take_pending_show(false), Some(true));
            assert_eq!(st.take_pending_show(false), None);
            // Dialog over a shown window: no deferral.
            assert!(!st.defer_show_if_modal(true, false, false));
            assert_eq!(st.take_pending_show(false), None);
            // No modal: show immediately, latch nothing.
            assert!(!st.defer_show_if_modal(false, true, false));
            assert_eq!(st.take_pending_show(false), None);
        }
    }

    /// "Minimize to tray" with no tray to restore from (Linux has no
    /// tray backend; creation can also fail on Windows/macOS) must
    /// still minimize normally — the old code silently undid the
    /// hide and the button appeared dead. A modal dialog still
    /// blocks every form of minimize.
    #[test]
    fn minimize_to_tray_without_tray_minimizes_normally() {
        assert_eq!(
            minimize_to_tray_action(false, true),
            MinimizeToTrayAction::HideToTray
        );
        assert_eq!(
            minimize_to_tray_action(false, false),
            MinimizeToTrayAction::Minimize
        );
        assert_eq!(
            minimize_to_tray_action(true, true),
            MinimizeToTrayAction::Ignore
        );
        assert_eq!(
            minimize_to_tray_action(true, false),
            MinimizeToTrayAction::Ignore
        );
    }

    /// Hiding to the tray must not strand the window: the tray icon
    /// has to be shown (and its show must have succeeded) BEFORE the
    /// window hides. On Linux the StatusNotifierWatcher can die
    /// between the `is_available` guard and the hide; if the window
    /// hides first and the icon's visible flag is only set after,
    /// `watcher_offline` sees "icon not shown", queues no restore,
    /// and the hidden window has no restore path. Likewise a failed
    /// icon show (macOS status-item creation, a dead Linux tray
    /// service) must fall back to a plain minimise, not be swallowed
    /// after the window is already gone. Guard the wiring at source
    /// level: `set_visible` reports success on both backends and no
    /// call site shows the icon as a bare unchecked statement.
    #[test]
    fn hide_to_tray_checks_icon_show_before_hiding() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let bin = std::fs::read_to_string(root.join("src/bin/openrecorder-launcher.rs")).unwrap();
        let tray = std::fs::read_to_string(root.join("src/tray.rs")).unwrap();
        // `concat!` so the guard strings themselves do not count.
        let reporting = tray
            .matches(concat!(
                "pub fn set_visible(&self, visible: bool) -> ",
                "bool"
            ))
            .count();
        assert_eq!(
            reporting, 2,
            "both tray backends must report whether showing the icon succeeded"
        );
        for bare in [
            concat!("t.set_visible(", "true);"),
            concat!("t.set_visible(", "minimized);"),
        ] {
            assert!(
                !bin.lines().any(|line| line.trim() == bare),
                "unchecked tray-icon show `{bare}` can hide the window \
                 behind an icon that never appeared"
            );
        }
    }

    /// A panic while opening the edit dialog (after the dialog
    /// suspend dropped every launcher hotkey) must restore
    /// the same state the Cancel/show-failure paths restore:
    /// `dialog_open` unlatched, hotkeys re-armed, and the btnNew
    /// placeholder row removed instead of persisting on exit.
    /// Otherwise every launcher hotkey stays dead until some later
    /// re-arm (playback finish / next dialog close).
    #[test]
    fn edit_dialog_open_failure_rearms_hotkeys_and_drops_placeholder() {
        use openrecorder_engine::backends::MockHost;
        use openrecorder_engine::settings::Settings;
        use openrecorder_ui::launcher::LauncherStore;
        use openrecorder_ui::launcher_runtime::LauncherRuntime;

        let mut platform = MockHost::new();
        platform.hotkey_registration_ok = true;
        let runtime = LauncherRuntime::with_hosts(
            LauncherStore {
                entries: vec![entry(0x58, "a.mcr")],
                start_minimized: true,
            },
            Arc::new(platform),
            Box::new(MockHost::new()),
            Settings::default(),
        );
        runtime.register_all();
        assert!(runtime.entries()[0].registered);
        // btnNew placeholder appended, dialog opens (hotkeys dropped),
        // then wiring/show panics.
        let placeholder = runtime.add_entry(HotkeyEntry::default());
        let state = Rc::new(RefCell::new(LauncherState::new(runtime)));
        state.borrow_mut().dialog_open = true;
        state.borrow().runtime.suspend_hotkeys_for_dialog();
        assert!(!state.borrow().runtime.entries()[0].registered);

        recover_edit_dialog_open_failure(&state, placeholder, true, &slint::Weak::default());

        let st = state.borrow();
        assert!(!st.dialog_open);
        assert_eq!(st.runtime.entries_len(), 1, "placeholder row removed");
        assert!(
            st.runtime.entries()[0].registered,
            "hotkeys re-armed after open failure"
        );
    }

    /// The Settings dialog captures a new abort chord, so every
    /// launcher chord (live entry, ghost, abort/pause) must be
    /// suspended while it is open — otherwise pressing an entry
    /// chord to capture it launches that macro instead (the edit
    /// dialog and the main Settings dialog both suspend their
    /// hotkeys this way). Every close path must re-arm, while a
    /// conflict/persist error keeps the dialog open and must NOT
    /// re-arm. The dialog itself needs a display, so the wiring
    /// is pinned at source level.
    #[test]
    fn settings_dialog_suspends_entry_hotkeys_while_open() {
        let src = include_str!("openrecorder-launcher.rs");
        let open = src
            .find(concat!("fn open_settings", "_dialog"))
            .expect("settings opener");
        let end = src[open..]
            .find(concat!("fn set_dock", "_icon"))
            .map(|i| open + i)
            .unwrap_or(src.len());
        let body = &src[open..end];
        assert!(
            body.contains(concat!("runtime.", "suspend_hotkeys_for_dialog()")),
            "opening Settings must suspend every launcher chord so \
             capturing the abort chord cannot launch a macro or \
             abort a run"
        );
        // Close paths: open panic, create failure, OK success,
        // OK panic, Cancel, window X, show failure.
        assert_eq!(
            body.matches(concat!("close_settings", "_dialog(&state)"))
                .count(),
            7,
            "every Settings close path must re-arm entry hotkeys"
        );
    }

    /// Just-added rows append at the end of the view (even under a
    /// sort), so the file-drop and New-hotkey-OK paths must scroll
    /// the row they select into view — selection alone leaves it
    /// below the viewport on a long list, and Edit/Delete/Play
    /// then act on an invisible row. The position mapping is
    /// exercised directly; the two window-bound call sites are
    /// pinned at source level.
    #[test]
    fn added_rows_scroll_into_view() {
        // Sorted view with a ghost row: positions are view rows,
        // not entry indices.
        let view = [2, GHOST_ROW_ID_BASE, 0, 1, 3];
        assert_eq!(view_position_of(&view, 3), Some(4));
        assert_eq!(view_position_of(&view, 2), Some(0));
        assert_eq!(view_position_of(&view, GHOST_ROW_ID_BASE), Some(1));
        // Hidden orphan / stale id has no row to reveal.
        assert_eq!(view_position_of(&view, 9), None);
        assert_eq!(view_position_of(&[], 0), None);

        // Needle assembled so this test's own source does not
        // count as a call site: definition + drop + New-OK.
        let src = include_str!("openrecorder-launcher.rs");
        let call = concat!("scroll_to", "_row_id(");
        assert!(
            src.matches(call).count() >= 3,
            "file drop and New-hotkey OK must both reveal the added row"
        );
    }

    /// A re-sort moves the selected row's view position while the
    /// viewport stays put, so the sort handler must reveal the
    /// focused/selected row (minimum scroll) — otherwise
    /// Edit/Delete/Play/Space act on an invisible selection. The
    /// target choice is exercised directly; the window-bound call
    /// site is pinned at source level.
    #[test]
    fn sort_reveals_selection() {
        // Sorted view with a ghost row: ids are entry/ghost ids,
        // positions are view rows.
        let view = [2, GHOST_ROW_ID_BASE, 0, 1, 3];
        // Anchor (focused item) wins, even when not selected
        // (Ctrl+click deselect / right-click focus).
        assert_eq!(
            sort_reveal_target(&view, &BTreeSet::from([0, 3]), Some(1)),
            Some(1)
        );
        assert_eq!(
            sort_reveal_target(&view, &BTreeSet::new(), Some(GHOST_ROW_ID_BASE)),
            Some(GHOST_ROW_ID_BASE)
        );
        // No anchor: first selected in VIEW order (2 at row 0),
        // not the smallest entry id (0).
        assert_eq!(
            sort_reveal_target(&view, &BTreeSet::from([0, 2]), None),
            Some(2)
        );
        // Stale anchor (hidden orphan / deleted id) falls back to
        // the selection instead of revealing nothing.
        assert_eq!(
            sort_reveal_target(&view, &BTreeSet::from([3]), Some(9)),
            Some(3)
        );
        // Nothing selected or focused: keep the viewport as-is.
        assert_eq!(sort_reveal_target(&view, &BTreeSet::new(), None), None);
        assert_eq!(sort_reveal_target(&[], &BTreeSet::from([0]), Some(0)), None);

        // Needle assembled so this test's own source does not
        // count as a call site: definition + sort handler.
        let src = include_str!("openrecorder-launcher.rs");
        let call = concat!("sort_reveal", "_target(");
        assert!(
            src.matches(call).count() >= 2,
            "sort handler must reveal the focused/selected row"
        );
    }

    /// Shrinking the window keeps the scroll offset, so a
    /// focused/selected row near the viewport bottom is cut off
    /// and Edit/Delete/Play/Space act on it invisibly. The tick
    /// must reveal it (minimum scroll) — but only when the shrink
    /// itself hid it, never yanking back a row the user scrolled
    /// away from. Row pitch 17px: row 9 spans y 153..170.
    #[test]
    fn shrink_reveals_selection() {
        let view: Vec<usize> = (0..20).collect();
        let sel = BTreeSet::from([9]);
        // Exactly fitting at 170px, cut off at 136px: reveal.
        assert_eq!(
            resize_reveal_target(&view, &sel, Some(9), 170.0, 136.0, 0.0),
            Some(9)
        );
        // Partly clipped already, shrink clips more: reveal.
        assert_eq!(
            resize_reveal_target(&view, &sel, Some(9), 160.0, 136.0, 0.0),
            Some(9)
        );
        // Scrolled viewport (rows 5..15 visible), anchor last
        // visible row: reveal; anchor wins over the selection.
        assert_eq!(
            resize_reveal_target(&view, &BTreeSet::from([0]), Some(14), 170.0, 136.0, 85.0),
            Some(14)
        );
        // No anchor: first selected row is the target.
        assert_eq!(
            resize_reveal_target(&view, &sel, None, 170.0, 136.0, 0.0),
            Some(9)
        );
        // Still fully visible after the shrink: no scroll.
        assert_eq!(
            resize_reveal_target(&view, &BTreeSet::from([5]), Some(5), 170.0, 136.0, 0.0),
            None
        );
        // Grow, same height and sub-pixel shrink: no scroll.
        assert_eq!(
            resize_reveal_target(&view, &sel, Some(9), 136.0, 170.0, 0.0),
            None
        );
        assert_eq!(
            resize_reveal_target(&view, &sel, Some(9), 170.0, 170.0, 0.0),
            None
        );
        assert_eq!(
            resize_reveal_target(&view, &sel, Some(9), 170.0, 169.8, 0.0),
            None
        );
        // Already scrolled away below / above before the shrink:
        // resizing must not fight the manual scroll.
        assert_eq!(
            resize_reveal_target(&view, &sel, Some(9), 85.0, 68.0, 0.0),
            None
        );
        assert_eq!(
            resize_reveal_target(&view, &sel, Some(9), 170.0, 136.0, 170.0),
            None
        );
        // Nothing selected or focused: keep the viewport as-is.
        assert_eq!(
            resize_reveal_target(&view, &BTreeSet::new(), None, 170.0, 136.0, 0.0),
            None
        );

        // The window-bound tick wiring is pinned at source level:
        // it must poll the viewport height against a baseline and
        // read the scroll offset (needles assembled so this test's
        // own source does not count).
        let src = include_str!("openrecorder-launcher.rs");
        assert!(
            src.contains(concat!("last_list_", "viewport_h")),
            "tick must track a viewport-height baseline for shrink detection"
        );
        assert!(
            src.contains(concat!("get_list_scroll", "_y()")),
            "tick must read the scroll offset so a manually scrolled-away row is left alone"
        );
        // Hidden/minimised ticks must not consume the baseline:
        // resetting it there meant a restore at a smaller size
        // (display change while tray-hidden) never measured the
        // shrink and left the selection clipped with no reveal.
        // The presented gate must also include the native
        // minimised check, not only Slint's flag.
        assert!(
            !src.contains(concat!("last_list_viewport_h = ", "None;")),
            "hidden ticks must not consume the resize baseline"
        );
        assert!(
            src.contains(concat!("let list_", "presented =")),
            "resize reveal must gate on the list being presented"
        );
    }

    /// Deleting rows above a surviving focused/selected row shifts
    /// it up under a fixed scroll offset, so it can slide above the
    /// viewport and Edit/Delete/Play/Space then act on it invisibly.
    /// The delete must reveal it (minimum scroll) — but only when
    /// the delete itself hid it, never yanking back a row the user
    /// scrolled away from. Row pitch 17px, viewport 170px (10 rows);
    /// ids are offset from view rows so the two are not confused.
    #[test]
    fn delete_reveals_shifted_selection() {
        // Anchor id 120 sits at view row 20 after the delete.
        let view: Vec<usize> = (100..160).collect();
        let anchor = Some(120);
        let none = BTreeSet::new();
        // Five rows above it deleted (descending, as the loop
        // processes them): it was row 25, exactly at the viewport
        // top (scroll 425), now row 20 is above it — reveal.
        assert_eq!(
            delete_reveal_target(&view, &none, anchor, &[19, 18, 17, 16, 15], 425.0, 170.0),
            Some(120)
        );
        // One row above deleted, partly clipped at the top after:
        // was row 21 (357..374, visible from scroll 348), now row
        // 20 starts at 340 — reveal.
        assert_eq!(
            delete_reveal_target(&view, &none, anchor, &[19], 348.0, 170.0),
            Some(120)
        );
        // Ghost-converted selection survivor (no anchor): same
        // shift, revealed under its ghost id.
        let mut ghost_view = view.clone();
        ghost_view[20] = GHOST_ROW_ID_BASE;
        assert_eq!(
            delete_reveal_target(
                &ghost_view,
                &BTreeSet::from([GHOST_ROW_ID_BASE]),
                None,
                &[19, 18],
                374.0,
                170.0
            ),
            Some(GHOST_ROW_ID_BASE)
        );
        // Still fully visible after shifting up: no scroll.
        assert_eq!(
            delete_reveal_target(&view, &none, anchor, &[0], 340.0, 170.0),
            None
        );
        // Deleted rows only below the anchor: it does not move.
        assert_eq!(
            delete_reveal_target(&view, &none, anchor, &[25, 24], 340.0, 170.0),
            None
        );
        // Already scrolled away above / below before the delete:
        // deleting must not fight the manual scroll.
        assert_eq!(
            delete_reveal_target(&view, &none, anchor, &[19, 18, 17, 16, 15], 680.0, 170.0),
            None
        );
        assert_eq!(
            delete_reveal_target(&view, &none, anchor, &[19, 18, 17, 16, 15], 0.0, 170.0),
            None
        );
        // Nothing selected or focused and the viewport is within
        // the content: keep it as-is. Empty view: nothing to reveal.
        assert_eq!(
            delete_reveal_target(&view, &none, None, &[19], 340.0, 170.0),
            None
        );
        assert_eq!(
            delete_reveal_target(&[], &none, None, &[0], 340.0, 170.0),
            None
        );
        // Stranded viewport: bottom rows deleted while scrolled to
        // row 15 of a now-20-row list (max scroll 170) — reveal
        // the row at the maximum offset so EnsureVisible clamps
        // the viewport back to the content bottom, selection or not.
        let short: Vec<usize> = (100..120).collect();
        assert_eq!(
            delete_reveal_target(&short, &none, None, &[24, 23, 22, 21, 20], 255.0, 170.0),
            Some(110)
        );
        // Content now fits the viewport entirely: back to the top.
        assert_eq!(
            delete_reveal_target(&short[..5], &none, None, &[9, 8, 7, 6, 5], 85.0, 170.0),
            Some(100)
        );
        // Exactly at (or within half a pixel past) the maximum
        // scroll offset is not stranded: no clamp.
        assert_eq!(
            delete_reveal_target(&short, &none, None, &[24, 23, 22, 21, 20], 170.5, 170.0),
            None
        );
        // Non-row-aligned viewport: the revealed row is the first
        // at/past the maximum offset (165px here); the handler
        // clamps its top-align to that maximum, landing exactly on
        // the content bottom with no blank strip.
        assert_eq!(
            delete_reveal_target(&short, &none, None, &[24, 23, 22, 21, 20], 255.0, 175.0),
            Some(110)
        );

        // Already partly clipped at the top before the delete
        // (row 20 spans 340..357, scroll 348): removing only rows
        // below it — or nothing at all (aborted delete) — must not
        // yank the scroll up to fully show it.
        assert_eq!(
            delete_reveal_target(&view, &none, anchor, &[25, 24], 348.0, 170.0),
            None
        );
        assert_eq!(
            delete_reveal_target(&view, &none, anchor, &[], 348.0, 170.0),
            None
        );
        // But a delete above it worsens that partial clip into a
        // full hide (was row 21 at 357..374, scroll 366): reveal.
        assert_eq!(
            delete_reveal_target(&view, &none, anchor, &[19], 366.0, 170.0),
            Some(120)
        );
        // Partial delete: only the processed prefix counts. The
        // anchor (row 20, 340..357) was already above the viewport
        // at scroll 357; counting the unprocessed rows above it
        // would wrongly claim it had been visible.
        assert_eq!(
            delete_reveal_target(&view, &none, anchor, &[25], 357.0, 170.0),
            None
        );
        // Under an active sort the ids are permuted; positions, not
        // ids, drive the shift. Anchor id 139 sits at view row 20.
        let sorted: Vec<usize> = (100..160).rev().collect();
        assert_eq!(
            delete_reveal_target(
                &sorted,
                &none,
                Some(139),
                &[19, 18, 17, 16, 15],
                425.0,
                170.0
            ),
            Some(139)
        );
        // Anchor gone (deleted row / stale id): fall back to the
        // first selected survivor in view order.
        assert_eq!(
            delete_reveal_target(
                &view,
                &BTreeSet::from([120]),
                Some(999),
                &[19, 18, 17, 16, 15],
                425.0,
                170.0
            ),
            Some(120)
        );
        // Viewport not laid out yet (negative/zero/NaN height) or a
        // NaN scroll offset: never reveal on bogus geometry, even
        // when the offset looks stranded.
        for viewport_h in [-21.0, 0.0, f32::NAN] {
            assert_eq!(
                delete_reveal_target(
                    &short,
                    &none,
                    None,
                    &[24, 23, 22, 21, 20],
                    255.0,
                    viewport_h
                ),
                None
            );
        }
        assert_eq!(
            delete_reveal_target(&view, &none, anchor, &[19], f32::NAN, 170.0),
            None
        );

        // The window-bound delete wiring is pinned at source level:
        // it must read the scroll offset/viewport and reveal after
        // refreshing (needles assembled so this test's own source
        // does not count).
        let src = include_str!("openrecorder-launcher.rs");
        let delete_fn = src
            .split(concat!("fn delete", "_selected("))
            .nth(1)
            .and_then(|rest| rest.split(concat!("fn apply", "_delete_remap(")).next())
            .expect("delete_selected fn body");
        assert!(
            delete_fn.contains(concat!("delete_reveal", "_target(")),
            "delete must reveal a survivor it hid / clamp a stranded viewport"
        );
        assert!(
            delete_fn.contains(concat!("get_list_scroll", "_y()")),
            "delete must read the scroll offset so a manually scrolled-away row is left alone"
        );
    }

    /// The anchor must not mask a selection reveal: delete/resize
    /// used to examine only the anchor (when it had a row) and
    /// stop, so an anchor the user had scrolled away from — or
    /// one still visible — hid the fact that the operation itself
    /// had just hidden a selected (possibly ghost-converted)
    /// survivor. Every focused/selected row is a candidate, but
    /// the manual-scroll guard still applies per row: only a row
    /// the operation itself hid is revealed. (Sort keeps its
    /// anchor-first choice — it has no scroll guard and reveals
    /// the focused row by design; add/drop set anchor = the new
    /// selection, so no mask is possible there.)
    #[test]
    fn anchor_does_not_mask_selection_reveal() {
        // Delete, ghost survivor: ghost at view row 20, anchor id
        // 150 at row 50, far below the viewport (scroll 374, 10
        // rows). Two rows above the ghost deleted: it was row 22,
        // exactly at the viewport top, now row 20 is above it.
        let mut ghost_view: Vec<usize> = (100..160).collect();
        ghost_view[20] = GHOST_ROW_ID_BASE;
        assert_eq!(
            delete_reveal_target(
                &ghost_view,
                &BTreeSet::from([GHOST_ROW_ID_BASE]),
                Some(150),
                &[19, 18],
                374.0,
                170.0
            ),
            Some(GHOST_ROW_ID_BASE)
        );
        // Delete, anchor scrolled away above the viewport:
        // selection id 120 at row 20 was row 25 (viewport top at
        // scroll 425) before five deletions above it.
        let view: Vec<usize> = (100..160).collect();
        assert_eq!(
            delete_reveal_target(
                &view,
                &BTreeSet::from([120]),
                Some(100),
                &[19, 18, 17, 16, 15],
                425.0,
                170.0
            ),
            Some(120)
        );
        // Delete, anchor still visible after shifting up (row 27,
        // was 32, viewport 425..595): it must not mask the
        // selected row the same delete hid above the viewport.
        assert_eq!(
            delete_reveal_target(
                &view,
                &BTreeSet::from([120]),
                Some(127),
                &[19, 18, 17, 16, 15],
                425.0,
                170.0
            ),
            Some(120)
        );
        // Delete, anchor AND selection both hidden by the delete
        // (rows 21/20, were 26/25 at scroll 425): reveal the
        // topmost, whose top-align brings the anchor right below
        // it back into view too.
        assert_eq!(
            delete_reveal_target(
                &view,
                &BTreeSet::from([120]),
                Some(121),
                &[19, 18, 17, 16, 15],
                425.0,
                170.0
            ),
            Some(120)
        );
        // Manual-scroll guard, per candidate: a selection already
        // scrolled away before the delete (row 20, was 25,
        // viewport at scroll 680), or already partly clipped with
        // only rows below it removed, stays put even with the
        // anchor far away.
        assert_eq!(
            delete_reveal_target(
                &view,
                &BTreeSet::from([120]),
                Some(150),
                &[19, 18, 17, 16, 15],
                680.0,
                170.0
            ),
            None
        );
        assert_eq!(
            delete_reveal_target(
                &view,
                &BTreeSet::from([120]),
                Some(150),
                &[25, 24],
                348.0,
                170.0
            ),
            None
        );

        // Resize, anchor still visible at the top (row 0) while
        // the shrink clips the selected row 9 (153..170) at
        // 136px: the 170px anchor..selection span no longer fits,
        // and revealing row 9 would scroll the focused anchor
        // off the top, so the scroll stays put (see
        // `span_wider_than_viewport_prioritizes_anchor`).
        let small: Vec<usize> = (0..20).collect();
        assert_eq!(
            resize_reveal_target(&small, &BTreeSet::from([9]), Some(0), 170.0, 136.0, 0.0),
            None
        );
        // Resize, anchor scrolled away above (row 0, scroll 85)
        // while the shrink clips selected row 14 (238..255,
        // viewport 85..255 -> 85..221): reveal the selection.
        assert_eq!(
            resize_reveal_target(&small, &BTreeSet::from([14]), Some(0), 170.0, 136.0, 85.0),
            Some(14)
        );
        // Resize, anchor (row 8) and selection (row 9) both
        // clipped by the shrink: reveal the bottommost, whose
        // bottom-align keeps the anchor visible above it.
        assert_eq!(
            resize_reveal_target(&small, &BTreeSet::from([9]), Some(8), 170.0, 136.0, 0.0),
            Some(9)
        );
        // Manual-scroll guard: selection already below the
        // viewport before the shrink stays put.
        assert_eq!(
            resize_reveal_target(&small, &BTreeSet::from([9]), Some(0), 85.0, 68.0, 0.0),
            None
        );
    }

    /// An anchor..selection span wider than the viewport cannot
    /// all be shown. The shrink reveal used to bottom-align the
    /// bottommost clipped candidate regardless, scrolling the
    /// anchor — the focused row Space and the next arrow act on
    /// — off the top; the delete reveal could likewise
    /// top-align a hidden candidate and scroll the anchor off
    /// the bottom (partly clipped edge rows make the span exceed
    /// the viewport). The anchor visible before the operation
    /// now bounds both reveals: show as much of the span as fits
    /// alongside it, otherwise leave the scroll put. A span that
    /// fits still reveals whole, an anchor scrolled away from
    /// bounds nothing, and sort already reveals the anchor
    /// itself. Row pitch 17px throughout.
    #[test]
    fn span_wider_than_viewport_prioritizes_anchor() {
        let view: Vec<usize> = (0..40).collect();
        // Shrink, sparse span: anchor row 0, selection row 9,
        // 170px -> 136px. Revealing row 9 bottom-aligns at
        // scroll 34 and hides the anchor; no clipped candidate
        // fits alongside it, so the scroll stays put.
        assert_eq!(
            resize_reveal_target(&view, &BTreeSet::from([9]), Some(0), 170.0, 136.0, 0.0),
            None
        );
        // Shrink, contiguous span: selection rows 4..=9, anchor
        // row 4, 170px -> 85px (5 rows). Row 8 is the bottommost
        // clipped candidate whose bottom-align (scroll 68)
        // top-aligns the anchor: rows 4..=8 show, row 9 alone
        // stays clipped instead of hiding the anchor.
        assert_eq!(
            resize_reveal_target(
                &view,
                &BTreeSet::from([4, 5, 6, 7, 8, 9]),
                Some(4),
                170.0,
                85.0,
                0.0
            ),
            Some(8)
        );
        // Shrink, span fits the shrunken viewport: anchor row 8,
        // selection row 9, 170px -> 136px still reveals the
        // bottommost candidate, anchor visible above it.
        assert_eq!(
            resize_reveal_target(&view, &BTreeSet::from([9]), Some(8), 170.0, 136.0, 0.0),
            Some(9)
        );
        // Shrink, anchor itself the bottommost clipped row
        // (selection rows 0..=9, anchor row 9, 170px -> 85px):
        // the anchor is revealed and the span's top end is the
        // part that stays hidden.
        assert_eq!(
            resize_reveal_target(
                &view,
                &BTreeSet::from([0, 1, 2, 3, 4, 5, 6, 7, 8, 9]),
                Some(9),
                170.0,
                85.0,
                0.0
            ),
            Some(9)
        );
        // Shrink, anchor partly clipped at the top by a manual
        // scroll (row 0 at scroll 8): any downward reveal
        // shrinks its visible extent, so the clipped selection
        // row 9 is not revealed over it.
        assert_eq!(
            resize_reveal_target(&view, &BTreeSet::from([9]), Some(0), 170.0, 136.0, 8.0),
            None
        );
        // Shrink, anchor scrolled away from (row 0, scroll 85):
        // it bounds nothing and the clipped selection row 14 is
        // revealed as before.
        assert_eq!(
            resize_reveal_target(&view, &BTreeSet::from([14]), Some(0), 170.0, 136.0, 85.0),
            Some(14)
        );

        // Delete, sparse span: five rows above both deleted,
        // selection survivor row 20 (was 25, partly visible at
        // scroll 434) now above the viewport, anchor row 30
        // (was 35) still visible at its bottom. Top-aligning
        // row 20 (scroll 340) puts the anchor's top exactly at
        // the viewport bottom; no hidden candidate fits
        // alongside it, so the scroll stays put.
        assert_eq!(
            delete_reveal_target(
                &view,
                &BTreeSet::from([20]),
                Some(30),
                &[4, 3, 2, 1, 0],
                434.0,
                170.0
            ),
            None
        );
        // Delete, contiguous hidden span: selection rows
        // 20..=25 hidden by the same delete, anchor row 30.
        // Row 21 is the topmost hidden candidate whose top-align
        // (scroll 357) keeps the anchor's bottom (527) exactly
        // at the viewport bottom: rows 21..=25 and the anchor
        // show, row 20 alone stays hidden.
        assert_eq!(
            delete_reveal_target(
                &view,
                &BTreeSet::from([20, 21, 22, 23, 24, 25]),
                Some(30),
                &[4, 3, 2, 1, 0],
                434.0,
                170.0
            ),
            Some(21)
        );
        // Delete, anchor scrolled away from below (row 39):
        // it bounds nothing and the hidden selection row 20 is
        // revealed as before.
        assert_eq!(
            delete_reveal_target(
                &view,
                &BTreeSet::from([20]),
                Some(39),
                &[4, 3, 2, 1, 0],
                434.0,
                170.0
            ),
            Some(20)
        );

        // Shrink, span exactly the shrunken viewport: anchor
        // row 4, selection row 8, 170px -> 85px (rows 4..=8).
        // Bottom-aligning row 8 (scroll 68) top-aligns the
        // anchor, so the whole span shows.
        assert_eq!(
            resize_reveal_target(&view, &BTreeSet::from([8]), Some(4), 170.0, 85.0, 0.0),
            Some(8)
        );
        // Shrink to a one-row viewport: anchor row 0 stays the
        // one visible row rather than revealing selection row 9
        // over it; with the anchor at the span's bottom end
        // (row 9) it is the row revealed.
        assert_eq!(
            resize_reveal_target(&view, &BTreeSet::from([9]), Some(0), 170.0, 17.0, 0.0),
            None
        );
        assert_eq!(
            resize_reveal_target(
                &view,
                &BTreeSet::from([0, 1, 2, 3, 4, 5, 6, 7, 8, 9]),
                Some(9),
                170.0,
                17.0,
                0.0
            ),
            Some(9)
        );
        // Shrink below one row (10px): no candidate fits fully.
        // Selection row 0 bottom-aligns at scroll 7, within the
        // anchor row 9's bound, but that viewport (7..17) never
        // reaches the anchor — reveal the clipped anchor partly
        // instead of hiding it behind the selection's far end.
        assert_eq!(
            resize_reveal_target(&view, &BTreeSet::from([0]), Some(9), 170.0, 10.0, 0.0),
            Some(9)
        );

        // Delete, span exactly the viewport: selection row 20
        // (was 25, partly visible at scroll 434), anchor row 29
        // (was 34). Top-aligning row 20 (scroll 340) puts the
        // anchor's bottom (510) exactly at the viewport bottom.
        assert_eq!(
            delete_reveal_target(
                &view,
                &BTreeSet::from([20]),
                Some(29),
                &[4, 3, 2, 1, 0],
                434.0,
                170.0
            ),
            Some(20)
        );
        // Delete, anchor above the hidden selection: both were
        // partly visible in a one-row viewport (scroll 433,
        // rows 25/26) and the delete hid both; the anchor
        // (row 20) is revealed, not the selection below it.
        assert_eq!(
            delete_reveal_target(
                &view,
                &BTreeSet::from([21]),
                Some(20),
                &[4, 3, 2, 1, 0],
                433.0,
                17.0
            ),
            Some(20)
        );
        // Delete, sub-row viewport (10px): anchor row 20 and
        // selection row 21 were both partly visible (scroll
        // 433) and both hidden by the delete. Top-aligning the
        // selection (scroll 357) starts exactly at the anchor's
        // bottom, hiding it — reveal the anchor partly instead.
        assert_eq!(
            delete_reveal_target(
                &view,
                &BTreeSet::from([21]),
                Some(20),
                &[4, 3, 2, 1, 0],
                433.0,
                10.0
            ),
            Some(20)
        );

        // Delete, span wider than the viewport AND the delete
        // strands the viewport past the content bottom (31 rows
        // left, max scroll 357 < scroll 434): no hidden
        // candidate fits alongside anchor row 30, so the
        // stranded-viewport clamp reveals row 21 instead of
        // leaving blank space below the last row; the anchor
        // stays visible at the viewport bottom.
        assert_eq!(
            delete_reveal_target(
                &view[..31],
                &BTreeSet::from([20]),
                Some(30),
                &[4, 3, 2, 1, 0],
                434.0,
                170.0
            ),
            Some(21)
        );

        // Sort already prioritizes the anchor over a wider span:
        // selection rows 0 and 19, anchor row 19 reveals the
        // anchor, not the span's top end.
        assert_eq!(
            sort_reveal_target(&view, &BTreeSet::from([0, 19]), Some(19)),
            Some(19)
        );
    }

    /// The remaining launcher mutators do not move rows, so they
    /// need no reveal and must not steal the scroll position:
    /// Edit OK on an existing entry updates its row in place (the
    /// view order is sticky — only a column click re-sorts, even
    /// when the rename/hotkey would sort elsewhere), the checkbox
    /// toggle (mouse or Space; there is no bulk toggle) touches
    /// neither order nor selection, and a multi-file drop selects
    /// every added row while revealing the first (pinned in
    /// `added_rows_scroll_into_view`).
    #[test]
    fn edit_toggle_drop_mutators_keep_view_position() {
        let src = include_str!("openrecorder-launcher.rs");
        // Re-sort call sites, audited per site instead of by a
        // whole-file count (which every new sorted-order unit test
        // breaks, as the canonical-spelling sort test did): in
        // production code there is the definition plus exactly one
        // call, inside the column-click handler, and every other
        // call is a sorted-order unit test. Edit/toggle/drop adding
        // a production call would move the edited row under a fixed
        // viewport. (Needles assembled so this test does not count;
        // it also sits below the split, in the test module.)
        let (prod, _tests) = src
            .split_once(concat!("#[cfg", "(test)]\nmod tests {"))
            .expect("test module marker");
        assert_eq!(
            prod.matches(concat!("fn sorted_row", "_order(")).count(),
            1,
            "one sorted-order definition"
        );
        assert_eq!(
            prod.matches(concat!("sorted_row", "_order(")).count(),
            2,
            "only the column-click handler may re-sort the view"
        );
        let sort_handler = prod
            .split(concat!("window.on_sort", "_requested("))
            .nth(1)
            .and_then(|rest| rest.split(concat!("window.on_key", "_navigate(")).next())
            .expect("sort-requested handler body");
        assert_eq!(
            sort_handler
                .matches(concat!("sorted_row", "_order("))
                .count(),
            1,
            "the one production re-sort is the column-click handler"
        );
        // Edit dialog: exactly one scroll reveal, on the New path
        // (the appended row); editing an existing entry neither
        // scrolls nor re-selects.
        let edit_fn = src
            .split(concat!("fn edit_dialog", "_modal("))
            .nth(1)
            .and_then(|rest| rest.split(concat!("fn cancel", "_new_entry(")).next())
            .expect("edit_dialog_modal fn body");
        assert_eq!(
            edit_fn.matches(concat!("scroll_to", "_row_id(")).count(),
            1,
            "only New-hotkey OK reveals; existing-entry Edit OK keeps the viewport"
        );
        // Checkbox toggle: no view-order, selection or scroll
        // mutation in the shared toggle path.
        let toggle_fn = src
            .split(concat!("fn toggle_row", "_enabled("))
            .nth(1)
            .and_then(|rest| {
                rest.split(concat!("fn show_chord", "_refusal_message("))
                    .next()
            })
            .expect("toggle_row_enabled fn body");
        for needle in ["view_order", "selection", "scroll"] {
            assert!(
                !toggle_fn.contains(needle),
                "toggle must not touch {needle}"
            );
        }
        // Multi-file drop: every added row becomes the selection
        // (anchor on the first added), revealed by the existing
        // first-added scroll.
        let drop_fn = src
            .split(concat!("fn handle_launcher", "_file_drop("))
            .nth(1)
            .and_then(|rest| rest.split(concat!("fn delete", "_selected(")).next())
            .expect("handle_launcher_file_drop fn body");
        assert!(
            drop_fn.contains(concat!("st.selection = added", ".into_iter().collect();")),
            "drop must select all added rows"
        );
        assert!(
            drop_fn.contains(concat!("scroll_to", "_row_id(window, &st.view_order, id)")),
            "drop must reveal the first added row"
        );
    }

    /// Same echo audit as the recorder list: `type_ahead` moves the
    /// selection through the internal `selection_changed`, which
    /// republishes the rows (`refresh_rows`) after `set_scroll_request`.
    /// None of that publish may echo back through the window's
    /// `selection-changed` / `focus-changed` callbacks — the shell
    /// wrappers reset the type-ahead buffer there, so an echo would
    /// kill the prefix and the second char would restart the search.
    /// Pins the one-way publish: typing "f1" keeps narrowing onto
    /// the F10/F11 rows instead of restarting at "1" (which matches
    /// nothing and would leave the buffer at "1").
    #[test]
    fn type_ahead_survives_publish_without_selection_echo() {
        openrecorder_ui::ui_test_harness::run_on_ui_thread(
            type_ahead_survives_publish_without_selection_echo_body,
        );
    }

    fn type_ahead_survives_publish_without_selection_echo_body() {
        use openrecorder_engine::backends::MockHost;
        use openrecorder_engine::settings::Settings;
        use openrecorder_ui::launcher::LauncherStore;
        use slint::ComponentHandle as _;
        fn pump() {
            for _ in 0..5 {
                slint::platform::update_timers_and_animations();
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            slint::platform::update_timers_and_animations();
        }
        // Hotkey column texts: "A", "F10", "F11".
        let runtime = LauncherRuntime::with_hosts(
            LauncherStore {
                entries: vec![
                    entry(0x41, "a.mcr"),
                    entry(121, "f10.mcr"),
                    entry(122, "f11.mcr"),
                ],
                start_minimized: true,
            },
            Arc::new(MockHost::new()),
            Box::new(MockHost::new()),
            Settings::default(),
        );
        let state = Rc::new(RefCell::new(LauncherState::new(runtime)));
        let window = super::LauncherWindow::new().unwrap();
        // Callbacks wired exactly as the shell wires them, plus a
        // counter: any publish echo lands here and resets the buffer.
        let echoes = Rc::new(std::cell::Cell::new(0));
        {
            let state = Rc::clone(&state);
            let echoes = Rc::clone(&echoes);
            let weak = window.as_weak();
            window.on_selection_changed(move |row, ctrl, shift| {
                echoes.set(echoes.get() + 1);
                state.borrow_mut().reset_type_ahead();
                if let Some(win) = weak.upgrade() {
                    super::selection_changed(&state, &win, row, ctrl, shift);
                }
            });
        }
        {
            let state = Rc::clone(&state);
            let echoes = Rc::clone(&echoes);
            window.on_focus_changed(move |row| {
                echoes.set(echoes.get() + 1);
                focus_changed(&state, row);
            });
        }
        {
            let state = Rc::clone(&state);
            let weak = window.as_weak();
            window.on_type_ahead(move |text| match weak.upgrade() {
                Some(win) => super::type_ahead(&state, &win, &text),
                None => false,
            });
        }
        state.borrow_mut().refresh_rows(&window);
        window.show().unwrap();
        pump();
        assert!(window.invoke_type_ahead("f".into()));
        pump();
        assert_eq!(echoes.get(), 0, "publish must not echo to callbacks");
        assert_eq!(state.borrow().type_buf, "f");
        let landed = state.borrow().anchor;
        assert!(landed == Some(1) || landed == Some(2), "{landed:?}");
        assert!(window.invoke_type_ahead("1".into()));
        pump();
        assert_eq!(echoes.get(), 0, "publish must not echo to callbacks");
        assert_eq!(
            state.borrow().type_buf,
            "f1",
            "second char must extend the prefix, not restart it"
        );
        assert_eq!(state.borrow().anchor, landed);
        assert_eq!(state.borrow().selection.len(), 1);
        window.hide().unwrap();
    }

    #[test]
    fn save_failure_dialog_texts_bound_the_error() {
        // Ordinary errors render exactly as the plain interpolation
        // did.
        let ordinary = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied");
        assert_eq!(
            super::save_hotkeys_confirm_text(&ordinary),
            "Could not save hotkeys: denied\n\n\
             Your hotkey changes will be lost if you exit now. Exit anyway?"
        );
        assert_eq!(
            super::save_settings_error_text(&ordinary),
            "Could not save settings: denied\n\n\
             Fix the problem and press OK to try again, or Cancel to discard."
        );
        // An error embedding a crafted path cannot forge extra
        // dialog lines or reorder its own: both bodies keep
        // exactly their own three lines, escaped.
        let evil = std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "/tmp/evil\nCould not save settings: fake\r\t\u{1b}\u{202e}x.json",
        );
        for text in [
            super::save_hotkeys_confirm_text(&evil),
            super::save_settings_error_text(&evil),
        ] {
            assert_eq!(text.lines().count(), 3, "{text:?}");
            assert!(
                text.contains("evil\\nCould not save settings: fake\\r\\t\\u{1b}\\u{202e}x.json"),
                "{text:?}"
            );
        }
        // An extreme-length error is elided, not an unbounded body.
        let long = std::io::Error::new(
            std::io::ErrorKind::Other,
            format!("/tmp/{}tail.json", "a".repeat(1000)),
        );
        let text = super::save_settings_error_text(&long);
        assert!(text.chars().count() <= 384 + 96, "{}", text.chars().count());
        assert!(text.contains("tail.json"), "{text}");
    }

    /// The focused item carries the dotted focus rectangle while
    /// the list holds keyboard focus (comctl32 `LVIS_FOCUSED`).
    /// Ctrl+Down moves only the focus, leaving the selection on
    /// row 1: without a rect on row 2 the user cannot see which
    /// row Space/Shift+arrow will act on. Losing list focus (a
    /// toolbar press) hides the rect; the empty-area sentinel
    /// clears the focused item with the selection.
    #[test]
    fn launcher_focus_rect_tracks_focused_row() {
        openrecorder_ui::ui_test_harness::run_on_ui_thread(
            launcher_focus_rect_tracks_focused_row_body,
        );
    }

    fn launcher_focus_rect_tracks_focused_row_body() {
        use openrecorder_engine::backends::MockHost;
        use openrecorder_engine::settings::Settings;
        use openrecorder_ui::launcher::LauncherStore;
        use slint::platform::{PointerEventButton, WindowEvent};
        use slint::ComponentHandle as _;
        fn pump() {
            for _ in 0..5 {
                slint::platform::update_timers_and_animations();
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            slint::platform::update_timers_and_animations();
        }
        let runtime = LauncherRuntime::with_hosts(
            LauncherStore {
                entries: (0..4)
                    .map(|i| entry(0x41 + i, &format!("m{i}.mcr")))
                    .collect(),
                start_minimized: true,
            },
            Arc::new(MockHost::new()),
            Box::new(MockHost::new()),
            Settings::default(),
        );
        let state = Rc::new(RefCell::new(LauncherState::new(runtime)));
        let window = super::LauncherWindow::new().unwrap();
        state.borrow_mut().refresh_rows(&window);
        window.show().unwrap();
        pump();
        window.invoke_focus_list();
        pump();
        assert_eq!(window.get_focus_rect_row(), -1, "no focused item yet");
        // Plain click row 1: selection and focus land there.
        super::selection_changed(&state, &window, 1, false, false);
        pump();
        assert_eq!(window.get_focus_rect_row(), 1);
        // Ctrl+Down: focus-only move to the unselected row 2.
        super::key_navigate(&state, &window, 1, 1);
        pump();
        assert_eq!(state.borrow().selection, BTreeSet::from([1]));
        assert_eq!(
            window.get_focus_rect_row(),
            2,
            "focus rect must follow the Ctrl+arrow focus-only move"
        );
        // A toolbar press takes keyboard focus off the list: the
        // rect hides even though the focused item is unchanged.
        window.window().dispatch_event(WindowEvent::PointerPressed {
            position: slint::LogicalPosition::new(30.0, 45.0),
            button: PointerEventButton::Left,
        });
        pump();
        assert_eq!(window.get_focus_rect_row(), -1, "unfocused list, no rect");
        window.window().dispatch_event(WindowEvent::PointerReleased {
            position: slint::LogicalPosition::new(30.0, 45.0),
            button: PointerEventButton::Left,
        });
        pump();
        // Empty-area plain click clears focus with the selection.
        window.invoke_focus_list();
        super::selection_changed(&state, &window, -1, false, false);
        pump();
        assert_eq!(window.get_focus_rect_row(), -1);
        window.hide().unwrap();
    }

    /// Row selection modifiers are the ones held at mouse-DOWN
    /// (comctl32 reads MK_CONTROL/MK_SHIFT from the button-down
    /// message), not whatever is held when the button comes back
    /// up: releasing Ctrl a hair before the mouse button turned a
    /// Ctrl+click toggle into a plain click that collapsed the
    /// multi-selection, and pressing Ctrl mid-press turned a
    /// plain click into a toggle.
    #[test]
    fn launcher_row_click_uses_press_time_modifiers() {
        openrecorder_ui::ui_test_harness::run_on_ui_thread(
            launcher_row_click_uses_press_time_modifiers_body,
        );
    }

    fn launcher_row_click_uses_press_time_modifiers_body() {
        use slint::platform::{Key, PointerEventButton, WindowEvent};
        use slint::ComponentHandle as _;
        fn pump() {
            for _ in 0..5 {
                slint::platform::update_timers_and_animations();
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            slint::platform::update_timers_and_animations();
        }
        let window = super::LauncherWindow::new().unwrap();
        let seen = Rc::new(RefCell::new(Vec::new()));
        {
            let seen = Rc::clone(&seen);
            window.on_selection_changed(move |row, ctrl, shift| {
                seen.borrow_mut().push((row, ctrl, shift));
            });
        }
        let rows: Vec<super::LauncherRow> = (0..3)
            .map(|i| super::LauncherRow {
                hotkey: format!("F{}", i + 9).into(),
                macro_path: format!("m{i}.mcr").into(),
                enabled: true,
                selected: false,
                playing: false,
            })
            .collect();
        window.set_rows(slint::ModelRc::new(slint::VecModel::from(rows)));
        window.show().unwrap();
        pump();
        // The shell focuses the list on every show/restore.
        window.invoke_focus_list();
        pump();
        // Rows start below the 32px caption + 28px toolbar/list
        // offset + 21px header; row height is 17px.
        let row_pos = |i: i32| slint::LogicalPosition::new(100.0, 81.0 + i as f32 * 17.0 + 8.0);
        let press = |pos| {
            window.window().dispatch_event(WindowEvent::PointerPressed {
                position: pos,
                button: PointerEventButton::Left,
            });
            pump();
        };
        let release = |pos| {
            window
                .window()
                .dispatch_event(WindowEvent::PointerReleased {
                    position: pos,
                    button: PointerEventButton::Left,
                });
            pump();
        };
        let key_down = |k: Key| {
            window
                .window()
                .dispatch_event(WindowEvent::KeyPressed { text: k.into() });
            pump();
        };
        let key_up = |k: Key| {
            window
                .window()
                .dispatch_event(WindowEvent::KeyReleased { text: k.into() });
            pump();
        };
        // Ctrl held at press, released before mouse-up: still a
        // Ctrl+click on row 1.
        key_down(Key::Control);
        press(row_pos(1));
        key_up(Key::Control);
        release(row_pos(1));
        // Plain press on row 0, Ctrl pressed mid-press: still a
        // plain click.
        press(row_pos(0));
        key_down(Key::Control);
        release(row_pos(0));
        key_up(Key::Control);
        // Shift held at press, released before mouse-up: still a
        // Shift+click on row 2.
        key_down(Key::Shift);
        press(row_pos(2));
        key_up(Key::Shift);
        release(row_pos(2));
        assert_eq!(
            *seen.borrow(),
            vec![(1, true, false), (0, false, false), (2, false, true)],
            "selection modifiers must come from mouse-down, not mouse-up"
        );
        window.hide().unwrap();
    }

    #[test]
    fn launcher_error_sinks_render_bounded_lines() {
        // Every argument/error this file splices into a dialog or
        // log line goes through the bounded escaped-line helpers:
        // no verbatim error/argument interpolation may creep back
        // in. Needles are assembled so this test's own source does
        // not match.
        let src = include_str!("openrecorder-launcher.rs");
        for verbatim in [
            concat!(": {", "e}"),
            concat!("({", "e})"),
            concat!("`{", "arg}`"),
        ] {
            assert_eq!(src.matches(verbatim).count(), 0, "{verbatim}");
        }
        assert!(
            src.matches("bounded_error_line(").count() >= 12,
            "error sinks must render via bounded_error_line"
        );
        assert_eq!(src.matches(concat!("bounded_display_line(", "arg)")).count(), 1);
        // The unknown-argument diagnostic keeps its near-miss /
        // does-not-take-a-value hint (shared helper, known names
        // only — the typed argument still renders bounded above).
        let hint = concat!("unknown_arg_hint", "(");
        assert_eq!(src.matches(hint).count(), 1);
    }

    /// Deactivation mid-press on the launcher list's scrollbar
    /// arrow must end the hold-to-repeat (same latch as the main
    /// window's command list): Slint synthesizes no pointer
    /// cancel on deactivation and the button-up lands in the
    /// other app, so the repeat timers kept line-scrolling the
    /// hotkey list while inactive and after Alt+Tab back.
    #[test]
    fn launcher_scrollbar_hold_repeat_stops_on_deactivation() {
        openrecorder_ui::ui_test_harness::run_on_ui_thread(
            launcher_scrollbar_hold_repeat_stops_on_deactivation_body,
        );
    }

    fn launcher_scrollbar_hold_repeat_stops_on_deactivation_body() {
        use slint::platform::{PointerEventButton, WindowEvent};
        use slint::ComponentHandle as _;
        fn wait(ms: u64) {
            let step = 20;
            for _ in 0..(ms / step) {
                slint::platform::update_timers_and_animations();
                std::thread::sleep(std::time::Duration::from_millis(step));
            }
            slint::platform::update_timers_and_animations();
        }
        let window = super::LauncherWindow::new().unwrap();
        let rows: Vec<super::LauncherRow> = (0..100)
            .map(|i| super::LauncherRow {
                hotkey: format!("F{}", i + 9).into(),
                macro_path: format!("m{i}.mcr").into(),
                enabled: true,
                selected: false,
                playing: false,
            })
            .collect();
        window.set_rows(slint::ModelRc::new(slint::VecModel::from(rows)));
        window.show().unwrap();
        wait(100);
        window.invoke_focus_list();
        wait(100);
        // Scroll-down arrow at the preferred 417x294 size:
        // caption 32 + list offset 28 + header 21, viewport 177 —
        // the arrow occupies y 241..258, track x 400..417 with
        // the press zone clear of the 8px resize border.
        let arrow = slint::LogicalPosition::new(404.0, 249.0);
        let press = |window: &super::LauncherWindow| {
            window.window().dispatch_event(WindowEvent::PointerPressed {
                position: arrow,
                button: PointerEventButton::Left,
            });
        };
        let release = |window: &super::LauncherWindow| {
            window.window().dispatch_event(WindowEvent::PointerReleased {
                position: arrow,
                button: PointerEventButton::Left,
            });
        };
        press(&window);
        wait(60);
        let stepped = window.get_list_scroll_y();
        assert!(
            stepped > 0.0,
            "arrow press must line-scroll once, scroll-y={stepped}"
        );
        window
            .window()
            .dispatch_event(WindowEvent::WindowActiveChanged(false));
        wait(700);
        assert_eq!(
            window.get_list_scroll_y(),
            stepped,
            "hold-repeat must stop on deactivation, not keep scrolling"
        );
        window
            .window()
            .dispatch_event(WindowEvent::WindowActiveChanged(true));
        wait(400);
        assert_eq!(
            window.get_list_scroll_y(),
            stepped,
            "hold-repeat must not resume after reactivation"
        );
        release(&window);
        wait(60);
        // A fresh press still repeats while held, and releasing
        // still stops it.
        press(&window);
        wait(700);
        let held = window.get_list_scroll_y();
        assert!(
            held > stepped + 17.0,
            "fresh hold must repeat past one line, scroll-y={held} stepped={stepped}"
        );
        release(&window);
        wait(400);
        assert_eq!(
            window.get_list_scroll_y(),
            held,
            "release must stop the repeat"
        );
        window.hide().unwrap();
    }
}
