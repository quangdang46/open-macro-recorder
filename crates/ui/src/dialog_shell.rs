//! App-shell dialog wiring — the consumer half of `edit_flow`'s
//! [`MenuOutcome`]s. Every `ShowEditDialog`/`ShowMiscDialog`/prompt/
//! playback-request outcome produced by [`AppState`] is turned into the
//! matching Slint dialog here, and dialog results are fed back through
//! `confirm_dialog`/`cancel_dialog`/`replace_command` exactly like the
//! `ShowDialog` + `DialogResult` flow.
//!
//! Structure:
//!
//! - [`ShellCtx`] bundles the UI-thread state the shell closures need
//!   (`AppState`, [`RecorderApp`], the refresh flag and the main-window
//!   weak handle for the F3 hide-recorder hook).
//! - [`handle_menu_outcome`] is the single dispatch point `main.rs`
//!   calls; it recurses for outcomes that produce further outcomes
//!   (`ConfirmDiscard` -> `menu_action_confirmed`, `PromptInteger` ->
//!   `play_x_times`, record-overwrite -> `Record`).
//! - Edit dialogs go through the batch openers: edit1/edit4 take an
//!   `on_closed(DialogOutcome)`; edit3 takes
//!   `on_closed(DialogOutcome, Option<SharedCommand>)` because those
//!   commands build fresh instances (no `EditDialogFields` variant) —
//!   the replacement is applied via `AppState::replace_command` before
//!   `confirm_dialog`, mirroring the specified `edited != cmd` path.
//! - Batch-2 openers return the form handle without chrome wiring (the
//!   `edit2_*.slint` forwarders landed with this bead), so
//!   [`attach_ok_cancel`]/[`attach_if_chrome`] subscribe
//!   `on_ok_pressed`/`on_cancel_pressed`/`on_test_pressed`/
//!   `on_help_pressed` here.
//!
//! internal notes (all documented, none silent):
//!
//! - `MessageBox.Show` is `rfd::MessageDialog` (modal, blocks the UI
//!   thread like the desktop UI), except the Question/icon-less prompts
//!   routed through [`native_message_box`], which calls `MessageBoxW`
//!   directly on Windows (rfd has no Question or icon-less level —
//!   UI-10/H13); `OpenFileDialog`/`SaveFileDialog` are
//!   `rfd::FileDialog`. On Linux rfd's message backend is a `zenity`
//!   subprocess and its file backend is xdg-desktop-portal with a
//!   `zenity` fallback; where neither can answer (minimal desktop,
//!   Xvfb/CI) the calls used to degrade silently to `Cancel`/`None`
//!   — an invisible dirty-exit prompt, a `MESSAGE BOX` that never
//!   appears. Those cases now route to the Slint fallback prompt in
//!   [`crate::fallback_prompt`] (audit F6).
//! - rfd's Windows backend never sets `FOS_OVERWRITEPROMPT`, so the
//!   save pickers re-implement the desktop UI `OverwritePrompt` themselves
//!   (`confirm_save_overwrite` — Windows, the typed-path fallback,
//!   any final path whose default extension was appended after
//!   the picker returned, and any symlink pick, whose target the
//!   native prompt never names; other rfd backends prompt natively
//!   for the exact name they return).
//! - Playback `UiRequest::ConfirmYesNo` uses the same rfd Yes/No dialog;
//!   `PromptString`/`PromptInt` show the non-blocking
//!   `PromptForm` and answer the worker's channel on OK/cancel.
//! - `EditMoveWndForm.btnGetWndPos` resolves the caption through
//!   `PlatformHost::window_info_by_title` (`WinApi.GetHWndByCaption` +
//!   `GetWindowState` + `GetWndPosition`); platforms without a window
//!   query leave the button a no-op.
//! - `EditRasForm`'s connection list comes from
//!   `RASHelper.GetRASConnectionsFromFile` — `rasphone.pbk` INI section
//!   enumeration implemented in `dialogs_edit4::ras_pbk` (Windows paths are
//!   exact; other platforms use documented config-root approximations).
//! - `help.check-updates` has no updater backend (`is_new_version_available`
//!   is stubbed false); a manual check opens the releases page rather
//!   than claiming the build is current, and the automatic check
//!   resolves `Silent` via the licensing stub.
//! - `file.compile-exe` compiles the live collection via
//!   [`app::compile_commands_with_expectation_and_template`]:
//!   the runner template is resolved, validated and size-checked
//!   against the reader cap before the save dialog opens, and the
//!   output is snapshotted at the dialog's overwrite confirm
//!   (trial cap + reminder/build dialogs).
//! - `tools.restart-admin` / `tools.bind-hotkeys` hand off to a
//!   helper process and exit only on its success verdict — an auth
//!   cancel or instantly-dying launcher leaves the recorder open.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use openrecorder_app as app;
use openrecorder_engine as eng;
use openrecorder_engine::command::SharedCommand;
use openrecorder_engine::host::PlaybackHost;
use slint::ComponentHandle;

use crate::dialog_text::{
    bounded_display_line, bounded_error_line, bounded_message_body, bounded_message_title,
};
use crate::dialogs_edit1::{
    self, DialogOutcome, DialogReject, EditDialogHooks, FocusField, NotifyRequest,
};
use crate::dialogs_edit2::{
    self, BrowseTarget, CopyFileDraft, DelFileDraft, Edit2DialogHooks, FileOpenDraft,
    IfFileExistsDraft, IfProcessDraft, IncrClipDraft, MoveWndDraft, SetClipDraft, TypeDateDraft,
    TypeEnvirDraft, TypeTextDraft, WindowTitleDraft,
};
use crate::dialogs_edit3;
use crate::dialogs_edit4;
use crate::dialogs_misc::{self, UpdateFailChoice};
use crate::edit_flow::{
    AppState, DialogKind, FileOutcome, IntegerPrompt, MenuOutcome, MiscDialog, NotifyIcon,
    PlayRequest,
};
use crate::record_play::{PlayMode, RecorderApp, UiRequest};
use crate::{
    AboutForm, BulkEditTimeoutsForm, ExceptionForm, HotkeyBindDialog, LauncherWindow, MainWindow,
    PromptForm, SettingsForm, TrialForm, UpdateFailForm, UpdateProgressForm, WelcomeForm,
};

// ===========================================================================
// Context + shared helpers
// ===========================================================================

/// Everything a dialog closure needs, all UI-thread confined.
#[derive(Clone)]
pub struct ShellCtx {
    pub state: Rc<RefCell<AppState>>,
    pub recorder: RecorderApp,
    pub refresh: Rc<Cell<bool>>,
    /// Mirrors the shell's `rows_stale` flag (see `refresh_window` in
    /// `main.rs`): dialog-applied in-place command mutations — the
    /// bulk delay/coord edits and every edit-dialog OK — keep the same
    /// `Arc`s, so the row-model fingerprint can't see them; this flag
    /// forces the O(n) rebuild on the next refresh.
    pub rows_stale: Rc<Cell<bool>>,
    /// Weak main-window handle — the mouse dialog's F3
    /// (`WinApi.HideMacroRecorder`) and window hide/show helpers.
    window: slint::Weak<MainWindow>,
    /// `IPlaybackHost` for the IF MESSAGE test button (rfd Yes/No).
    playback: Arc<dyn PlaybackHost>,
    /// `_bAutoClose` launch flag — gates the `FormClosing` geometry
    /// write-back in [`close_app`].
    pub autoclose: bool,
    /// `IsAutoPlayFileOnStart` armed at startup but not yet fired —
    /// `Program.Main` runs `Replay` from `MainForm_Shown`, i.e.
    /// strictly AFTER the trial gate resolves. Set by `run_ui`,
    /// consumed once by [`launch_pending_autoplay`].
    pub pending_autoplay: Rc<Cell<bool>>,
    // `UnregisterHotKeys()` suspend tracking lives in `RecorderApp`
    // (`Inner::main_hotkey_suspend`) — a depth counter so nested modal
    // suspends only re-arm when the LAST dialog closes, and so the
    // unconditional re-arms on the playback/recording finish paths
    // can't fire mid-dialog. Panic recovery consults it via
    // `RecorderApp::main_hotkeys_suspended_pub` instead of
    // `pending_dialog_is_edit`, which can't see MiscDialogs (Schedule
    // never sets `pending_dialog`).
}

impl ShellCtx {
    pub fn new(
        state: Rc<RefCell<AppState>>,
        recorder: RecorderApp,
        refresh: Rc<Cell<bool>>,
        window: &MainWindow,
        autoclose: bool,
        rows_stale: Rc<Cell<bool>>,
    ) -> Self {
        // Register the `CenterParent` anchor — idempotent.
        set_main_dialog_parent(window);
        // Arm the stale-pending-dialog self-heal — production always
        // drives edit/insert dialogs through this shell; `AppState`
        // tests keep the raw modal-guard semantics without it.
        state.borrow_mut().enable_pending_dialog_heal();
        Self {
            state,
            recorder,
            refresh,
            rows_stale,
            window: window.as_weak(),
            playback: Arc::new(ShellPlaybackHost),
            pending_autoplay: Rc::new(Cell::new(false)),
            autoclose,
        }
    }
}

/// `MainForm_Shown` autoplay tail (the specification Shown handler +
/// `Program.Main` ordering): fires `Replay` and hides the main window
/// exactly once, only after the startup gate has resolved — the specified
/// `TrialForm.ShowDialog()` precedes `MainForm` creation entirely, so
/// nothing may play while the trial dialog is up. One-shot: the flag
/// is consumed even when the collection turned out empty (the caller
/// only arms it for a non-empty `.mcr`).
pub fn launch_pending_autoplay(ctx: &ShellCtx) {
    if !ctx.pending_autoplay.take() {
        return;
    }
    ctx.recorder.arm_autoplay_playback();
    ctx.recorder.play_all();
    // `MainForm_Shown`: `if (_bAutoPlayAlreadyLaunched) Hide()` — the
    // flag must drop too or the tick re-shows the window mid-play.
    ctx.recorder.set_main_window_visible(false);
    ctx.refresh.set(true);
    if let Some(win) = ctx.window.upgrade() {
        let _ = win.window().hide();
    }
}

/// `IPlaybackHost` for dialog-side `EvaluateCondition` calls (IF MESSAGE
/// test). Only `confirm_yes_no`/`show_message` are reachable from an
/// edit-dialog test; the rest answer like `HeadlessHost`.
struct ShellPlaybackHost;

impl PlaybackHost for ShellPlaybackHost {
    fn is_stopped(&self) -> bool {
        true
    }
    fn pause_playback(&mut self) {}
    fn resume_playback(&mut self) {}
    fn stop_playback(&mut self) {}
    fn pause_play_wait_for_user(&mut self) {}
    fn resume_play_wait_for_user(&mut self) {}
    fn show_message(&self, text: &str) {
        // `MessageBoxCommand` -> `TopMostMessageBox(text, form,
        // "Message", OK, Information)`.
        message_dialog()
            .set_title("Message")
            .set_description(text)
            .set_level(rfd::MessageLevel::Info)
            .show();
    }
    fn confirm_yes_no(&self, text: &str) -> bool {
        // `IfMessageCommand` -> `TopMostMessageBox(text, form,
        // "Question", YesNo, Question)`.
        native_message_box(
            "Question",
            text,
            NativeMessageIcon::Question,
            NativeMessageButtons::YesNo,
        ) == NativeMessageResult::Yes
    }
    fn prompt_string(&self, _text: &str, _multiline: bool) -> String {
        String::new()
    }
    fn prompt_int(&self, _text: &str, default_value: i32) -> i32 {
        default_value
    }
    fn run_on_ui_thread(&self, action: Box<dyn FnOnce() + Send>) {
        // The IF-MESSAGE eval only reaches this from the UI thread.
        action();
    }
}

/// Copy the document collection into the [`RecorderApp`] collection —
/// moved here from `main.rs` so dialog callbacks can re-sync after
/// insert/edit/record mutations.
///
/// EXCEPT during a Replace recording: insert dialogs and the bulk
/// prompts never suspend the main hotkeys (parity), so RECORD can
/// start a Replace session while one is open — the recorder
/// collection is cleared at start (`Items.Clear()`) but the document
/// still holds the pre-record macro, and copying it back (dialog
/// OK/Cancel close, bulk-prompt OK, or a main-window callback syncing
/// after an action the transport guard refused) would resurrect the
/// old macro under the new recording (Replace silently becomes
/// append, undo index wrong). The document adopt at finish
/// overwrites the stale document with the merged collection — the
/// same fate the stale rows meet in C#, where `Record` clears the
/// one shared `Items` list. Append/InsertAtCursor sessions mirror
/// the document, so their sync still lands (the edited row joins
/// the merge base). Mid-record `LoadFile` is the one deliberate
/// exception — it repopulates the merge base through
/// [`sync_recorder_collection_after_load`].
pub fn sync_recorder_collection(state: &Rc<RefCell<AppState>>, recorder: &RecorderApp) {
    if recorder.recording_mode() == Some(eng::RecordMergeMode::Replace) {
        return;
    }
    sync_recorder_collection_after_load(state, recorder);
}

/// Unguarded document→recorder sync for `LoadFile` paths only
/// (open picker, welcome recent, second-instance forward,
/// file-watch reload): a load during a Replace recording
/// repopulates the merge base, and the finish merge appends the
/// recorded commands after the loaded rows. Every other caller
/// must use [`sync_recorder_collection`].
pub fn sync_recorder_collection_after_load(
    state: &Rc<RefCell<AppState>>,
    recorder: &RecorderApp,
) {
    let (commands, file_path): (Vec<SharedCommand>, Option<std::path::PathBuf>) = {
        let state = state.borrow();
        (
            state.collection().commands().to_vec(),
            state.file_path().map(std::path::Path::to_path_buf),
        )
    };
    recorder.with_collection_mut(|c| {
        // Relative PLAY MACRO children anchor to the document
        // file's folder (CWD fallback); an unsaved document anchors
        // nowhere. `clear` preserves the anchor, so set it on every
        // sync — Save-As re-points it at the new folder.
        c.set_play_macro_anchor_file(file_path.as_deref());
        c.clear();
        for cmd in commands {
            c.add(cmd);
        }
    });
}

/// Identity snapshot of the document rows, taken before an import so
/// [`sync_recorder_collection_after_import`] can tell the imported
/// rows apart from the rows that were already there.
pub fn document_command_ptrs(
    state: &Rc<RefCell<AppState>>,
) -> std::collections::HashSet<usize> {
    state
        .borrow()
        .collection()
        .commands()
        .iter()
        .map(|cmd| Arc::as_ptr(cmd) as *const () as usize)
        .collect()
}

/// Document→recorder sync after an import (`LoadFile` with insert).
/// Unlike an open load, an import inserts INTO the document — and
/// during a Replace recording the document still holds the
/// pre-record macro (only the recorder collection was cleared at
/// start), so the plain after-load sync would copy the old macro
/// plus the imported rows into the merge base and resurrect it under
/// the new recording. Only the newly imported rows join the merge
/// base then; the finish merge appends the recorded commands after
/// them. Outside a Replace session the document mirrors the merge
/// base, so the plain after-load sync is correct.
pub fn sync_recorder_collection_after_import(
    state: &Rc<RefCell<AppState>>,
    recorder: &RecorderApp,
    before: &std::collections::HashSet<usize>,
) {
    if recorder.recording_mode() != Some(eng::RecordMergeMode::Replace) {
        sync_recorder_collection_after_load(state, recorder);
        return;
    }
    let imported: Vec<SharedCommand> = state
        .borrow()
        .collection()
        .commands()
        .iter()
        .filter(|cmd| !before.contains(&(Arc::as_ptr(cmd) as *const () as usize)))
        .cloned()
        .collect();
    let file_path = state
        .borrow()
        .file_path()
        .map(std::path::Path::to_path_buf);
    recorder.with_collection_mut(|c| {
        c.set_play_macro_anchor_file(file_path.as_deref());
        for cmd in imported {
            c.add(cmd);
        }
    });
}

/// Push the document settings into the recorder (hotkeys, playback
/// count, record options) — `AppState` and `RecorderApp` keep separate
/// `Settings` copies, so every settings mutation re-syncs.
fn sync_settings(ctx: &ShellCtx) {
    let settings = ctx.state.borrow().settings().clone();
    // While a suspending dialog (SettingsForm, edit pending) holds
    // `hotkeys_suspended`, `set_settings`' unregister/register cycle
    // would re-arm the mains mid-dialog — a menu action that reaches
    // `sync_settings` while SettingsForm is open would resurrect the
    // global hotkeys C# keeps dead for the whole ShowDialog. Push the
    // snapshot without the hotkey cycle; `resume_main_hotkeys` re-arms
    // with the committed settings on close.
    if ctx.recorder.main_hotkeys_suspended_pub() {
        ctx.recorder.push_settings_no_hotkeys(settings);
    } else {
        ctx.recorder.set_settings(settings);
    }
}

/// Post-dialog bookkeeping shared by every edit outcome: mirror the
/// collection into the recorder and request a window refresh.
fn post_dialog(ctx: &ShellCtx) {
    post_dialog_inner(ctx, false);
}

/// [`post_dialog`] for edit/insert dialog closes (`finish_edit` /
/// `finish_edit3`) and the menu-outcome panic recovery.
fn post_edit_dialog(ctx: &ShellCtx) {
    post_dialog_inner(ctx, false);
}

/// [`post_dialog`] after a `LoadFile` (open picker, welcome
/// recent) — the load repopulates the merge base even mid-Replace
/// recording, see [`sync_recorder_collection_after_load`].
fn post_dialog_after_load(ctx: &ShellCtx) {
    post_dialog_inner(ctx, true);
}

/// [`post_dialog`] after an import — see
/// [`sync_recorder_collection_after_import`] for why this is not the
/// plain after-load sync during a Replace recording.
fn post_dialog_after_import(ctx: &ShellCtx, before: &std::collections::HashSet<usize>) {
    ctx.recorder.set_dialog_main_hidden(false);
    sync_recorder_collection_after_import(&ctx.state, &ctx.recorder, before);
    sync_settings(ctx);
    ctx.rows_stale.set(true);
    ctx.refresh.set(true);
}

fn post_dialog_inner(ctx: &ShellCtx, after_load: bool) {
    // `WinApi.ShowMacroRecorder` on `FormClosing` — any edit-dialog
    // close restores a main window hidden by F3 or a capture picker.
    ctx.recorder.set_dialog_main_hidden(false);
    if after_load {
        sync_recorder_collection_after_load(&ctx.state, &ctx.recorder);
    } else {
        sync_recorder_collection(&ctx.state, &ctx.recorder);
    }
    sync_settings(ctx);
    // A dialog close may have applied an in-place command mutation
    // (edit OK, bulk delay/coord apply) — the `Arc` fingerprint can't
    // see those, so force the row rebuild (zau fast path).
    ctx.rows_stale.set(true);
    ctx.refresh.set(true);
}

/// `UnregisterHotKeys()` for a modal suspend — depth-counted inside
/// [`RecorderApp`] so [`resume_main_hotkeys`]/panic recovery can tell
/// "mains dropped for a dialog" apart from "never armed", and nested
/// suspends stack instead of clearing early.
fn suspend_main_hotkeys(ctx: &ShellCtx) {
    ctx.recorder.suspend_main_hotkeys_pub();
}

/// `RegisterHotKeys()` counterpart — decrements the suspend depth and
/// re-arms the mains only when the LAST suspend resolves. Safe on
/// every dialog-close path: insert dialogs never suspended (depth
/// stays 0 → no-op), and `register_main_hotkeys` itself skips
/// already-armed actions so a stray extra call can't double-register.
fn resume_main_hotkeys(ctx: &ShellCtx) {
    ctx.recorder.resume_main_hotkeys_pub();
}

/// `ShowDialog(owner)` disables the owner for the dialog's whole
/// lifetime — while ANY modal sheet is up no menu/toolbar/list action
/// may run. The Slint dialogs are modeless, so the shell counts them
/// on `AppState` (`pending_dialog_blocks` is the single dispatch
/// guard) for the MiscDialogs that never set `pending_dialog`.
/// Call AFTER `show_placed`/`show` succeeds and pair with
/// [`modal_dialog_close`] on EVERY close path (OK/Cancel/X/native
/// close/panic) — a missed decrement leaves the UI permanently
/// blocked.
fn modal_dialog_open(ctx: &ShellCtx) {
    ctx.state.borrow_mut().modal_dialog_opened();
    owner_disable_acquire(ctx);
}

/// [`modal_dialog_open`] counterpart — call BEFORE `hide()` on every
/// close path so a `hide` panic can't latch the count.
fn modal_dialog_close(ctx: &ShellCtx) {
    ctx.state.borrow_mut().modal_dialog_closed();
    owner_disable_release(ctx);
}

/// TrialForm Register-`Ok` exit (U4, audit pivot 2026-12-13): the
/// form is still VISIBLE while `exit` runs — `Application.Exit`
/// first runs `MainForm_FormClosing`, whose dirty prompt can be
/// Cancelled, refusing the quit. The modal count must be released
/// before the exit attempt or `pending_dialog_blocks` refuses it
/// outright, but a refused (or panicking) exit leaves the form up,
/// so the count — and the owner-disable — must be restored;
/// otherwise the form sits modeless over a live owner and its later
/// Evaluate/X close decrements some OTHER dialog's count. Returns
/// whether the exit actually initiated. Generic over the three
/// steps so the release/restore pairing is unit-testable headlessly.
fn release_modal_for_exit(
    close: impl FnOnce(),
    open: impl FnOnce(),
    exit: impl FnOnce() -> bool,
) -> bool {
    close();
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(exit)) {
        Ok(true) => true,
        Ok(false) => {
            open();
            false
        }
        Err(payload) => {
            open();
            std::panic::resume_unwind(payload);
        }
    }
}

// ---------------------------------------------------------------------------
// OS-level owner-disable (UI-1 remainder)
// ---------------------------------------------------------------------------
//
// The dispatch/list freezes above stop in-process actions while a
// dialog is up, but the owner window itself could still be focused,
// moved, minimized or closed — the desktop UI `ShowDialog(owner)` disables
// the owner HWND for the dialog's whole lifetime. Windows gets the
// real thing (`EnableWindow`, the same primitive the WelcomeForm
// modality already used); the depth counter below is shared by the
// counted misc dialogs (`modal_dialog_open`/`close`) and the edit
// dialogs (`open_edit_dialog`/`finish_edit*`, which track modality
// via `pending_dialog` instead of the misc count), so nested or
// overlapping dialogs only re-enable the owner when the LAST one
// closes. Panic recovery in `handle_menu_outcome` resets the depth
// outright, mirroring `modal_dialogs_reset`.
//
// macOS general dialogs get a dim overlay child window over the
// owner instead of a sheet: `beginSheet:` re-anchors the dialog to
// the owner's titlebar (undoing the CenterParent placement every
// dialog here is built around) and needs the dialog's `NSWindow` at
// close time — the batch-1/3/4 edit openers encapsulate their form
// and expose only an `on_closed` outcome, so there is no handle to
// `endSheet:` from `finish_edit`. The overlay needs no dialog
// handle: it is installed/removed by the depth counter below,
// covers the owner's whole frame (content + traffic lights, so no
// click/move/minimize/close reaches the owner — unlike
// `ignoresMouseEvents`, whose clicks pass THROUGH to whatever is
// behind), moves with the owner as its child window, and sits at
// the owner's level, below the dialogs' modal-panel level.
// WelcomeForm keeps its sheet (its form handle is available on
// every close path). The launcher process reuses the same depth
// counter + primitives against its registered parent window
// (`launcher_owner_disable_acquire`/`release`, driven by the
// launcher's `dialog_open` transitions for EditHotkey/Settings).
// Linux/X11 gets the real pairing instead —
// `WM_TRANSIENT_FOR` + `_NET_WM_STATE_MODAL` applied per dialog
// window by `apply_linux_x11_modality` (the X connection lives in
// the engine crate, which already carries x11rb); Wayland-native
// still exposes no client-driven modal/owner-disable at all.

thread_local! {
    /// Depth of dialogs currently holding the owner disabled.
    static OWNER_DISABLE_DEPTH: Cell<u32> = const { Cell::new(0) };
}

/// Pure depth transition for [`owner_disable_acquire`] — returns the
/// new depth and whether this acquire is the one that must disable
/// the owner (0 -> 1).
fn owner_disable_acquire_depth(depth: u32) -> (u32, bool) {
    // Saturating: a leaked acquire must never panic (debug) or wrap
    // to 0 and re-disable an already-disabled owner (release).
    (depth.saturating_add(1), depth == 0)
}

/// Pure depth transition for [`owner_disable_release`] — returns the
/// new depth and whether this release is the one that must re-enable
/// the owner (1 -> 0). A stray release at depth 0 is a no-op, matching
/// the saturating `modal_dialog_closed`.
fn owner_disable_release_depth(depth: u32) -> (u32, bool) {
    if depth == 0 {
        (0, false)
    } else {
        (depth - 1, depth == 1)
    }
}

fn owner_disable_depth() -> u32 {
    OWNER_DISABLE_DEPTH.with(Cell::get)
}

/// A modal dialog (misc or edit) became visible — disable the owner
/// window at the OS level on the outermost acquire.
fn owner_disable_acquire(ctx: &ShellCtx) {
    let (depth, disable_now) = owner_disable_acquire_depth(owner_disable_depth());
    OWNER_DISABLE_DEPTH.with(|d| d.set(depth));
    if disable_now {
        set_owner_window_enabled(ctx, false);
    }
}

/// Counterpart of [`owner_disable_acquire`] — re-enable the owner on
/// the last release and hand activation back to it (a disabled owner
/// does not regain focus by itself when the dialog hides; the desktop UI
/// reactivates the owner as `ShowDialog` returns). Skipped while the
/// Welcome sheet owns the disable, and the foreground restore only
/// fires for a visible, non-minimized owner so the startup Trial
/// gate and tray-minimized schedule opens don't surface the main
/// window early.
fn owner_disable_release(ctx: &ShellCtx) {
    let (depth, enable_now) = owner_disable_release_depth(owner_disable_depth());
    OWNER_DISABLE_DEPTH.with(|d| d.set(depth));
    // Only Windows/macOS actually disabled the owner (EnableWindow /
    // dim overlay), so only they get the re-enable + foreground
    // restore — on Linux `foreground_window` would surface a main
    // window the X11 modal transient never disabled this way.
    #[cfg(any(windows, target_os = "macos"))]
    if enable_now && !welcome_dialog_open() {
        set_owner_window_enabled(ctx, true);
        if let Some(win) = ctx.window.upgrade() {
            let window = win.window();
            if window.is_visible() && !window.is_minimized() {
                crate::strips::foreground_window(window);
            }
        }
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = (ctx, enable_now);
    }
}

/// Panic recovery only: zero the depth and re-enable the owner
/// outright — a faulted open/close path must never leave the main
/// window permanently disabled. No foreground restore: the
/// ExceptionForm is about to take activation.
fn owner_disable_reset(ctx: &ShellCtx) {
    OWNER_DISABLE_DEPTH.with(|d| d.set(0));
    if !welcome_dialog_open() {
        set_owner_window_enabled(ctx, true);
    }
}

/// `EnableWindow` on the owner HWND (Windows) / dim overlay child
/// window over the owner (macOS); no-op elsewhere — Linux/X11
/// modality is per-dialog (`apply_linux_x11_modality`), and
/// Wayland-native has no client primitive.
fn set_owner_window_enabled(ctx: &ShellCtx, enabled: bool) {
    #[cfg(windows)]
    set_main_window_enabled(ctx, enabled);
    #[cfg(target_os = "macos")]
    set_macos_owner_overlay(ctx, enabled);
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = (ctx, enabled);
    }
}

/// Launcher counterpart of [`owner_disable_acquire`] — the launcher
/// binary has no [`ShellCtx`], so the owner is the window registered
/// via [`set_launcher_dialog_parent`]. Same depth counter (the
/// launcher is a separate process, so no interlock with the
/// recorder's dialogs) and same primitives: `EnableWindow(FALSE)`
/// on Windows, dim overlay on macOS, no-op on Linux (the launcher
/// dialogs already get the X11 modal transient from
/// [`apply_linux_x11_modality`]) and Wayland-native. Call when
/// `EditHotkeyForm`/`SettingsForm` opens (before `show()` — the
/// owner HWND/NSWindow already exists) and pair with
/// [`launcher_owner_disable_release`] on EVERY close path
/// (OK/Cancel/X/show-failure/panic), exactly where the launcher
/// clears its `dialog_open` flag.
pub fn launcher_owner_disable_acquire() {
    let (depth, disable_now) = owner_disable_acquire_depth(owner_disable_depth());
    OWNER_DISABLE_DEPTH.with(|d| d.set(depth));
    if disable_now {
        set_launcher_owner_enabled(false);
    }
}

/// Counterpart of [`launcher_owner_disable_acquire`] — re-enable
/// the launcher window on the last release and hand activation
/// back to it (visible, non-minimized owners only, like
/// [`owner_disable_release`]). Saturating: a stray release at
/// depth 0 (e.g. a panic path unwinding past an inner close that
/// already released) is a no-op.
pub fn launcher_owner_disable_release() {
    let (depth, enable_now) = owner_disable_release_depth(owner_disable_depth());
    OWNER_DISABLE_DEPTH.with(|d| d.set(depth));
    #[cfg(any(windows, target_os = "macos"))]
    if enable_now {
        set_launcher_owner_enabled(true);
        PARENT_WINDOW.with(|p| {
            if let Some(DialogParent::Launcher(w)) = p.borrow().as_ref() {
                if let Some(win) = w.upgrade() {
                    let window = win.window();
                    if window.is_visible() && !window.is_minimized() {
                        crate::strips::foreground_window(window);
                    }
                }
            }
        });
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = enable_now;
    }
}

/// [`set_owner_window_enabled`] for the launcher's registered
/// parent window instead of a [`ShellCtx`] main window.
fn set_launcher_owner_enabled(enabled: bool) {
    #[cfg(windows)]
    {
        let hwnd = PARENT_WINDOW.with(|p| match p.borrow().as_ref() {
            Some(DialogParent::Launcher(w)) => w.upgrade().and_then(|c| component_hwnd(&c)),
            _ => None,
        });
        if let Some(hwnd) = hwnd {
            set_hwnd_enabled(hwnd, enabled);
        }
    }
    #[cfg(target_os = "macos")]
    {
        let owner = PARENT_WINDOW.with(|p| match p.borrow().as_ref() {
            Some(DialogParent::Launcher(w)) => w.upgrade().and_then(|c| component_ns_window(&c)),
            _ => None,
        });
        set_macos_overlay_on(owner, enabled);
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = enabled;
    }
}

#[cfg(target_os = "macos")]
thread_local! {
    /// The installed owner-dim overlay, if any — retained here for
    /// exactly the depth counter's outermost acquire..release span.
    static OWNER_DISABLE_OVERLAY: RefCell<Option<objc2::rc::Retained<objc2_app_kit::NSWindow>>> =
        const { RefCell::new(None) };
}

/// macOS owner-disable (UI-1): install/remove a borderless dim
/// overlay as a child window covering the owner's whole frame.
/// The overlay absorbs every mouse event over the owner (content,
/// traffic lights, titlebar drag — the `EnableWindow(FALSE)`
/// surface), dims it like a sheet's parent, and moves with the
/// owner; the dialog itself stays CenterParent-placed at
/// modal-panel level, above the overlay's owner level. Borderless
/// windows cannot become key/main by default, so the overlay never
/// steals keyboard focus from the dialog. Residuals: Cmd-` can
/// still cycle key status to the owner (dispatch/list input are
/// already frozen in-process), and an owner resized by keyboard
/// (Window-menu Zoom) leaves the overlay at the old frame until
/// the dialog closes. Skipped while the Welcome sheet is up (it
/// already blocks the owner; an overlay could order above the
/// sheet) and while the owner is hidden/miniaturized (startup
/// Trial gate, tray opens — a child of an unmapped owner must not
/// float on its own).
#[cfg(target_os = "macos")]
fn set_macos_owner_overlay(ctx: &ShellCtx, enabled: bool) {
    let owner = ctx.window.upgrade().and_then(|w| component_ns_window(&w));
    set_macos_overlay_on(owner, enabled);
}

/// Core of [`set_macos_owner_overlay`] against an already-resolved
/// owner window (the recorder main window or the launcher window).
#[cfg(target_os = "macos")]
fn set_macos_overlay_on(
    owner: Option<objc2::rc::Retained<objc2_app_kit::NSWindow>>,
    enabled: bool,
) {
    use objc2::MainThreadOnly;
    use objc2_app_kit::{
        NSBackingStoreType, NSColor, NSWindow, NSWindowCollectionBehavior, NSWindowOrderingMode,
        NSWindowStyleMask,
    };
    if enabled {
        if let Some(overlay) = OWNER_DISABLE_OVERLAY.with(|o| o.borrow_mut().take()) {
            if let Some(parent) = overlay.parentWindow() {
                parent.removeChildWindow(&overlay);
            }
            overlay.orderOut(None);
        }
        return;
    }
    if welcome_dialog_open() || OWNER_DISABLE_OVERLAY.with(|o| o.borrow().is_some()) {
        return;
    }
    let Some(owner) = owner else {
        return;
    };
    if !owner.isVisible() || owner.isMiniaturized() {
        return;
    }
    let Some(mtm) = objc2::MainThreadMarker::new() else {
        return;
    };
    // SAFETY: main thread (every caller is a Slint UI callback,
    // confirmed by the marker above); the frame/style/backing
    // arguments are the documented
    // `initWithContentRect:styleMask:backing:defer:` contract, and
    // the returned window is retained in `OWNER_DISABLE_OVERLAY`
    // until the matching release orders it out.
    let overlay = unsafe {
        NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm),
            owner.frame(),
            NSWindowStyleMask::Borderless,
            NSBackingStoreType::Buffered,
            false,
        )
    };
    // We own the lifetime via the thread-local retain; AppKit must
    // not also release it on close.
    unsafe { overlay.setReleasedWhenClosed(false) };
    overlay.setOpaque(false);
    overlay.setBackgroundColor(Some(&NSColor::colorWithCalibratedWhite_alpha(0.0, 0.18)));
    overlay.setHasShadow(false);
    overlay.setIgnoresMouseEvents(false);
    overlay.setLevel(owner.level());
    overlay.setCollectionBehavior(
        NSWindowCollectionBehavior::Transient | NSWindowCollectionBehavior::IgnoresCycle,
    );
    // SAFETY: both windows are live and on the main thread; the
    // overlay is retained by the thread-local for the whole span
    // it is the owner's child.
    unsafe { owner.addChildWindow_ordered(&overlay, NSWindowOrderingMode::Above) };
    overlay.orderFront(None);
    OWNER_DISABLE_OVERLAY.with(|o| *o.borrow_mut() = Some(overlay));
}

/// Linux/X11 owner-modal (UI-1): make the just-shown dialog a modal
/// transient of the registered parent window (`WM_TRANSIENT_FOR` +
/// `_NET_WM_STATE_MODAL`, via the engine's X11 helper) so the WM
/// keeps it above the owner and refuses owner activation while it
/// is up — the X11 pairing Gtk/Qt use for `ShowDialog(owner)`.
/// Called from every `show_centered*`/`show_placed` opener, so edit
/// dialogs, misc dialogs and the launcher dialogs are all covered.
/// While the parent is hidden the attempt retries instead of
/// skipping: the startup Trial gate shows before `window.run()`
/// maps the main window, and modality must still land once it
/// appears (a transient of an unmapped owner can be kept unmapped
/// by the WM, so it is only applied once the owner is visible; a
/// parent that stays hidden, e.g. playback prompts, exhausts the
/// retry budget and stays modeless). Native handles
/// may not be realised in the same tick as `show()`, so retry like
/// [`center_dialog_retry`]. No-op off Linux (Windows uses
/// `EnableWindow`, macOS the dim overlay; Wayland-native exposes
/// no client modal primitive, XWayland windows still get this).
pub fn apply_linux_x11_modality<T: ComponentHandle + 'static>(form: &T) {
    #[cfg(target_os = "linux")]
    schedule_linux_x11_modality(form.as_weak(), 0);
    #[cfg(not(target_os = "linux"))]
    {
        let _ = form;
    }
}

#[cfg(target_os = "linux")]
fn schedule_linux_x11_modality<T: ComponentHandle + 'static>(weak: slint::Weak<T>, attempt: u8) {
    const MAX_ATTEMPTS: u8 = 60;
    const RETRY: std::time::Duration = std::time::Duration::from_millis(50);
    let Some(form) = weak.upgrade() else {
        return;
    };
    if try_apply_linux_x11_modality(&form) || attempt + 1 >= MAX_ATTEMPTS {
        return;
    }
    slint::Timer::single_shot(RETRY, move || {
        crate::dialog_shell::guard_dialog_action(|| {
            schedule_linux_x11_modality(weak, attempt + 1);
        })
    });
}

/// One modality attempt; `true` = applied or nothing to do,
/// `false` = native handles not realised yet — keep retrying.
#[cfg(target_os = "linux")]
fn try_apply_linux_x11_modality<T: ComponentHandle>(form: &T) -> bool {
    // A dialog closed before its native handle realised must not
    // gain a modal transient afterwards — the retry loop would
    // otherwise stamp modality onto a hidden window.
    if !form.window().is_visible() {
        return true;
    }
    // Parent must be visible (see `apply_linux_x11_modality`); a
    // hidden/absent parent is a permanent skip, not a retry.
    let parent = PARENT_WINDOW.with(|p| {
        let guard = p.borrow();
        match guard.as_ref() {
            Some(DialogParent::Main(w)) => w.upgrade().map(|c| {
                let win = c.window();
                (win.is_visible(), component_x11_window_id(&c))
            }),
            Some(DialogParent::Launcher(w)) => w.upgrade().map(|c| {
                let win = c.window();
                (win.is_visible(), component_x11_window_id(&c))
            }),
            None => None,
        }
    });
    // A hidden parent is NOT a permanent skip: at the startup
    // TrialForm gate the main window is still hidden when the gate
    // is shown and only maps when `window.run()` starts, right
    // after — retrying lets modality land once it is visible, so
    // the gate is raised above MainForm instead of staying buried
    // behind it (UI-2 finding, 2026-12-13). A parent that stays
    // hidden (playback prompts) exhausts the retry budget and the
    // dialog stays modeless, as before. Only an absent parent
    // (no recorder/launcher registered) is a permanent skip.
    let Some((visible, owner)) = parent else {
        return true;
    };
    if !visible {
        return false;
    }
    let (Some(dialog), Some(owner)) = (component_x11_window_id(form), owner) else {
        return false;
    };
    if dialog == owner {
        return true;
    }
    openrecorder_engine::backends::linux_x11_set_modal_dialog(dialog, owner);
    true
}

/// X11 window id of a realised component (`Xcb` or `Xlib` raw
/// handle); `None` before realisation or on Wayland-native.
#[cfg(target_os = "linux")]
fn component_x11_window_id<T: ComponentHandle>(form: &T) -> Option<u32> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let handle = form.window().window_handle();
    let rwh = handle.window_handle().ok()?;
    match rwh.as_raw() {
        RawWindowHandle::Xcb(xcb) => Some(xcb.window.get()),
        RawWindowHandle::Xlib(xlib) => u32::try_from(xlib.window).ok(),
        _ => None,
    }
}

/// `CenterParent` anchor for dialog placement — the recorder's
/// [`MainWindow`] or the launcher's [`LauncherWindow`]. `slint::Window`
/// is not `Clone`, so the anchor stores the component weak and reads
/// geometry through `window()`.
enum DialogParent {
    Main(slint::Weak<MainWindow>),
    Launcher(slint::Weak<LauncherWindow>),
}

thread_local! {
    /// Set once by [`ShellCtx::new`] / [`set_launcher_dialog_parent`];
    /// `None` before then.
    static PARENT_WINDOW: RefCell<Option<DialogParent>> =
        const { RefCell::new(None) };
    /// `WelcomeForm.ShowDialog` blocks `MainForm_Shown` — `/sched` must
    /// wait for the dialog to close. Modeless Slint can't block, so the
    /// scheduler timer polls this flag instead.
    static WELCOME_OPEN: Cell<bool> = const { Cell::new(false) };
}

/// Register the recorder main window as the `CenterParent` anchor —
/// called by [`ShellCtx::new`].
pub fn set_main_dialog_parent(window: &MainWindow) {
    PARENT_WINDOW.with(|p| *p.borrow_mut() = Some(DialogParent::Main(window.as_weak())));
}

/// Register the launcher window as the `CenterParent` anchor so
/// `EditHotkeyForm`/`SettingsForm` get `FormStartPosition.CenterParent`
/// placement. Called once by `openrecorder-launcher`.
pub fn set_launcher_dialog_parent(window: &LauncherWindow) {
    PARENT_WINDOW.with(|p| *p.borrow_mut() = Some(DialogParent::Launcher(window.as_weak())));
}

/// Whether the startup Welcome dialog is currently open.
pub fn welcome_dialog_open() -> bool {
    WELCOME_OPEN.with(Cell::get)
}

/// A blocking native dialog (message box or file picker) is on
/// screen. Its modal loop can fire the shell tick on Windows/macOS,
/// and that tick drains second-instance opens, file drops, reload
/// prompts, playback requests and record merges — each able to
/// replace the document or stack a second prompt while the first
/// decision (dirty-exit, discard, record-overwrite, save-as pick)
/// is still unanswered. The answer would then apply to a document
/// the user never saw prompted about: e.g. Yes on a stale discard
/// prompt wiping a file a forwarded open just loaded. While the
/// latch is held, nested native dialogs resolve to their safe
/// cancel answer without stacking, and the shell tick defers its
/// document-replacing drains until the dialog closes (the queues
/// stay untouched, so nothing is dropped). Atomic because the
/// record/play hotkey threads also read it indirectly through the
/// tick-deferred queues they feed.
static BLOCKING_DIALOG_OPEN: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Whether a blocking native dialog currently holds the latch.
pub fn blocking_dialog_open() -> bool {
    BLOCKING_DIALOG_OPEN.load(std::sync::atomic::Ordering::SeqCst)
}

/// Run `f` as the one blocking native dialog; `None` when another
/// is already open (the caller maps that to its safe cancel
/// answer). The latch is released even when `f` panics — a latched
/// flag would defer every forwarded open/drop/reload forever.
fn with_blocking_dialog<T>(f: impl FnOnce() -> T) -> Option<T> {
    use std::sync::atomic::Ordering;
    if BLOCKING_DIALOG_OPEN.swap(true, Ordering::SeqCst) {
        return None;
    }
    let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
    BLOCKING_DIALOG_OPEN.store(false, Ordering::SeqCst);
    match out {
        Ok(v) => Some(v),
        Err(payload) => std::panic::resume_unwind(payload),
    }
}

/// Blocking message prompt with the `rfd::MessageDialog` builder
/// shape every call site already uses. On Linux without `zenity`
/// (rfd's only Linux message backend) `show()` routes to the Slint
/// fallback prompt instead of silently resolving as `Cancel` — see
/// [`crate::fallback_prompt`] (audit F6). Elsewhere it is exactly
/// the rfd dialog, parented to the app window: rfd's parentless
/// macOS path falls back to a blocking `CFUserNotification` banner
/// that can wait forever for a response (observed: RECORD-special
/// confirm froze the whole UI); a real parent makes it a modal
/// `NSAlert`, matching the specified `MessageBox` semantics.
///
/// The parent must be *visible*: the recorder `hide()`s its main
/// window during recording/playback, and an `NSAlert` sheet attached
/// to a hidden `NSWindow` never appears while rfd's `runModal` blocks
/// the UI thread. When the registered parent is hidden, macOS
/// reparents to the first visible app window (the record/playback
/// strip) via [`crate::strips::visible_appkit_dialog_parent_view`].
pub struct NativeMessageDialog {
    title: String,
    description: String,
    level: rfd::MessageLevel,
    buttons: rfd::MessageButtons,
    /// Make the second button (No) the Enter/default button instead
    /// of the first (Yes). rfd exposes no default-button API, so
    /// off Windows this routes around it: the Linux fallback prompt
    /// takes an explicit default, and on macOS No is listed first
    /// (see `macos_swapped_default_buttons`). Only rfd's zenity
    /// backend would keep the first-button default, and the Linux
    /// routing below never lets a `default_second` prompt reach it.
    default_second: bool,
}

impl NativeMessageDialog {
    pub fn set_title(mut self, title: impl Into<String>) -> Self {
        self.title = title.into();
        self
    }

    pub fn set_description(mut self, description: impl Into<String>) -> Self {
        self.description = description.into();
        self
    }

    pub fn set_level(mut self, level: rfd::MessageLevel) -> Self {
        self.level = level;
        self
    }

    pub fn set_buttons(mut self, buttons: rfd::MessageButtons) -> Self {
        self.buttons = buttons;
        self
    }

    pub fn set_default_second(mut self, default_second: bool) -> Self {
        self.default_second = default_second;
        self
    }

    pub fn show(self) -> rfd::MessageDialogResult {
        // Nested while another blocking dialog is up (shell tick
        // inside its modal loop): resolve as Cancel, the safe
        // non-affirmative answer for every routed prompt, instead
        // of stacking a second box over the first decision.
        with_blocking_dialog(|| self.show_unlatched())
            .unwrap_or(rfd::MessageDialogResult::Cancel)
    }

    /// [`NativeMessageDialog::show`] without the latch — only for
    /// callers that already hold it (see `native_message_box`).
    fn show_unlatched(mut self) -> rfd::MessageDialogResult {
        // Bound the display text at this choke point: most callers
        // already hand over bounded lines, but macro-controlled
        // text reaches here unbounded from a few surfaces (an
        // edit-dialog IF/MESSAGE test, launcher playback), and a
        // native box wraps without scrolling — megabytes would
        // stall layout and grow it past the screen. The cut is
        // marked, never silent; buttons/answers are untouched.
        self.title = bounded_message_title(&self.title);
        self.description = bounded_message_body(&self.description);
        // A second-button default also routes to the fallback prompt
        // on Linux even when zenity exists: rfd's zenity backend
        // cannot move the default off Yes, and an unsolicited prompt
        // whose Enter discards unsaved work is worse than the
        // fallback's plainer chrome. A helper failure resolves as
        // Cancel below — the safe answer for such a prompt.
        if crate::fallback_prompt::message_fallback_needed()
            || (self.default_second && cfg!(target_os = "linux"))
        {
            use crate::fallback_prompt::{show_fallback_message, FallbackButtons, FallbackResult};
            let buttons = match self.buttons {
                rfd::MessageButtons::YesNo => FallbackButtons::YesNo,
                rfd::MessageButtons::YesNoCancel => FallbackButtons::YesNoCancel,
                _ => FallbackButtons::Ok,
            };
            return match show_fallback_message(
                &self.title,
                &self.description,
                buttons,
                self.default_second,
            ) {
                Some(FallbackResult::Ok) => rfd::MessageDialogResult::Ok,
                Some(FallbackResult::Yes) => rfd::MessageDialogResult::Yes,
                Some(FallbackResult::No) => rfd::MessageDialogResult::No,
                // Helper could not run: keep rfd's degraded answer.
                Some(FallbackResult::Cancel) | None => rfd::MessageDialogResult::Cancel,
            };
        }
        // macOS: no default-button API, but both rfd backends make
        // the FIRST button the default (the parented `NSAlert`'s
        // first-added button takes Return; the parentless
        // `CFUserNotification` takes its first title as the default
        // button). Listing No first through the custom-button
        // variants therefore moves Enter to No while keeping rfd's
        // sheet/modal/focus handling — and the blocking-dialog
        // latch the caller already holds. No takes the default
        // (rightmost) slot, Yes sits beside it.
        #[cfg(target_os = "macos")]
        if self.default_second {
            if let Some(buttons) = macos_swapped_default_buttons(&self.buttons) {
                let result = rfd_message_dialog()
                    .set_title(self.title.clone())
                    .set_description(self.description.clone())
                    .set_level(self.level)
                    .set_buttons(buttons)
                    .show();
                return macos_swapped_default_result(result);
            }
        }
        rfd_message_dialog()
            .set_title(self.title)
            .set_description(self.description)
            .set_level(self.level)
            .set_buttons(self.buttons)
            .show()
    }
}

/// macOS button list that makes No the default for a
/// `default_second` prompt: the same titles rfd's `YesNo` /
/// `YesNoCancel` would show, with No moved to the front, where both
/// macOS backends put the Enter/default button (see
/// `NativeMessageDialog::show_unlatched`). The custom variants are
/// only a vehicle for the ordering — on macOS rfd adds the titles
/// verbatim, in order. `None` for button sets with no No to promote
/// (the caller then shows the prompt unchanged). Pure so the
/// mapping is unit-testable off macOS.
#[cfg(any(target_os = "macos", test))]
fn macos_swapped_default_buttons(buttons: &rfd::MessageButtons) -> Option<rfd::MessageButtons> {
    match buttons {
        rfd::MessageButtons::YesNo => Some(rfd::MessageButtons::OkCancelCustom(
            "No".to_string(),
            "Yes".to_string(),
        )),
        rfd::MessageButtons::YesNoCancel => Some(rfd::MessageButtons::YesNoCancelCustom(
            "No".to_string(),
            "Yes".to_string(),
            "Cancel".to_string(),
        )),
        _ => None,
    }
}

/// Result of a [`macos_swapped_default_buttons`] prompt, back in
/// Yes/No terms. rfd reports the clicked custom title; anything
/// else (Escape/Cancel from the parentless backend, a backend
/// failure) is `Cancel` — the safe non-affirmative answer, never
/// read as Yes. Pure so the mapping is unit-testable off macOS.
#[cfg(any(target_os = "macos", test))]
fn macos_swapped_default_result(result: rfd::MessageDialogResult) -> rfd::MessageDialogResult {
    match result {
        rfd::MessageDialogResult::Custom(title) if title == "Yes" => rfd::MessageDialogResult::Yes,
        rfd::MessageDialogResult::Custom(title) if title == "No" => rfd::MessageDialogResult::No,
        _ => rfd::MessageDialogResult::Cancel,
    }
}

pub fn message_dialog() -> NativeMessageDialog {
    NativeMessageDialog {
        title: String::new(),
        description: String::new(),
        level: rfd::MessageLevel::Info,
        buttons: rfd::MessageButtons::Ok,
        default_second: false,
    }
}

/// Open an external link (Help contents / Online support / purchase /
/// upgrade / pricing) and report failure instead of swallowing it.
/// `Process.Start(url)` throws when no handler/browser exists; the
/// unchecked `open_url` discarded the shell's failure on every
/// platform (`xdg-open`/`open` nonzero exit, `ShellExecuteW` <= 32),
/// so the click silently did nothing. `report` is injectable for
/// tests; production shows the error box (over the still-open modal
/// Trial/UpdateFail sheet, like the register-invalid box).
fn open_url_or_report(
    host: &dyn eng::PlatformHost,
    url: &str,
    report: impl FnOnce(String),
) -> bool {
    match host.open_url_checked(url) {
        Ok(()) => true,
        Err(e) => {
            report(format!(
                "Could not open {}: {}",
                bounded_display_line(url),
                bounded_error_line(&e)
            ));
            false
        }
    }
}

fn open_url_reported(host: &dyn eng::PlatformHost, url: &str) {
    open_url_or_report(host, url, |msg| {
        message_dialog()
            .set_title("Error")
            .set_description(msg)
            .set_level(rfd::MessageLevel::Warning)
            .show();
    });
}

/// Text-editor commands for "Edit macro in notepad", best first.
///
/// Deliberate divergence from `Process.Start(file)`: this app
/// registers itself as the default `.mcr` handler on every start
/// (Windows ProgID / Linux mimeapps), so opening the file through
/// the shell association just relaunches/refocuses the recorder —
/// the menu promised a text editor and silently delivered the app
/// itself. Spawn a real editor instead: Notepad on Windows,
/// TextEdit on macOS, `$VISUAL`/`$EDITOR` then common GUI editors
/// on other Unix. No `xdg-open` fallback for the same reason.
fn text_editor_candidates(
    path: &Path,
    visual: Option<&str>,
    editor: Option<&str>,
) -> Vec<(String, Vec<std::ffi::OsString>)> {
    #[cfg(windows)]
    {
        let _ = (visual, editor);
        vec![("notepad.exe".into(), vec![path.as_os_str().to_os_string()])]
    }
    #[cfg(target_os = "macos")]
    {
        let _ = (visual, editor);
        vec![(
            "open".into(),
            vec![
                "-a".into(),
                "TextEdit".into(),
                path.as_os_str().to_os_string(),
            ],
        )]
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        // A dash-leading relative path would read as an editor flag.
        // Byte-wise so a non-UTF-8 name passes to the editor verbatim.
        let arg: std::ffi::OsString = if path.as_os_str().as_encoded_bytes().first() == Some(&b'-')
        {
            let mut prefixed = std::ffi::OsString::from("./");
            prefixed.push(path.as_os_str());
            prefixed
        } else {
            path.as_os_str().to_os_string()
        };
        let mut out: Vec<(String, Vec<std::ffi::OsString>)> = Vec::new();
        for env in [visual, editor].into_iter().flatten() {
            // Simple whitespace split (`code --wait`); no shell quoting.
            let mut parts = env.split_whitespace();
            if let Some(program) = parts.next() {
                let mut args: Vec<std::ffi::OsString> =
                    parts.map(std::ffi::OsString::from).collect();
                args.push(arg.clone());
                out.push((program.to_string(), args));
            }
        }
        for program in [
            "gnome-text-editor",
            "gedit",
            "kate",
            "xed",
            "mousepad",
            "pluma",
            "leafpad",
        ] {
            out.push((program.into(), vec![arg.clone()]));
        }
        out
    }
}

/// Try each editor candidate in order; report only when none
/// spawns, naming the path — never fail silently, never fall back
/// to the `.mcr` association (which is this app).
fn edit_in_text_editor_or_report(
    path: &Path,
    mut spawn: impl FnMut(&str, &[std::ffi::OsString]) -> std::io::Result<()>,
    report: impl FnOnce(String),
) -> bool {
    let visual = std::env::var("VISUAL").ok();
    let editor = std::env::var("EDITOR").ok();
    let candidates = text_editor_candidates(path, visual.as_deref(), editor.as_deref());
    let mut last_err = None;
    for (program, args) in &candidates {
        match spawn(program, args) {
            Ok(()) => return true,
            Err(e) => last_err = Some(e),
        }
    }
    report(format!(
        "Could not open {} in a text editor: {}",
        crate::file_drop::path_notice_line(path),
        last_err.map_or_else(
            || "no editor found".to_string(),
            |e| bounded_error_line(&e)
        )
    ));
    false
}

fn edit_in_text_editor_reported(path: &Path) {
    edit_in_text_editor_or_report(
        path,
        |program, args| {
            std::process::Command::new(program)
                .args(args)
                .spawn()
                .map(|_| ())
        },
        |msg| {
            message_dialog()
                .set_title("Error")
                .set_description(msg)
                .set_level(rfd::MessageLevel::Warning)
                .show();
        },
    );
}

/// A dialog that fails to create/show must not be a dead click or a
/// silent skip: `eprintln` is invisible in the GUI (WinExe has no
/// console), so surface the same "Error" box the launcher dialog
/// paths use. The caller keeps its own state cleanup (modal count,
/// open flags) — this only reports.
pub(crate) fn report_dialog_failure(what: &str, e: &dyn std::fmt::Display) {
    // Bounded escaped line: a backend error can embed an untrusted
    // path/name, which verbatim could forge log/dialog lines or
    // flood either surface. `what` is an internal literal at every
    // call site.
    let error = bounded_error_line(e);
    openrecorder_engine::err_line!("openrecorder: cannot {what}: {error}");
    message_dialog()
        .set_title("Error")
        .set_description(format!("Could not {what}: {error}"))
        .set_level(rfd::MessageLevel::Warning)
        .show();
}

/// Startup TrialForm gate failure is fatal, never fail-open: an
/// unlicensed launch whose gate form cannot be created/shown must
/// not silently proceed into the full app (that bypasses the
/// trial/licence gate entirely). C# `new TrialForm()`/`ShowDialog`
/// throwing routes to `Program.Main`'s catch -> ExceptionForm +
/// exit; the panic boundary in `main` is that path here (same as a
/// trial-marker IO failure in `GetTrialDaysLeft`).
fn startup_gate_form_failed(what: &str, e: &dyn std::fmt::Display) -> ! {
    panic!(
        "cannot {what} startup trial dialog: {}",
        bounded_error_line(e)
    )
}

fn rfd_message_dialog() -> rfd::MessageDialog {
    let dialog = rfd::MessageDialog::new();
    let parent = PARENT_WINDOW.with(|p| {
        let guard = p.borrow();
        match guard.as_ref() {
            Some(DialogParent::Main(w)) => w.upgrade().map(|c| {
                let win = c.window();
                (win.is_visible(), win.window_handle())
            }),
            Some(DialogParent::Launcher(w)) => w.upgrade().map(|c| {
                let win = c.window();
                (win.is_visible(), win.window_handle())
            }),
            None => None,
        }
    });
    match parent {
        Some((true, handle)) => dialog.set_parent(&handle),
        Some((false, handle)) => match hidden_parent_fallback() {
            Some(fallback) => dialog.set_parent(&fallback),
            // No visible window to reparent to — keep the hidden
            // parent rather than rfd's parentless CFUserNotification
            // path (the freeze this function exists to avoid).
            None => dialog.set_parent(&handle),
        },
        None => dialog,
    }
}

/// `MessageBoxIcon` values this implementation actually passes. rfd's
/// `MessageLevel` has no Question and no icon-less level (UI-10/H13),
/// so on Windows [`native_message_box`] calls `MessageBoxW` directly
/// — the same bypass `message_box_command_dialog` already uses for
/// `MB_DEFAULT_DESKTOP_ONLY`. Off Windows the rfd approximation is
/// unchanged (Question/icon-less -> Info).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NativeMessageIcon {
    None,
    Question,
    Information,
    Warning,
    Error,
}

/// `MessageBoxButtons` values routed through [`native_message_box`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NativeMessageButtons {
    Ok,
    YesNo,
    YesNoCancel,
}

/// Which button Enter activates in [`native_message_box_with_default`].
/// `First` (Yes/OK) is the long-standing default every prompt uses;
/// `Second` (No) is for unsolicited prompts where an Enter meant for
/// the editor must not discard unsaved work.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NativeMessageDefault {
    First,
    Second,
}

/// `DialogResult` subset [`native_message_box`] can return.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NativeMessageResult {
    Ok,
    Yes,
    No,
    Cancel,
}

/// Win32 `MB_*` style bits for `icon`/`buttons`/`default` (values
/// from `WinUser.h`: `MB_YESNOCANCEL` 0x3, `MB_YESNO` 0x4,
/// `MB_ICONERROR` 0x10, `MB_ICONQUESTION` 0x20, `MB_ICONWARNING`
/// 0x30, `MB_ICONINFORMATION` 0x40, `MB_DEFBUTTON2` 0x100;
/// `MB_OK`/`MB_DEFBUTTON1` are 0). Pure so the mapping is
/// unit-testable off Windows.
#[cfg(any(windows, test))]
fn windows_message_box_style(
    icon: NativeMessageIcon,
    buttons: NativeMessageButtons,
    default: NativeMessageDefault,
) -> u32 {
    let icon_bits = match icon {
        NativeMessageIcon::None => 0,
        NativeMessageIcon::Error => 0x10,
        NativeMessageIcon::Question => 0x20,
        NativeMessageIcon::Warning => 0x30,
        NativeMessageIcon::Information => 0x40,
    };
    let button_bits = match buttons {
        NativeMessageButtons::Ok => 0,
        NativeMessageButtons::YesNoCancel => 0x3,
        NativeMessageButtons::YesNo => 0x4,
    };
    let default_bits = match default {
        NativeMessageDefault::First => 0,
        NativeMessageDefault::Second => 0x100,
    };
    icon_bits | button_bits | default_bits
}

/// Win32 `ID*` return of `MessageBoxW` -> [`NativeMessageResult`]
/// (`IDOK` 1, `IDCANCEL` 2, `IDYES` 6, `IDNO` 7). Anything else
/// (0 = failure, e.g. no desktop) maps to `Cancel`, the safe
/// non-affirmative answer for every routed prompt.
#[cfg(any(windows, test))]
fn native_message_result_from_id(id: i32) -> NativeMessageResult {
    match id {
        1 => NativeMessageResult::Ok,
        6 => NativeMessageResult::Yes,
        7 => NativeMessageResult::No,
        _ => NativeMessageResult::Cancel,
    }
}

/// HWND of the registered dialog parent when it is visible. A hidden
/// owner (main window hidden during playback) would keep the box
/// off the taskbar and behind the strip, so the caller falls back
/// to a NULL owner — still modal to this thread, like the specified
/// ownerless `MessageBox.Show(text, caption, ...)` overloads.
#[cfg(windows)]
fn visible_parent_hwnd() -> Option<isize> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let handle = PARENT_WINDOW.with(|p| {
        let guard = p.borrow();
        match guard.as_ref() {
            Some(DialogParent::Main(w)) => w
                .upgrade()
                .filter(|c| c.window().is_visible())
                .map(|c| c.window().window_handle()),
            Some(DialogParent::Launcher(w)) => w
                .upgrade()
                .filter(|c| c.window().is_visible())
                .map(|c| c.window().window_handle()),
            None => None,
        }
    })?;
    let rwh = handle.window_handle().ok()?;
    let RawWindowHandle::Win32(w) = rwh.as_raw() else {
        return None;
    };
    Some(w.hwnd.get())
}

/// Blocking `MessageBox.Show(text, title, buttons, icon)` with the
/// exact C# icon on Windows (see [`NativeMessageIcon`]); rfd
/// approximation elsewhere. The native modal loop also disables a
/// visible owner for the box's lifetime, matching the desktop UI.
pub fn native_message_box(
    title: &str,
    text: &str,
    icon: NativeMessageIcon,
    buttons: NativeMessageButtons,
) -> NativeMessageResult {
    native_message_box_with_default(title, text, icon, buttons, NativeMessageDefault::First)
}

/// [`native_message_box`] with an explicit Enter/default button.
/// Exact on Windows (`MB_DEFBUTTON2`) and in the Linux fallback
/// prompt; on macOS `Second` lists No first, which is where both
/// rfd macOS backends put the default button (see
/// `macos_swapped_default_buttons`). The one caller that asks for
/// `Second` is the unsolicited file-watch reload prompt when Yes
/// would discard unsaved changes.
pub fn native_message_box_with_default(
    title: &str,
    text: &str,
    icon: NativeMessageIcon,
    buttons: NativeMessageButtons,
    default: NativeMessageDefault,
) -> NativeMessageResult {
    // One blocking dialog at a time: a nested call (shell tick
    // inside this box's modal loop) resolves as Cancel — the safe
    // answer for the dirty-exit/discard/overwrite prompts — rather
    // than stacking over the pending decision.
    with_blocking_dialog(|| native_message_box_unlatched(title, text, icon, buttons, default))
        .unwrap_or(NativeMessageResult::Cancel)
}

fn native_message_box_unlatched(
    title: &str,
    text: &str,
    icon: NativeMessageIcon,
    buttons: NativeMessageButtons,
    default: NativeMessageDefault,
) -> NativeMessageResult {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::HWND;
        use windows_sys::Win32::UI::WindowsAndMessaging::MessageBoxW;
        fn wide(s: &str) -> Vec<u16> {
            s.encode_utf16().chain(std::iter::once(0)).collect()
        }
        // Same display bound as the rfd/fallback choke point:
        // `MessageBoxW` wraps without scrolling, so unbounded
        // macro text would grow the box past the screen.
        let text_w = wide(&bounded_message_body(text));
        let caption_w = wide(&bounded_message_title(title));
        let owner = visible_parent_hwnd().unwrap_or(0) as HWND;
        // SAFETY: both buffers are NUL-terminated UTF-16 and outlive
        // the call; `owner` is the live visible parent HWND or NULL.
        // `MessageBoxW` blocks until dismissed — the modal contract.
        let id = unsafe {
            MessageBoxW(
                owner,
                text_w.as_ptr(),
                caption_w.as_ptr(),
                windows_message_box_style(icon, buttons, default),
            )
        };
        native_message_result_from_id(id)
    }
    #[cfg(not(windows))]
    {
        let level = match icon {
            // rfd has no Question/icon-less level; Info is the
            // documented closest surface (H13).
            NativeMessageIcon::None
            | NativeMessageIcon::Question
            | NativeMessageIcon::Information => rfd::MessageLevel::Info,
            NativeMessageIcon::Warning => rfd::MessageLevel::Warning,
            NativeMessageIcon::Error => rfd::MessageLevel::Error,
        };
        let rfd_buttons = match buttons {
            NativeMessageButtons::Ok => rfd::MessageButtons::Ok,
            NativeMessageButtons::YesNo => rfd::MessageButtons::YesNo,
            NativeMessageButtons::YesNoCancel => rfd::MessageButtons::YesNoCancel,
        };
        match message_dialog()
            .set_title(title)
            .set_description(text)
            .set_level(level)
            .set_buttons(rfd_buttons)
            .set_default_second(default == NativeMessageDefault::Second)
            .show_unlatched()
        {
            rfd::MessageDialogResult::Yes => NativeMessageResult::Yes,
            rfd::MessageDialogResult::No => NativeMessageResult::No,
            rfd::MessageDialogResult::Cancel => NativeMessageResult::Cancel,
            _ => NativeMessageResult::Ok,
        }
    }
}

/// The `MESSAGE BOX` command's dialog — C#
/// `Extensions.TopMostMessageBox(text, playbackForm, "Message",
/// MessageBoxButtons.OK, MessageBoxIcon.Information)` →
/// `MessageBox.Show(text, "Message", OK, Information, DefaultButton0,
/// MessageBoxOptions.DefaultDesktopOnly)` (the specification,
/// the specification). Blocks until dismissed; callers wrap it in
/// the reply-channel guard.
///
/// On Windows this calls `MessageBoxW` directly so the reference's exact
/// `dwStyle` survives: `MB_OK | MB_ICONINFORMATION |
/// MB_DEFAULT_DESKTOP_ONLY` with a NULL owner. the desktop UI
/// `MessageBox.Show` maps `MessageBoxOptions` straight onto the style
/// flags and keeps `hwndOwner = NULL` once `DefaultDesktopOnly` is set
/// (dotnet/winforms `MessageBox.ShowCore`), which is exactly
/// `MB_DEFAULT_DESKTOP_ONLY` — rfd's `MessageDialog` exposes no
/// equivalent flag (it only emits `MB_OK`/icon/button bits), so the
/// native call is the 1:1 path. (The C# helper is named "TopMost" but
/// sets NO topmost flag — the name is a misnomer; do not add
/// `MB_TOPMOST`/`HWND_TOPMOST`.)
///
/// Off Windows there is no `DefaultDesktopOnly` concept; the rfd
/// equivalent keeps the blocking modal contract with the same
/// caption/`Info` level.
#[cfg(windows)]
fn message_box_command_dialog(text: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        MessageBoxW, MB_DEFAULT_DESKTOP_ONLY, MB_ICONINFORMATION, MB_OK,
    };

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }
    let text_w = wide(&bounded_message_body(text));
    let caption_w = wide("Message");
    // SAFETY: both buffers are NUL-terminated UTF-16 and outlive the
    // call; `MessageBoxW` blocks until the user dismisses the dialog,
    // which is the modal contract this helper exists for.
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text_w.as_ptr(),
            caption_w.as_ptr(),
            MB_OK | MB_ICONINFORMATION | MB_DEFAULT_DESKTOP_ONLY,
        );
    }
}

#[cfg(not(windows))]
fn message_box_command_dialog(text: &str) {
    message_dialog()
        .set_title("Message")
        .set_description(text)
        .set_level(rfd::MessageLevel::Info)
        .show();
}

/// rfd parent substitute for the hidden-main-window case (macOS
/// only): wraps the `NSView*` resolved by
/// [`crate::strips::visible_appkit_dialog_parent_view`] so it
/// satisfies rfd's `set_parent` bounds (`HasWindowHandle` +
/// `HasDisplayHandle`). The display handle is unsupported — rfd only
/// consults it on portal/X11 paths.
#[cfg(target_os = "macos")]
struct AppKitDialogParent {
    ns_view: *mut core::ffi::c_void,
}

#[cfg(target_os = "macos")]
impl raw_window_handle::HasWindowHandle for AppKitDialogParent {
    fn window_handle(
        &self,
    ) -> Result<raw_window_handle::WindowHandle<'_>, raw_window_handle::HandleError> {
        let ns_view = std::ptr::NonNull::new(self.ns_view)
            .ok_or(raw_window_handle::HandleError::Unavailable)?;
        // SAFETY: `ns_view` points at the live `contentView` of a
        // visible `NSWindow` owned by this app; rfd only reads the
        // pointer to recover the `NSWindow` (`-[NSView window]`).
        Ok(unsafe {
            raw_window_handle::WindowHandle::borrow_raw(raw_window_handle::RawWindowHandle::AppKit(
                raw_window_handle::AppKitWindowHandle::new(ns_view),
            ))
        })
    }
}

#[cfg(target_os = "macos")]
impl raw_window_handle::HasDisplayHandle for AppKitDialogParent {
    fn display_handle(
        &self,
    ) -> Result<raw_window_handle::DisplayHandle<'_>, raw_window_handle::HandleError> {
        Err(raw_window_handle::HandleError::NotSupported)
    }
}

#[cfg(target_os = "macos")]
fn hidden_parent_fallback() -> Option<AppKitDialogParent> {
    crate::strips::visible_appkit_dialog_parent_view().map(|ns_view| AppKitDialogParent { ns_view })
}

#[cfg(not(target_os = "macos"))]
fn hidden_parent_fallback() -> Option<slint::WindowHandle> {
    None
}

fn set_welcome_open(open: bool) {
    WELCOME_OPEN.with(|f| f.set(open));
}

/// `FormStartPosition.CenterParent` compatibility: move `form`'s window to the
/// centre of the main window. No-op when no parent is registered.
/// Retries briefly after `show()` — the OS window (and a real size)
/// only exists once the event loop has realised it; centring against a
/// 0x0 parent produces negative coordinates that the WM clamps to the
/// screen corner (observed: Welcome at 0,30 instead of centred).
pub fn center_dialog<T: ComponentHandle + 'static>(form: &T) {
    center_dialog_retry(form.as_weak(), 0, None);
}

fn center_dialog_retry<T: ComponentHandle + 'static>(
    weak: slint::Weak<T>,
    attempt: u8,
    last_parent_size: Option<(u32, u32)>,
) {
    // ~3s of retries covers the startup resize (the main window opens at
    // min-width and the tick grows it to 1476 over the first ~2s).
    const MAX_ATTEMPTS: u8 = 60;
    const RETRY: std::time::Duration = std::time::Duration::from_millis(50);
    let Some(form) = weak.upgrade() else {
        return;
    };
    // Read the parent's geometry while the component upgrade is alive —
    // `ComponentHandle::window()` borrows the component.
    let parent_geom = PARENT_WINDOW.with(|p| {
        let guard = p.borrow();
        let geom = |win: &slint::Window| (win.position(), win.size());
        match guard.as_ref() {
            Some(DialogParent::Main(w)) => w.upgrade().map(|c| geom(c.window())),
            Some(DialogParent::Launcher(w)) => w.upgrade().map(|c| geom(c.window())),
            None => None,
        }
    });
    let Some((parent_pos, parent_size)) = parent_geom else {
        return;
    };
    let child = form.window();
    if !child.is_visible() {
        // Closed before placement settled — do not keep moving a
        // hidden window (or fight a later re-show's placement).
        return;
    }
    // `size()` is the *content* size for decorated windows — the
    // CenterParent target is the outer frame, so add the native
    // titlebar/border extras (0 for `no-frame` windows).
    let inner = child.size();
    let (ex, ey) = crate::strips::native_frame_extra(child);
    let child_size = slint::PhysicalSize::new(
        inner.width.saturating_add(ex.max(0.0).round() as u32),
        inner.height.saturating_add(ey.max(0.0).round() as u32),
    );
    let dims = (parent_size.width, parent_size.height);
    let ready = dims.0 != 0 && dims.1 != 0 && child_size.width != 0 && child_size.height != 0;
    if ready {
        let x = parent_pos.x + (parent_size.width as i32 - child_size.width as i32) / 2;
        let y = parent_pos.y + (parent_size.height as i32 - child_size.height as i32) / 2;
        child.set_position(slint::PhysicalPosition::new(x, y));
    }
    // Stop once the parent size is stable across two readings — the
    // retry loop exists for the startup resize, not to fight a user
    // dragging the dialog after it is placed.
    let stable = ready && last_parent_size == Some(dims);
    if attempt < MAX_ATTEMPTS && !stable {
        let weak = weak.clone();
        slint::Timer::single_shot(RETRY, move || {
            crate::dialog_shell::guard_dialog_action(|| {
                center_dialog_retry(weak, attempt + 1, Some(dims));
            })
        });
    }
}

/// `show()` + [`center_dialog`] + fixed-dialog chrome in one call so
/// every FixedDialog-family opener gets `CenterParent` placement and
/// the specified non-resizable/no-taskbar chrome without repeating the trio.
/// (Every C# dialog is a FixedDialog/FixedSingle/FixedToolWindow and
/// goes through here.)
pub(crate) fn show_centered<T: ComponentHandle + 'static>(
    form: &T,
) -> Result<(), slint::PlatformError> {
    form.show()?;
    center_dialog(form);
    crate::strips::install_fixed_dialog_chrome(form);
    apply_linux_x11_modality(form);
    Ok(())
}

/// `Sizable` variant of [`show_centered`] — `EditCSharpForm`
/// (`FormBorderStyle.Sizable` = 4): resizable, standard 32px caption,
/// max/close buttons only (`MinimizeBox=false` + `ShowInTaskbar=false`
/// inherited from `BaseEditForm`), `ShowIcon=false`, resize floor from
/// `MinimumSize = 769x607` (outer). The only caller.
pub(crate) fn show_centered_resizable<T: ComponentHandle + 'static>(
    form: &T,
) -> Result<(), slint::PlatformError> {
    form.show()?;
    center_dialog(form);
    crate::strips::install_csharp_editor_dialog_chrome(form);
    apply_linux_x11_modality(form);
    Ok(())
}

/// Which native-chrome path [`show_placed`] installs.
#[derive(Clone, Copy)]
pub(crate) enum DialogChromePick {
    /// `ShowInTaskbar=true` fixed dialog, still raised like a modal.
    Taskbar,
    /// Fixed dialog, taskbar entry, no topmost raise (UpdateProgress).
    TaskbarPlain,
    /// `FixedToolWindow` (ColorPickerForm).
    FixedToolWindow,
}

/// `show()` + placement + chrome in one call. `center_screen` selects
/// `FormStartPosition.CenterScreen` (1) over the default
/// `CenterParent` (4); `chrome` picks the taskbar/toolwindow variant —
/// see [`DialogChromePick`].
pub(crate) fn show_placed<T: ComponentHandle + 'static>(
    form: &T,
    center_screen: bool,
    chrome: DialogChromePick,
) -> Result<(), slint::PlatformError> {
    form.show()?;
    if center_screen {
        center_dialog_screen(form);
    } else {
        center_dialog(form);
    }
    match chrome {
        DialogChromePick::Taskbar => crate::strips::install_fixed_taskbar_dialog_chrome(form),
        DialogChromePick::TaskbarPlain => {
            crate::strips::install_fixed_taskbar_plain_dialog_chrome(form)
        }
        DialogChromePick::FixedToolWindow => {
            crate::strips::install_fixed_toolwindow_dialog_chrome(form)
        }
    }
    apply_linux_x11_modality(form);
    Ok(())
}

/// `FormStartPosition.CenterScreen` compatibility: move `form`'s window to the
/// centre of the primary working area. Unlike [`center_dialog`] this
/// does not need the parent window, so it also works while the main
/// window is hidden (the TrialForm startup gate).
fn center_dialog_screen<T: ComponentHandle + 'static>(form: &T) {
    center_dialog_screen_retry(form.as_weak(), 0);
}

fn center_dialog_screen_retry<T: ComponentHandle + 'static>(weak: slint::Weak<T>, attempt: u8) {
    const MAX_ATTEMPTS: u8 = 60;
    const RETRY: std::time::Duration = std::time::Duration::from_millis(50);
    let Some(form) = weak.upgrade() else {
        return;
    };
    let child = form.window();
    if !child.is_visible() {
        return;
    }
    let inner = child.size();
    let (ex, ey) = crate::strips::native_frame_extra(child);
    let child_size = slint::PhysicalSize::new(
        inner.width.saturating_add(ex.max(0.0).round() as u32),
        inner.height.saturating_add(ey.max(0.0).round() as u32),
    );
    if child_size.width == 0 || child_size.height == 0 {
        if attempt < MAX_ATTEMPTS {
            let weak = weak.clone();
            slint::Timer::single_shot(RETRY, move || {
                crate::dialog_shell::guard_dialog_action(|| {
                    center_dialog_screen_retry(weak, attempt + 1);
                })
            });
        }
        return;
    }
    let Some((wx, wy, ww, wh)) = crate::strips::primary_working_area() else {
        // Transient failure (Linux NSScreen empty, early startup) —
        // keep retrying like the zero-size path above instead of
        // abandoning CenterScreen permanently.
        if attempt < MAX_ATTEMPTS {
            let weak = weak.clone();
            slint::Timer::single_shot(RETRY, move || {
                crate::dialog_shell::guard_dialog_action(|| {
                    center_dialog_screen_retry(weak, attempt + 1);
                })
            });
        }
        return;
    };
    // The working area is in points on macOS and physical px on
    // Windows/Linux-X11; `child_size`/`set_position` are always
    // physical px.
    let (wx, wy) = crate::strips::strip_position_pixels(wx, wy, child.scale_factor());
    #[cfg(any(windows, target_os = "linux"))]
    let (ww, wh) = (ww, wh);
    #[cfg(not(any(windows, target_os = "linux")))]
    let (ww, wh) = {
        let sf = child.scale_factor();
        ((ww as f32 * sf) as i32, (wh as f32 * sf) as i32)
    };
    let x = wx + (ww - child_size.width as i32) / 2;
    let y = wy + (wh - child_size.height as i32) / 2;
    child.set_position(slint::PhysicalPosition::new(x, y));
}

// ===========================================================================
// Native dialogs (rfd)
// ===========================================================================

/// `MessageBox.Show(text)` — modal info box (the specified default icon/button).
/// `MessageBox.Show(text, title)` — callers that pass an explicit C#
/// caption (`"Error"` for hotkey conflicts, `"Info"` for Smart-Rec)
/// use this so the title is verbatim too.
fn notify_user_titled(text: &str, title: &str) {
    message_dialog()
        .set_title(title)
        .set_description(text)
        .show();
}

/// Edit-dialog `MessageBox.Show` — caption and icon kind come from the
/// C# call site (`"Error"`+Warning for validation, titled info boxes
/// for IF-test/help).
fn notify_request(request: &NotifyRequest) {
    // `NotifyRequest.warning` is `MessageBoxIcon.Warning` (48); the
    // non-warning forms are the no-icon overloads (see
    // `NotifyRequest`), exact on Windows via `native_message_box`.
    native_message_box(
        request.title.unwrap_or(""),
        &request.text,
        if request.warning {
            NativeMessageIcon::Warning
        } else {
            NativeMessageIcon::None
        },
        NativeMessageButtons::Ok,
    );
}

/// Yes/No `MessageBox` — `true` on Yes. `title` is the specified caption
/// (`"Confirmation"` for the dirty/record prompts, app name elsewhere).
fn confirm_yes_no_titled(text: &str, title: &str) -> bool {
    // `MessageBoxIcon.Question` (32) at every routed call site.
    confirm_yes_no_titled_icon(text, title, NativeMessageIcon::Question)
}

fn confirm_yes_no_titled_icon(text: &str, title: &str, icon: NativeMessageIcon) -> bool {
    native_message_box(title, text, icon, NativeMessageButtons::YesNo) == NativeMessageResult::Yes
}

/// The `ConfirmDiscard` text (`MainForm.ConfirmDiscard`).
const DISCARD_MESSAGE: &str = "Are you sure? Changes are not saved!";

/// The shared dirty-document Yes/No prompt — `OpenFile`/`LoadFile`
/// guard: "Are you sure? Changes are not
/// saved!", title "Confirmation". `true` = proceed.
pub fn confirm_discard_open() -> bool {
    confirm_yes_no_titled(DISCARD_MESSAGE, "Confirmation")
}

/// The C# record-overwrite text.
const RECORD_OVERWRITE_MESSAGE: &str =
    "Are you sure? The recording will overwrite your existing macro!";

/// The `OverwritePrompt` check shared by every `SaveFileDialog`
/// site (W3-M4): the desktop UI `SaveFileDialog` defaults
/// `OverwritePrompt = true`, so `GetSaveFileName` shows the OS
/// `"path" already exists.\r\nDo you want to replace it?` Yes/No under
/// caption "Confirm Save As" and re-shows the picker on No. rfd 0.17.2's
/// Windows backend (`win_cid`) never sets `FOS_OVERWRITEPROMPT`, so the
/// save pickers below re-implement it. `true` = proceed with `path`.
///
/// Windows-only shim: AppKit `NSSavePanel`, GTK
/// `do_overwrite_confirmation` and zenity `--confirm-overwrite` already
/// prompt natively, and a second port-side prompt would double-ask
/// there (audit `w3-file-flows-deep` F1). The typed-path fallback
/// picker prompts nowhere natively, so it prompts here instead — on
/// the FINAL path (after any `DefaultExt` append), not the typed name:
/// typing `foo` writes `foo.mcr`, and prompting about `foo` would let
/// an existing `foo.mcr` be replaced unconfirmed. That last gap is
/// not fallback-only: a native picker that returns the extensionless
/// typed name (`foo`) prompted, if at all, about `foo` — never about
/// the `foo.mcr` the append then targets — so an appended final path
/// prompts here on every platform, as does a symlink pick, whose
/// target (replaced, or created when the link dangles) the native
/// prompt never names. Only an un-appended, non-symlink final path
/// (the exact name the native dialog returned, and therefore the
/// exact name it already confirmed) skips the second prompt off
/// Windows.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum OverwriteAnswer {
    Proceed,
    /// "No" — re-show the picker, like `GetSaveFileName` looping.
    Repick,
    /// The prompt itself could not run — abort the pick rather than
    /// loop the picker forever.
    Abort,
}

/// Whether [`confirm_save_overwrite`] must prompt itself for the
/// final path: always on Windows (no native prompt) and for the
/// typed-path fallback (no native prompt), on every platform
/// when the default extension was appended after the picker
/// returned — the native prompt, if any, covered the typed name,
/// not this final path — and whenever the final path is a
/// symlink to a differently-named target: the native prompt
/// names only the link, while the write keeps the link and
/// replaces its target, so the user confirmed replacing one
/// file while another was destroyed (the compile CLI prompt
/// names the target for the same reason). A dangling link
/// prompts for the same reason one step earlier: `exists`
/// follows the link and reads as missing, so no native prompt
/// covers it, yet the write silently creates the target —
/// possibly in another directory. An un-appended, non-symlink
/// existing path off Windows was already confirmed by the
/// native dialog itself, and a plain missing path needs no
/// prompt anywhere.
fn overwrite_prompt_needed(
    exists: bool,
    fallback: bool,
    windows: bool,
    appended: bool,
    symlink_target: bool,
) -> bool {
    symlink_target || (exists && (fallback || windows || appended))
}

/// The differently-named file a save through `path` actually
/// lands on, when `path` is a symlink to one — the existing
/// target it replaces, or the not-yet-existing target a dangling
/// link makes it create. `None` for a plain path or an
/// unresolvable chain (the writer's own guard reports it).
fn overwrite_symlink_target(path: &Path) -> Option<PathBuf> {
    let target = eng::resolve_symlink_target(path).ok()?;
    (target != path).then_some(target)
}

/// The save-confirm body: the OS overwrite wording with the full
/// path, plus the symlink target when the write replaces that
/// instead of the named link. A dangling link's target does not
/// exist yet, so the body asks about creating it rather than
/// claiming an overwrite. A symlinked parent directory hides the
/// landing file the same way a final link does (`linkdir/out`
/// replaces `realdir/out`), so when this prompt runs the body
/// also names the resolved landing path when it differs from
/// the target spelling; it does not add a prompt of its own —
/// an un-appended existing pick under a symlinked parent off
/// Windows was still confirmed by the native dialog naming the
/// typed path, and a fresh pick there prompts nowhere, like any
/// fresh pick.
fn overwrite_confirm_message(path: &Path, target: Option<&Path>) -> String {
    let landing_note = match eng::resolved_landing_path(path) {
        Some(landing) => format!(
            " (resolves to \"{}\")",
            crate::file_drop::path_notice_line(&landing)
        ),
        None => String::new(),
    };
    if let Some(target) = target.filter(|target| !target.exists()) {
        return format!(
            "\"{}\" is a symlink to \"{}\"{}, which does not exist yet.\n\
             Do you want to create it?",
            crate::file_drop::path_notice_line(path),
            crate::file_drop::path_notice_line(target),
            landing_note
        );
    }
    let target_note = match target {
        Some(target) => format!(
            " (symlink to \"{}\")",
            crate::file_drop::path_notice_line(target)
        ),
        None => String::new(),
    };
    format!(
        "\"{}\"{}{} already exists.\nDo you want to replace it?",
        crate::file_drop::path_notice_line(path),
        target_note,
        landing_note
    )
}

fn confirm_save_overwrite(path: &Path, appended: bool) -> OverwriteAnswer {
    let fallback = crate::fallback_prompt::file_fallback_needed();
    let target = overwrite_symlink_target(path);
    if !overwrite_prompt_needed(
        path.exists(),
        fallback,
        cfg!(windows),
        appended,
        target.is_some(),
    ) {
        return OverwriteAnswer::Proceed;
    }
    let message = overwrite_confirm_message(path, target.as_deref());
    if fallback {
        use crate::fallback_prompt::{show_fallback_message, FallbackButtons, FallbackResult};
        return match show_fallback_message(
            "Confirm Save As",
            &message,
            FallbackButtons::YesNo,
            false,
        ) {
            Some(FallbackResult::Yes) => OverwriteAnswer::Proceed,
            Some(_) => OverwriteAnswer::Repick,
            None => OverwriteAnswer::Abort,
        };
    }
    // Closest rfd surface to the OS prompt: same caption and Yes/No
    // shape; the body keeps the OS wording with the full path.
    // The OS "Confirm Save As" prompt carries a warning icon.
    if confirm_yes_no_titled_icon(&message, "Confirm Save As", NativeMessageIcon::Warning) {
        OverwriteAnswer::Proceed
    } else {
        OverwriteAnswer::Repick
    }
}

/// True when a save pick names a directory rather than a file: an
/// existing directory, a trailing-separator / `.` / `..` spelling
/// (`Path::file_name` normalizes `foo/.` to `foo`, hiding the
/// directory intent), or a path with no file name at all (`/`, `.`,
/// `..`, empty). Native save dialogs never return these, but the
/// typed-path fallback picker pre-fills the home directory with a
/// trailing separator — pressing OK without typing a name used to
/// append the `DefaultExt` to the raw string and write a hidden
/// `~/.exe` / `~/.mcr`, reporting success for a file the user never
/// named. The compile CLI rejects the same `-o` shapes outright.
fn save_pick_is_directory_like(path: &Path) -> bool {
    let raw = path.as_os_str().as_encoded_bytes();
    raw.ends_with(b"/")
        || raw.ends_with(b"/.")
        || raw.ends_with(b"/..")
        || (cfg!(windows)
            && (raw.ends_with(b"\\") || raw.ends_with(b"\\.") || raw.ends_with(b"\\..")))
        || path.file_name().is_none()
        || path.is_dir()
}

/// Save-picker loop shared by Save As / Compile to EXE / COPY FILE
/// browse: pick, append `default_ext` when the name has no extension
/// (`DefaultExt` compatibility — see [`dotnet_has_extension`]), run
/// the caller's certain-rejection check (`validate`) on that final
/// path, and only then the overwrite confirm. `None` = cancelled
/// (or a prompt could not run). A directory-like pick
/// (see [`save_pick_is_directory_like`]) re-shows the picker, like
/// the overwrite prompt's "No" — checked both on the raw pick and
/// on the final path, so typing `foo` when `foo.exe` is an existing
/// directory also re-prompts instead of confirming an overwrite of
/// a directory. `validate` runs before `confirm` so a pick that is
/// certainly unusable (a non-UTF-8 COPY FILE target, a compile
/// output naming the open macro) is rejected without first asking
/// the user to confirm replacing the existing file: `Repick`
/// re-shows the picker after reporting, `Abort` cancels outright.
/// `confirm` also receives whether the default extension was
/// appended: an appended final path was never the name the native
/// dialog confirmed, so it needs its own overwrite prompt even
/// where the native dialog prompts (see
/// [`overwrite_prompt_needed`]).
fn pick_save_path(
    mut pick: impl FnMut() -> Option<PathBuf>,
    default_ext: Option<&str>,
    mut validate: impl FnMut(&Path) -> OverwriteAnswer,
    mut confirm: impl FnMut(&Path, bool) -> OverwriteAnswer,
) -> Option<PathBuf> {
    loop {
        let path = pick()?;
        if save_pick_is_directory_like(&path) {
            continue;
        }
        let (path, appended) = match default_ext {
            Some(ext) if !dotnet_has_extension(&path) => {
                let mut s = path.into_os_string();
                s.push(".");
                s.push(ext);
                (PathBuf::from(s), true)
            }
            _ => (path, false),
        };
        if path.is_dir() {
            continue;
        }
        match validate(&path) {
            OverwriteAnswer::Proceed => {}
            OverwriteAnswer::Repick => continue,
            OverwriteAnswer::Abort => return None,
        }
        match confirm(&path, appended) {
            OverwriteAnswer::Proceed => return Some(path),
            OverwriteAnswer::Repick => continue,
            OverwriteAnswer::Abort => return None,
        }
    }
}

/// [`pick_save_path`] that also captures a before-state snapshot
/// of the final path immediately before the overwrite confirm
/// runs on it, and returns that snapshot with the pick. The
/// writer must honour it: a file that appears after a
/// no-existing-output pick, or is swapped in for the file the
/// user confirmed replacing, while the confirm prompt is open
/// was never confirmed, so writing over it unasked would
/// clobber unseen content. Capturing only at write time (as
/// Save As used to, unlike the compile export) absorbed exactly
/// that change into the before-state. A "No" re-pick discards
/// the earlier snapshot: the returned snapshot always describes
/// the returned path. Where the save picker confirms natively
/// (macOS/Linux), the final path is only known once the picker
/// returns, so the capture runs immediately on that return; the
/// residual window is the native confirm-to-return gap itself,
/// which no caller-side snapshot can precede.
fn pick_save_path_capturing<T>(
    mut pick: impl FnMut() -> Option<PathBuf>,
    default_ext: Option<&str>,
    mut validate: impl FnMut(&Path) -> OverwriteAnswer,
    mut confirm: impl FnMut(&Path, bool) -> OverwriteAnswer,
    capture: impl Fn(&Path) -> T,
) -> Option<(PathBuf, T)> {
    let mut snapshot = None;
    let output = pick_save_path(
        || pick(),
        default_ext,
        |path| validate(path),
        |path, appended| {
            let captured = capture(path);
            let answer = confirm(path, appended);
            snapshot = match answer {
                OverwriteAnswer::Proceed => Some(captured),
                OverwriteAnswer::Repick | OverwriteAnswer::Abort => None,
            };
            answer
        },
    )?;
    // `pick_save_path` only returns a path after `confirm`
    // answered Proceed for it, which stores that path's snapshot.
    let snapshot = snapshot.expect("confirmed save pick carries its snapshot");
    Some((output, snapshot))
}

/// Whether a path can land in a `String` verbatim: valid UTF-8
/// and free of CR/LF. For a picked path headed into a command
/// field, a CR/LF in the name (legal on Unix) is destroyed by the
/// single-line field (LF becomes a space) and by commit
/// normalisation (CR is dropped), so accepting it would silently
/// store a mangled spelling naming a different (or no) file. The
/// elevated-relaunch string commands need the same guarantee: a
/// non-UTF-8 path would be U+FFFD-mangled by `display()` /
/// `to_string_lossy()`, and a CR/LF cannot appear inside the
/// AppleScript string literal the macOS relay builds.
fn path_representable_as_string(path: &Path) -> bool {
    path.to_str().is_some_and(|s| !s.contains(['\r', '\n']))
}

/// Pick loop for the remaining `String`-typed destinations (edit-dialog
/// browse fields and the PLAY MACRO browse, whose result is written
/// back into the `.mcr` as text): a non-UTF-8 or CR/LF name can't
/// round-trip (a mangled path would name the wrong file), so report
/// the rejection and re-show the picker instead of silently dropping
/// the pick — the user just chose that file and deserves to know why
/// nothing happened. `None` = picker cancelled. The document
/// Open/Save As/Import pickers do NOT use this: `open_file` /
/// `save_as_file` / `import_file` take `&Path`, so those picks pass
/// through verbatim (Recent skips and the scheduler refuses non-UTF-8
/// names at their own String-store boundaries).
fn pick_utf8_path(
    mut pick: impl FnMut() -> Option<PathBuf>,
    mut report: impl FnMut(&Path),
) -> Option<String> {
    loop {
        let path = pick()?;
        if path_representable_as_string(&path) {
            return path.to_str().map(str::to_string);
        }
        report(&path);
    }
}

/// The unusable-pick rejection shown by the `String`-typed picker
/// sites (edit-dialog browse and PLAY MACRO browse, which keep
/// their field unchanged on cancel).
pub fn report_unusable_picked_path(path: &Path) {
    // `{:?}` escapes controls/non-UTF-8 bytes but is unbounded; run
    // it through the bounded line so an extreme-length pick cannot
    // flood the log (the escaped byte spelling survives).
    let (log_reason, message) = if path.to_str().is_none() {
        (
            "is not valid UTF-8",
            "The selected path is not valid UTF-8 and cannot be used. \
             Please choose a different file.",
        )
    } else {
        (
            "contains a line break",
            "The selected path contains a line break and cannot be used. \
             Please choose a different file.",
        )
    };
    openrecorder_engine::err_line!(
        "openrecorder: picked path {} {log_reason}; cannot use it",
        bounded_display_line(&format!("{path:?}"))
    );
    message_dialog()
        .set_level(rfd::MessageLevel::Error)
        .set_description(message)
        .show();
}

/// Native open-file picker, or the Slint path-entry fallback on
/// Linux when neither the portal nor `zenity` can answer rfd
/// (audit F6, see [`crate::fallback_prompt`]). `title` is only used
/// by the fallback (rfd's Linux/Windows pickers take the OS default
/// caption, as before).
fn pick_file_dialog_unlatched(
    filters: &[(&str, &[&str])],
    directory: Option<&Path>,
    file_name: Option<&str>,
    title: &str,
) -> Option<PathBuf> {
    if crate::fallback_prompt::file_fallback_needed() {
        return fallback_file_dialog(filters, directory, file_name, title, false);
    }
    let mut dialog = rfd::FileDialog::new();
    for (name, extensions) in filters {
        dialog = dialog.add_filter(*name, extensions);
    }
    if let Some(dir) = directory {
        dialog = dialog.set_directory(dir);
    }
    if let Some(name) = file_name {
        dialog = dialog.set_file_name(name);
    }
    dialog.pick_file()
}

/// Save-file twin of [`pick_file_dialog`].
fn save_file_dialog_unlatched(
    filters: &[(&str, &[&str])],
    directory: Option<&Path>,
    file_name: Option<&str>,
    title: &str,
) -> Option<PathBuf> {
    if crate::fallback_prompt::file_fallback_needed() {
        return fallback_file_dialog(filters, directory, file_name, title, true);
    }
    let mut dialog = rfd::FileDialog::new();
    for (name, extensions) in filters {
        dialog = dialog.add_filter(*name, extensions);
    }
    if let Some(dir) = directory {
        dialog = dialog.set_directory(dir);
    }
    if let Some(name) = file_name {
        dialog = dialog.set_file_name(name);
    }
    dialog.save_file()
}

/// Latched [`pick_file_dialog_unlatched`]: a picker requested while
/// another blocking dialog is up resolves as cancelled instead of
/// stacking — the shell tick defers the drains that would ask, so
/// this only fires on direct re-entry.
pub fn pick_file_dialog(
    filters: &[(&str, &[&str])],
    directory: Option<&Path>,
    file_name: Option<&str>,
    title: &str,
) -> Option<PathBuf> {
    with_blocking_dialog(|| pick_file_dialog_unlatched(filters, directory, file_name, title))
        .flatten()
}

/// Latched [`save_file_dialog_unlatched`] — see [`pick_file_dialog`].
/// While the save picker is up the tick must not swap the document
/// under it: the picked path would then write (and clear the dirty
/// flag of) a document the user never chose to save there.
pub fn save_file_dialog(
    filters: &[(&str, &[&str])],
    directory: Option<&Path>,
    file_name: Option<&str>,
    title: &str,
) -> Option<PathBuf> {
    with_blocking_dialog(|| save_file_dialog_unlatched(filters, directory, file_name, title))
        .flatten()
}

/// The path the fallback entry starts with: the caller's
/// directory, else `HOME`, plus the file name (or a trailing
/// separator on save). A relative (or empty) `HOME` counts as
/// missing — seeding the entry with it would pre-fill a
/// cwd-relative path, so accepting the seed would open/save
/// under whatever directory the app was launched from instead
/// of the user's home (the same rule the base-dir lookups
/// apply). The caller's directory is the user's own current
/// folder and passes through as given.
fn fallback_initial_path(
    directory: Option<&Path>,
    home: Option<&std::ffi::OsStr>,
    file_name: Option<&str>,
    save: bool,
) -> PathBuf {
    let mut initial = directory
        .map(Path::to_path_buf)
        .or_else(|| {
            home.filter(|h| Path::new(h).is_absolute())
                .map(PathBuf::from)
        })
        .unwrap_or_default();
    if let Some(name) = file_name {
        initial.push(name);
    } else if save {
        // A trailing separator makes the intended directory obvious
        // and leaves the cursor where the file name goes.
        initial.push("");
    }
    initial
}

fn fallback_file_dialog(
    filters: &[(&str, &[&str])],
    directory: Option<&Path>,
    file_name: Option<&str>,
    title: &str,
    save: bool,
) -> Option<PathBuf> {
    let filter_hint = filters
        .iter()
        .map(|(name, _)| *name)
        .collect::<Vec<_>>()
        .join("; ");
    let hint = if filter_hint.is_empty() {
        format!(
            "No native file dialog is available on this system \
             (no xdg-desktop-portal / zenity).\nType the full path of the file to {}.",
            if save { "save" } else { "open" }
        )
    } else {
        format!(
            "No native file dialog is available on this system \
             (no xdg-desktop-portal / zenity).\nType the full path of the file to {} \
             ({filter_hint}).",
            if save { "save" } else { "open" }
        )
    };
    let initial =
        fallback_initial_path(directory, std::env::var_os("HOME").as_deref(), file_name, save);
    // No overwrite prompt here: the save callers run
    // `confirm_save_overwrite` on the FINAL path (after the
    // `DefaultExt` append), which prompts through the fallback
    // message when this typed-path picker was used — prompting on
    // the typed name here would confirm the wrong file.
    match crate::fallback_prompt::show_fallback_file(title, &hint, &initial.to_string_lossy()) {
        Some(path) => path,
        // Helper could not run: keep rfd's degraded answer.
        None => None,
    }
}

fn pick_open_file() -> Option<PathBuf> {
    pick_open_file_in(None)
}

/// [`pick_open_file`] seeded in `directory` (the PLAY MACRO browse
/// starts in the folder the field already names).
fn pick_open_file_in(directory: Option<&Path>) -> Option<PathBuf> {
    // `openFileDialog1.Filter` = "Macro files (*.mcr)|*.mcr|All files
    // (*.*)|*.*". The `*` extension maps to the `*.*` pattern on the
    // Windows backend; on macOS `setAllowedFileTypes` has no wildcard
    // entry so non-.mcr files stay greyed (documented platform gap).
    pick_file_dialog(
        &[
            ("Macro files (*.mcr)", &["mcr"]),
            ("All files (*.*)", &["*"]),
        ],
        directory,
        None,
        "Open",
    )
}

/// the desktop UI `FileDialog` `DefaultExt` compatibility: `ProcessFileNames` calls
/// `Path.HasExtension(fileName)` on the typed name and appends
/// `"." + DefaultExt` only when it returns false. In that branch
/// `GetExtension` is always empty, so the append is unconditional.
///
/// .NET `Path.HasExtension` scans the last path component from the end
/// and reports an extension for the FIRST '.' it meets — unless that
/// dot is the final character, in which case it returns false. Rust's
/// `Path::extension` diverges on the leading-dot edge:
///   * `.mcr` -> Rust `None` (would append -> `.mcr.mcr`); .NET TRUE
///     (the dot is not the last char) -> NO append.
///   * `foo.` -> Rust `Some("")`; .NET false -> append -> `foo..mcr`
///     (the double-extension quirk is faithful the desktop UI behavior and
///     stays).
fn dotnet_has_extension(path: &Path) -> bool {
    let name = path.file_name().unwrap_or_else(|| path.as_os_str());
    let bytes = name.as_encoded_bytes();
    match bytes.iter().rposition(|&b| b == b'.') {
        Some(i) => i + 1 < bytes.len(),
        None => false,
    }
}

/// Why the document save must refuse `path`, or `None` to
/// proceed. Runs as the save picker's `validate` step, before
/// the overwrite confirm, so a pick the guarded writer certainly
/// refuses is reported and re-picked without first asking the
/// user to confirm replacing the existing file — Yes there only
/// produced the write error, reading as a confirmed overwrite
/// that never happened, after the Save-As tail had already
/// re-pointed the document at the unwritable target (the same
/// pre-prompt guards the compile picker runs in
/// [`compile_output_rejection`]). The certain refusals mirror
/// `write_file_guarded` / the engine atomic writer: a name
/// Windows would mangle (the pick and its resolved target), a
/// symlink chain that resolves nowhere, an existing non-regular
/// node (FIFO/device/socket — a directory already re-picks in
/// [`pick_save_path`]) or read-only file, and a target directory
/// that does not exist or is not a directory, including a
/// dangling link into one, whose overwrite confirm would
/// otherwise ask to create a file that can never land. Anything
/// merely likely to fail (permissions on the directory, a full
/// disk) is left to the write, which surfaces the real error;
/// the writer re-checks every shape before writing regardless,
/// so a target swapped after validation is still refused there.
fn save_output_rejection(path: &Path) -> Option<String> {
    fn reject(result: std::io::Result<()>) -> Option<String> {
        result.err().map(|e| bounded_display_line(&e.to_string()))
    }
    if let Some(msg) = reject(eng::ensure_not_mangled_windows_write_path(path)) {
        return Some(msg);
    }
    let effective = match eng::resolve_symlink_target(path) {
        Ok(effective) => effective,
        Err(e) => return Some(bounded_display_line(&e.to_string())),
    };
    if let Some(msg) = reject(eng::ensure_not_mangled_windows_write_path(&effective)) {
        return Some(msg);
    }
    if let Ok(md) = std::fs::metadata(&effective) {
        if !md.is_file() {
            return Some(format!(
                "{} is not a regular file",
                crate::file_drop::path_notice_line(&effective)
            ));
        }
        if md.permissions().readonly() {
            return Some(format!(
                "{} is read-only",
                crate::file_drop::path_notice_line(&effective)
            ));
        }
        return None;
    }
    let Some(parent) = effective.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return None; // bare file name: the cwd is the parent
    };
    match std::fs::metadata(parent) {
        Ok(md) if md.is_dir() => None,
        Ok(_) => Some(format!(
            "Save directory is not a directory: {}",
            crate::file_drop::path_notice_line(parent)
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(format!(
            "Save directory does not exist: {}",
            crate::file_drop::path_notice_line(parent)
        )),
        // Unstat-able for another reason (permissions): the write
        // itself surfaces the real error.
        Err(_) => None,
    }
}

fn pick_save_file() -> Option<(PathBuf, crate::file_watch::DiskSnapshot)> {
    pick_save_file_with(
        || save_file_dialog(&[("Macro files", &["mcr"])], None, None, "Save As"),
        confirm_save_overwrite,
        |msg| {
            message_dialog()
                .set_title("Error")
                .set_description(msg)
                .set_level(rfd::MessageLevel::Error)
                .show();
        },
    )
}

/// [`pick_save_file`] with injectable picker/confirm/report, so
/// the validate-before-overwrite-confirm ordering is testable
/// without a native dialog.
fn pick_save_file_with(
    pick: impl FnMut() -> Option<PathBuf>,
    confirm: impl FnMut(&Path, bool) -> OverwriteAnswer,
    mut report: impl FnMut(&str),
) -> Option<(PathBuf, crate::file_watch::DiskSnapshot)> {
    // `saveMacroDialog.DefaultExt = "mcr"` appends the extension when
    // the typed name has none; the overwrite confirm then runs on
    // that final path (see `pick_save_path`). The snapshot is
    // captured at that confirm and threaded to
    // `save_as_file_expecting`, so a target appearing or changing
    // while the prompt is open refuses instead of being
    // clobbered unasked (see `pick_save_path_capturing`).
    pick_save_path_capturing(
        pick,
        Some("mcr"),
        // The document path is kept verbatim, non-UTF-8 included;
        // the only certain rejections are the writer's own
        // refusal shapes (see `save_output_rejection`), reported
        // and re-picked before the overwrite confirm, like the
        // directory-like pick and the confirm's "No".
        |path| match save_output_rejection(path) {
            Some(msg) => {
                report(&msg);
                OverwriteAnswer::Repick
            }
            None => OverwriteAnswer::Proceed,
        },
        confirm,
        crate::file_watch::capture_disk_snapshot,
    )
}

fn pick_browse_file(
    target: BrowseTarget,
    current: &str,
    stored: &str,
    initial_display: &str,
) -> Option<String> {
    pick_browse_file_with(
        target,
        current,
        stored,
        initial_display,
        |dir| pick_file_dialog(&[], dir, None, "Open"),
        // The COPY FILE "To" browse is a save dialog — the overwrite
        // prompt applies here too (no default extension).
        |dir| save_file_dialog(&[], dir, None, "Save As"),
        confirm_save_overwrite,
        report_unusable_picked_path,
    )
}

/// [`pick_browse_file`] with injectable pickers, so the per-target
/// routing through the unusable-pick guard and the seed folder are
/// testable without a native dialog. The picker seeds in the folder
/// the field already names (`current`, resolved to an existing
/// folder by `launcher_dialogs::browse_initial_dir_for_field_display` — a
/// deleted folder falls back to its nearest existing ancestor, a
/// bare or empty field to the picker default), so a second Browse
/// after picking a file starts where the first pick landed
/// instead of the picker default. While the field still shows the
/// stored value (`stored`, as loaded), the seed comes from that
/// verbatim spelling: the single-line field turns a stored LF in
/// a directory component into a space and commit normalisation
/// drops a CR, so seeding from the shown text alone opened the
/// picker in the mangled namesake folder (or an ancestor when no
/// namesake exists) instead of the file's real folder. Text
/// edited away from its initial display (`initial_display`, as
/// first shown when the dialog opened) seeds from the typed
/// spelling — including an edit to a CR-less namesake of a
/// stored CR folder, which normalises alike and so slipped past
/// the untouched check — and cancel still leaves the field —
/// and its verbatim OK commit —
/// untouched. The picked path lands in a `String` command
/// field that is written back into the `.mcr` verbatim — a
/// non-UTF-8 name would bake U+FFFD into the file (our model is
/// UTF-8 `String` end-to-end, documented residual BD44) and a
/// CR/LF name would be mangled by the single-line field, so every
/// target rejects such a pick loudly and re-shows the picker,
/// never filling the field with a lossy spelling. For the
/// save-dialog `CopyFileTo` target the rejection runs inside
/// `pick_save_path` as its `validate` step, before the overwrite
/// confirm: picking an existing unusable file must not ask
/// "replace it?" first and only then report the path unusable.
/// `None` (cancel, including cancel after a rejection) leaves the
/// field untouched at the call site.
fn pick_browse_file_with(
    target: BrowseTarget,
    current: &str,
    stored: &str,
    initial_display: &str,
    mut open_pick: impl FnMut(Option<&Path>) -> Option<PathBuf>,
    mut save_pick: impl FnMut(Option<&Path>) -> Option<PathBuf>,
    mut confirm: impl FnMut(&Path, bool) -> OverwriteAnswer,
    report: impl Fn(&Path),
) -> Option<String> {
    let seed = crate::launcher_dialogs::browse_initial_dir_for_field_display(
        current,
        Some(Path::new(stored)),
        initial_display,
    );
    match target {
        BrowseTarget::CopyFileTo => pick_utf8_path(
            || {
                pick_save_path(
                    || save_pick(seed.as_deref()),
                    None,
                    |path| {
                        if path_representable_as_string(path) {
                            OverwriteAnswer::Proceed
                        } else {
                            report(path);
                            OverwriteAnswer::Repick
                        }
                    },
                    &mut confirm,
                )
            },
            &report,
        ),
        _ => pick_utf8_path(|| open_pick(seed.as_deref()), &report),
    }
}

/// PLAY MACRO browse: same `String`-field guard and field-folder
/// seeding as [`pick_browse_file`] — an unusable pick is reported
/// and the picker re-shown instead of silently leaving the field
/// unchanged or baking a mangled namesake into the `.mcr`.
fn pick_play_macro_file(current: &str, stored: &str, initial_display: &str) -> Option<String> {
    pick_play_macro_file_with(
        current,
        stored,
        initial_display,
        pick_open_file_in,
        report_unusable_picked_path,
    )
}

fn pick_play_macro_file_with(
    current: &str,
    stored: &str,
    initial_display: &str,
    mut pick: impl FnMut(Option<&Path>) -> Option<PathBuf>,
    report: impl FnMut(&Path),
) -> Option<String> {
    let seed = crate::launcher_dialogs::browse_initial_dir_for_field_display(
        current,
        Some(Path::new(stored)),
        initial_display,
    );
    pick_utf8_path(|| pick(seed.as_deref()), report)
}

// ===========================================================================
// Edit-dialog dispatch
// ===========================================================================

fn command_at(ctx: &ShellCtx, index: usize) -> Option<SharedCommand> {
    ctx.state.borrow().collection().get(index).cloned()
}

/// `EditDialogBase` hooks for the batch-1/4 openers.
fn edit1_hooks(ctx: &ShellCtx) -> EditDialogHooks {
    EditDialogHooks {
        notify: Some(Rc::new(|req| notify_request(&req))),
        hide_recorder: {
            let recorder = ctx.recorder.clone();
            Some(Rc::new(move || recorder.set_dialog_main_hidden(true)))
        },
        set_main_hidden: {
            let recorder = ctx.recorder.clone();
            Some(Rc::new(move |hidden| {
                recorder.set_dialog_main_hidden(hidden)
            }))
        },
        mark_dirty: Some(dirty_mark(ctx)),
        prevent_form_close: None,
    }
}

/// Batch-2 hooks: notify + the browse file picker + the MOVE WINDOW
/// get-size probe (`PlatformHost::window_info_by_title` —
/// `WinApi.GetHWndByCaption`/`GetWindowState`/`GetWndPosition`).
fn edit2_hooks(ctx: &ShellCtx, host: &Arc<dyn eng::PlatformHost>) -> Edit2DialogHooks {
    Edit2DialogHooks {
        notify: Some(Rc::new(|req| notify_request(&req))),
        pick_file: Some(Rc::new(pick_browse_file)),
        window_probe: Some(Rc::new({
            let host = host.clone();
            move |caption| {
                host.window_info_by_title(caption)
                    .map(|(state, rect)| dialogs_edit2::move_wnd_probe(state, rect))
            }
        })),
        mark_dirty: Some(dirty_mark(ctx)),
        // One cell per opened dialog — the failed-Test latch is shared
        // by the OK/Cancel/X close paths in `attach_ok_cancel` and the
        // `btnTest` helpers reached through `as_edit1_hooks`.
        prevent_form_close: Some(Rc::new(std::cell::Cell::new(false))),
    }
}

/// `BaseEditForm.btnOk_Click`'s `WasChanged = true` — fired at the top of
/// every edit-dialog OK handler via [`EditDialogHooks::mark_dirty`].
fn dirty_mark(ctx: &ShellCtx) -> Rc<dyn Fn()> {
    let ctx = ctx.clone();
    Rc::new(move || ctx.state.borrow_mut().note_dialog_ok_attempt())
}

/// `on_closed` for the batch-1/4 openers — `DialogResult.OK` runs
/// `confirm_dialog`, `Cancel` runs `cancel_dialog` (insert-cancel
/// removes the pending row, edit-cancel is a no-op — all inside
/// `AppState`).
fn finish_edit(ctx: &ShellCtx, dialog_id: u64, outcome: DialogOutcome) {
    // Stale callback from a superseded dialog window — drop it.
    if ctx.state.borrow().pending_dialog_id() != Some(dialog_id) {
        return;
    }
    // Re-enable the owner BEFORE the state ops, same panic-ordering
    // rule as the hotkey resume below.
    owner_disable_release(ctx);
    // `OpenSelectedItemForEditing` re-registers hotkeys after the
    // edit form closes (insert dialogs never suspended them) — the
    // `hotkeys_suspended` flag knows which case this was. Resume
    // BEFORE the state ops: `guard_dialog_action` only shows the
    // ExceptionForm on panic — it does NOT resume, so a fault inside
    // `confirm_dialog`/`cancel_dialog` would latch the flag and leave
    // mains dead forever.
    resume_main_hotkeys(ctx);
    {
        let mut state = ctx.state.borrow_mut();
        match outcome {
            DialogOutcome::Confirmed => {
                state.confirm_dialog();
            }
            DialogOutcome::Cancelled => {
                state.cancel_dialog();
            }
        }
    }
    post_edit_dialog(ctx);
}

/// `on_closed` for the batch-3 openers — `Confirmed` first swaps in the
/// freshly built command (edit3 commands can't be mutated through the
/// trait object), then runs the same confirm/cancel bookkeeping.
fn finish_edit3(
    ctx: &ShellCtx,
    dialog_id: u64,
    index: usize,
    outcome: DialogOutcome,
    replacement: Option<SharedCommand>,
) {
    // Stale callback from a superseded dialog window — drop it so a
    // late OK can't `replace_command` at a stale index or consume a
    // newer dialog's pending state.
    if ctx.state.borrow().pending_dialog_id() != Some(dialog_id) {
        return;
    }
    // Same owner re-enable rule as `finish_edit`.
    owner_disable_release(ctx);
    // Same hotkey-resume rule as `finish_edit` — resume BEFORE the
    // state ops so a panic can't latch `hotkeys_suspended`.
    resume_main_hotkeys(ctx);
    {
        let mut state = ctx.state.borrow_mut();
        match outcome {
            DialogOutcome::Confirmed => {
                if let Some(new_cmd) = replacement {
                    state.replace_command(index, new_cmd);
                }
                state.confirm_dialog();
            }
            DialogOutcome::Cancelled => {
                state.cancel_dialog();
            }
        }
    }
    post_edit_dialog(ctx);
}

/// `Rc<dyn Fn(DialogOutcome)>` shared by the batch-2 chrome wiring.
fn closed_cb(ctx: &ShellCtx, dialog_id: u64) -> Rc<dyn Fn(DialogOutcome)> {
    let ctx = ctx.clone();
    Rc::new(move |outcome| finish_edit(&ctx, dialog_id, outcome))
}

/// Callback-registration surface the batch-2 `.slint` forwarders
/// expose (`ok-pressed`/`cancel-pressed` on every form, `test-pressed`/
/// `help-pressed` on the four IF forms). `ComponentHandle` alone does
/// not carry them, so the helpers below are bounded by these traits.
trait Edit2Chrome {
    fn on_ok_cb(&self, f: impl FnMut() + 'static);
    fn on_cancel_cb(&self, f: impl FnMut() + 'static);
}

/// `BaseEditIfForm` chrome subset.
trait Edit2IfChrome: Edit2Chrome {
    fn on_test_cb(&self, f: impl FnMut() + 'static);
    fn on_help_cb(&self, f: impl FnMut() + 'static);
}

macro_rules! impl_edit2_chrome {
    ($($t:ty),+ $(,)?) => {$(
        impl Edit2Chrome for $t {
            fn on_ok_cb(&self, f: impl FnMut() + 'static) {
                self.on_ok_pressed(f);
            }
            fn on_cancel_cb(&self, f: impl FnMut() + 'static) {
                self.on_cancel_pressed(f);
            }
        }
    )+};
}

impl_edit2_chrome!(
    crate::EditFileOpenForm,
    crate::EditCopyFileForm,
    crate::EditDelFileForm,
    crate::EditIfFileExistsForm,
    crate::EditCloseWindowForm,
    crate::EditSwitchToWindowForm,
    crate::EditMoveWndForm,
    crate::EditIfWindowExistsForm,
    crate::EditIfWndInFocusForm,
    crate::EditIfProcessForm,
    crate::EditSetClipForm,
    crate::EditIncrClipForm,
    crate::EditTypeTextForm,
    crate::EditTypeDateForm,
    crate::EditTypeEnvirForm,
);

macro_rules! impl_edit2_if_chrome {
    ($($t:ty),+ $(,)?) => {$(
        impl Edit2IfChrome for $t {
            fn on_test_cb(&self, f: impl FnMut() + 'static) {
                self.on_test_pressed(f);
            }
            fn on_help_cb(&self, f: impl FnMut() + 'static) {
                self.on_help_pressed(f);
            }
        }
    )+};
}

impl_edit2_if_chrome!(
    crate::EditIfFileExistsForm,
    crate::EditIfWindowExistsForm,
    crate::EditIfWndInFocusForm,
    crate::EditIfProcessForm,
);

/// `BaseEditForm.OnClosing`: `e.Cancel = PreventFormClose;
/// PreventFormClose = false` — consume the armed latch; `true` means
/// THIS close attempt is cancelled and the dialog stays open once.
fn take_prevent_close(cell: &Option<Rc<Cell<bool>>>) -> bool {
    cell.as_ref().is_some_and(|c| c.replace(false))
}

/// Batch-2 `btnOK`/`btnCancel` wiring — the `edit2_*.slint` forwarders
/// expose `on_ok_pressed`/`on_cancel_pressed`; `commit` is the draft's
/// `from_form(..).commit(&cmd)` pair captured per kind. `prevent_close`
/// is the shared `PreventFormClose` latch (see [`EditDialogHooks`]).
fn attach_ok_cancel<C>(
    form: &C,
    notify: Option<Rc<dyn Fn(NotifyRequest)>>,
    mark_dirty: Option<Rc<dyn Fn()>>,
    prevent_close: Option<Rc<Cell<bool>>>,
    close_claimed: Rc<Cell<bool>>,
    closed: &Rc<dyn Fn(DialogOutcome)>,
    commit: impl Fn(&C) -> Result<(), DialogReject> + 'static,
) where
    C: Edit2Chrome + FocusField + ComponentHandle + 'static,
{
    // Once-guard shared by OK/Cancel/native-X (and, on the IF
    // dialogs, the Test/Help chrome in [`attach_if_chrome`]): a
    // queued second event after the first close must not re-run
    // `commit` (the stale-`dialog_id` check in `finish_edit` only
    // drops the bookkeeping, after the draft already mutated the
    // command). Claimed only at the actual close, so a rejected OK
    // or an armed prevent-close latch leaves the dialog fully live.
    let weak = form.as_weak();
    let closed_ok = closed.clone();
    let hooks = EditDialogHooks {
        notify: notify.clone(),
        hide_recorder: None,
        set_main_hidden: None,
        mark_dirty: mark_dirty.clone(),
        prevent_form_close: prevent_close.clone(),
    };
    let prevent_ok = prevent_close.clone();
    let claimed_ok = close_claimed.clone();
    form.on_ok_cb(move || {
        crate::dialog_shell::guard_dialog_action(|| {
            if claimed_ok.get() {
                return;
            }
            let Some(f) = weak.upgrade() else {
                return;
            };
            if let Some(md) = &hooks.mark_dirty {
                md();
            }
            match commit(&f) {
                Ok(()) => {
                    // `OnClosing` runs AFTER `SaveCommand`: an armed
                    // latch (failed Test) cancels this successful close once.
                    if take_prevent_close(&prevent_ok) {
                        return;
                    }
                    claimed_ok.set(true);
                    // Close callback (hotkey resume + pending-dialog
                    // heal via `finish_edit`) BEFORE `hide()`: a `hide`
                    // panic must not skip `resume_main_hotkeys` — that
                    // would latch `hotkeys_suspended` and leave every
                    // edit/menu action dead. Same ordering as the misc
                    // dialogs' modal-close+resume-then-hide path.
                    closed_ok(DialogOutcome::Confirmed);
                    let _ = f.hide();
                }
                Err(reject) => {
                    // A rejected OK is still a close attempt in C# —
                    // `OnClosing` consumed and reset the latch.
                    let _ = take_prevent_close(&prevent_ok);
                    dialogs_edit1::notify_reject_focus(&f, &hooks, &reject);
                }
            }
        })
    });
    let weak = form.as_weak();
    let closed_cancel = closed.clone();
    let prevent_cancel = prevent_close.clone();
    let claimed_cancel = close_claimed.clone();
    form.on_cancel_cb(move || {
        crate::dialog_shell::guard_dialog_action(|| {
            if claimed_cancel.get() {
                return;
            }
            if let Some(f) = weak.upgrade() {
                // `OnClosing` cancels the close once when armed.
                if take_prevent_close(&prevent_cancel) {
                    return;
                }
                claimed_cancel.set(true);
                // Same resume-before-hide ordering as the OK path.
                closed_cancel(DialogOutcome::Cancelled);
                let _ = f.hide();
            }
        })
    });
    {
        // Native window close (traffic-light X / WM_CLOSE) takes the
        // same path as the Cancel button — C#'s non-client close
        // yielded DialogResult.Cancel.
        let weak = form.as_weak();
        let closed_x = closed.clone();
        let prevent_x = prevent_close.clone();
        let claimed_x = close_claimed.clone();
        form.window().on_close_requested(move || {
            crate::dialog_shell::guard_dialog_action_close(|| {
                if claimed_x.get() {
                    return slint::CloseRequestResponse::HideWindow;
                }
                if weak.upgrade().is_some() {
                    // `OnClosing`: `e.Cancel = PreventFormClose` keeps
                    // the window up for exactly one armed attempt.
                    if take_prevent_close(&prevent_x) {
                        return slint::CloseRequestResponse::KeepWindowShown;
                    }
                    claimed_x.set(true);
                    closed_x(DialogOutcome::Cancelled);
                }
                slint::CloseRequestResponse::HideWindow
            })
        });
    }
}

/// Batch-2 `BaseEditIfForm` chrome — `btnTest` runs the draft's
/// best-effort commit + `eval_condition` (the `test` closure captures
/// the command/host/hooks), `lblHelp` shows the IF help text.
fn attach_if_chrome<C>(
    form: &C,
    hooks: &Edit2DialogHooks,
    close_claimed: &Rc<Cell<bool>>,
    test: impl Fn(&C) -> Option<bool> + 'static,
) where
    C: Edit2IfChrome + FocusField + ComponentHandle + 'static,
{
    // Same shared close once-guard as [`attach_ok_cancel`]: a queued
    // Test/Help after Cancel/X (or a confirmed OK) must not commit
    // the draft again or surface a zombie error/help popup for a
    // dialog that is already gone. The aux callbacks only CHECK the
    // cell, never claim it — Test/Help leave the dialog live.
    let weak = form.as_weak();
    let hooks2 = hooks.clone();
    let claimed_test = close_claimed.clone();
    form.on_test_cb(move || {
        crate::dialog_shell::guard_dialog_action(|| {
            if claimed_test.get() {
                return;
            }
            let Some(f) = weak.upgrade() else {
                return;
            };
            // `btnTest_Click` wraps `EvaluateCondition()` in try/catch — any
            // throw (invalid regex, `GetFiles("")`, bad image) shows "Error.
            // Could not test the IF command." A panic here would otherwise
            // unwind through the Slint callback and kill the app.
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| test(&f)));
            // Re-check before the popup: a close claimed while the
            // test ran must not be followed by its error popup.
            if claimed_test.get() {
                return;
            }
            dialogs_edit2::notify_if_test(&hooks2, result.unwrap_or(None));
        })
    });
    let weak = form.as_weak();
    let notify = hooks.notify.clone();
    let claimed_help = close_claimed.clone();
    form.on_help_cb(move || {
        crate::dialog_shell::guard_dialog_action(|| {
            if claimed_help.get() {
                return;
            }
            if weak.upgrade().is_some() {
                if let Some(n) = &notify {
                    n(NotifyRequest::titled(
                        dialogs_edit3::IF_HELP_MESSAGE,
                        "IF statements tip",
                    ));
                }
            }
        })
    });
}

/// Open the edit dialog for `DialogKind` at `index`. Every kind is
/// dispatched; an unknown/missing command reports through the same
/// `Cancelled` path the openers use for non-editable commands.
fn open_edit_dialog(ctx: &ShellCtx, index: usize, kind: DialogKind, dialog_id: u64) {
    // `OpenSelectedItemForEditing` wraps the edit form in
    // `UnregisterHotKeys()`/`RegisterHotKeys()` — insert dialogs
    // (`AddNewCommandToList`) never suspend them.
    if ctx.state.borrow().pending_dialog_is_edit() {
        suspend_main_hotkeys(ctx);
    }
    // Mark the pending dialog as presented — until the shell reaches
    // this point a panic leaves `pending_dialog` stale (the
    // `pending_dialog_blocks` self-heal in `AppState` covers it).
    ctx.state
        .borrow_mut()
        .note_pending_dialog_presented(dialog_id);
    // `ShowDialog(owner)` owner-disable for the edit dialog's whole
    // lifetime — paired with the release in `finish_edit`/
    // `finish_edit3` (every opener outcome, incl. the no-command and
    // opener-error paths below, funnels through one of those).
    owner_disable_acquire(ctx);
    let Some(cmd) = command_at(ctx, index) else {
        // Opener can't run — consume the pending state through the
        // Cancel path or every later edit/insert stays refused.
        finish_edit(ctx, dialog_id, DialogOutcome::Cancelled);
        ctx.refresh.set(true);
        return;
    };
    let host = ctx.recorder.host().clone();
    let hooks1 = edit1_hooks(ctx);
    let hooks2 = edit2_hooks(ctx, &host);
    let closed = closed_cb(ctx, dialog_id);
    let notify = hooks2.notify.clone();

    // Batch-3 on_closed carries the replacement command.
    macro_rules! edit3 {
        ($open:expr) => {{
            let ctx2 = ctx.clone();
            let result = $open(move |outcome, replacement| {
                finish_edit3(&ctx2, dialog_id, index, outcome, replacement);
            });
            if let Err(e) = result {
                finish_edit(ctx, dialog_id, DialogOutcome::Cancelled);
                report_dialog_failure("open edit dialog", &e);
            }
        }};
    }

    // Batch-1/4 on_closed is outcome-only.
    macro_rules! edit14 {
        ($open:expr) => {{
            let ctx2 = ctx.clone();
            let result = $open(move |outcome| finish_edit(&ctx2, dialog_id, outcome));
            if let Err(e) = result {
                finish_edit(ctx, dialog_id, DialogOutcome::Cancelled);
                report_dialog_failure("open edit dialog", &e);
            }
        }};
    }

    // Batch-2: opener returns the form; chrome is wired here.
    macro_rules! edit2 {
        ($open:expr, $commit:expr) => {{
            match $open {
                Ok(Some(form)) => {
                    let cmd2 = cmd.clone();
                    let commit = $commit;
                    attach_ok_cancel(
                        &form,
                        notify.clone(),
                        Some(dirty_mark(ctx)),
                        hooks2.prevent_form_close.clone(),
                        Rc::new(Cell::new(false)),
                        &closed,
                        move |f| commit(f, &cmd2),
                    );
                }
                Ok(None) => finish_edit(ctx, dialog_id, DialogOutcome::Cancelled),
                Err(e) => {
                    finish_edit(ctx, dialog_id, DialogOutcome::Cancelled);
                    report_dialog_failure("open edit dialog", &e);
                }
            }
        }};
    }

    match kind {
        // ---------------- batch 1 (dialogs_edit1) ----------------
        DialogKind::EditMouse => edit14!(|cb| {
            dialogs_edit1::open_edit_mouse(cmd.clone(), host.clone(), hooks1.clone(), cb)
        }),
        DialogKind::EditKeyboard => {
            edit14!(|cb| { dialogs_edit1::open_edit_keyboard(cmd.clone(), hooks1.clone(), cb) })
        }
        DialogKind::EditDelay => {
            edit14!(|cb| { dialogs_edit1::open_edit_delay(cmd.clone(), hooks1.clone(), cb) })
        }
        DialogKind::EditWaitForWindow => edit14!(|cb| {
            dialogs_edit1::open_edit_wait_for_window(cmd.clone(), host.clone(), hooks1.clone(), cb)
        }),
        DialogKind::EditWaitForUser => edit14!(|cb| {
            let (abort_vk, abort_mods) = {
                let state = ctx.state.borrow();
                let settings = state.settings();
                (settings.abort_play_key, settings.abort_play_key_mod)
            };
            dialogs_edit1::open_edit_wait_for_user(
                cmd.clone(),
                abort_vk,
                abort_mods,
                hooks1.clone(),
                cb,
            )
        }),
        DialogKind::EditWaitProcess => edit14!(|cb| {
            dialogs_edit1::open_edit_wait_process(cmd.clone(), host.clone(), hooks1.clone(), cb)
        }),

        // ---------------- batch 2 (dialogs_edit2) ----------------
        DialogKind::EditFileOpen => edit2!(
            dialogs_edit2::open_edit_file_open(&cmd, &host, hooks2.clone()),
            |f: &crate::EditFileOpenForm, c: &SharedCommand| {
                FileOpenDraft::from_form(f).commit(c)
            }
        ),
        DialogKind::EditCopyFile => edit2!(
            dialogs_edit2::open_edit_copy_file(&cmd, hooks2.clone()),
            |f: &crate::EditCopyFileForm, c: &SharedCommand| {
                CopyFileDraft::from_form(f).commit(c)
            }
        ),
        DialogKind::EditDelFile => edit2!(
            dialogs_edit2::open_edit_del_file(&cmd, hooks2.clone()),
            |f: &crate::EditDelFileForm, c: &SharedCommand| {
                DelFileDraft::from_form(f).commit(c)
            }
        ),
        DialogKind::EditIfFileExists => {
            match dialogs_edit2::open_edit_if_file_exists(&cmd, hooks2.clone()) {
                Ok(Some(form)) => {
                    let cmd2 = cmd.clone();
                    let host2 = host.clone();
                    let hooks3 = hooks2.clone();
                    let close_claimed = Rc::new(Cell::new(false));
                    attach_ok_cancel(
                        &form,
                        notify.clone(),
                        Some(dirty_mark(ctx)),
                        hooks2.prevent_form_close.clone(),
                        close_claimed.clone(),
                        &closed,
                        move |f| IfFileExistsDraft::from_form(f).commit(&cmd2),
                    );
                    let cmd3 = cmd.clone();
                    let hooks4 = hooks2.clone();
                    attach_if_chrome(&form, &hooks4, &close_claimed, move |f| {
                        IfFileExistsDraft::from_form(f).test(&cmd3, &*host2, &hooks3, f)
                    });
                }
                Ok(None) => finish_edit(ctx, dialog_id, DialogOutcome::Cancelled),
                Err(e) => {
                    finish_edit(ctx, dialog_id, DialogOutcome::Cancelled);
                    report_dialog_failure("open edit dialog", &e);
                }
            }
        }
        DialogKind::EditCloseWindow => edit2!(
            dialogs_edit2::open_edit_close_window(&cmd, &host, hooks2.clone()),
            |f: &crate::EditCloseWindowForm, c: &SharedCommand| {
                WindowTitleDraft::from_close_window_form(f).commit(c)
            }
        ),
        DialogKind::EditSwitchToWindow => edit2!(
            dialogs_edit2::open_edit_switch_to_window(&cmd, &host, hooks2.clone()),
            |f: &crate::EditSwitchToWindowForm, c: &SharedCommand| {
                WindowTitleDraft::from_switch_to_window_form(f).commit(c)
            }
        ),
        DialogKind::EditMoveWnd => edit2!(
            dialogs_edit2::open_edit_move_wnd(&cmd, &host, hooks2.clone()),
            |f: &crate::EditMoveWndForm, c: &SharedCommand| {
                MoveWndDraft::from_form(f).commit(c)
            }
        ),
        DialogKind::EditIfWindowExists => {
            match dialogs_edit2::open_edit_if_window_exists(&cmd, &host, hooks2.clone()) {
                Ok(Some(form)) => {
                    let cmd2 = cmd.clone();
                    let close_claimed = Rc::new(Cell::new(false));
                    attach_ok_cancel(
                        &form,
                        notify.clone(),
                        Some(dirty_mark(ctx)),
                        hooks2.prevent_form_close.clone(),
                        close_claimed.clone(),
                        &closed,
                        move |f| WindowTitleDraft::from_if_window_exists_form(f).commit(&cmd2),
                    );
                    let cmd3 = cmd.clone();
                    let host2 = host.clone();
                    let hooks3 = hooks2.clone();
                    let hooks4 = hooks2.clone();
                    attach_if_chrome(&form, &hooks4, &close_claimed, move |f| {
                        WindowTitleDraft::from_if_window_exists_form(f)
                            .test_if_window_exists(&cmd3, &*host2, &hooks3, f)
                    });
                }
                Ok(None) => finish_edit(ctx, dialog_id, DialogOutcome::Cancelled),
                Err(e) => {
                    finish_edit(ctx, dialog_id, DialogOutcome::Cancelled);
                    report_dialog_failure("open edit dialog", &e);
                }
            }
        }
        DialogKind::EditIfWndInFocus => {
            match dialogs_edit2::open_edit_if_wnd_in_focus(&cmd, &host, hooks2.clone()) {
                Ok(Some(form)) => {
                    let cmd2 = cmd.clone();
                    let close_claimed = Rc::new(Cell::new(false));
                    attach_ok_cancel(
                        &form,
                        notify.clone(),
                        Some(dirty_mark(ctx)),
                        hooks2.prevent_form_close.clone(),
                        close_claimed.clone(),
                        &closed,
                        move |f| WindowTitleDraft::from_if_wnd_in_focus_form(f).commit(&cmd2),
                    );
                    let cmd3 = cmd.clone();
                    let host2 = host.clone();
                    let hooks3 = hooks2.clone();
                    let hooks4 = hooks2.clone();
                    attach_if_chrome(&form, &hooks4, &close_claimed, move |f| {
                        WindowTitleDraft::from_if_wnd_in_focus_form(f)
                            .test_if_wnd_in_focus(&cmd3, &*host2, &hooks3, f)
                    });
                }
                Ok(None) => finish_edit(ctx, dialog_id, DialogOutcome::Cancelled),
                Err(e) => {
                    finish_edit(ctx, dialog_id, DialogOutcome::Cancelled);
                    report_dialog_failure("open edit dialog", &e);
                }
            }
        }
        DialogKind::EditIfProcess => {
            match dialogs_edit2::open_edit_if_process(&cmd, &host, hooks2.clone()) {
                Ok(Some(form)) => {
                    let cmd2 = cmd.clone();
                    let close_claimed = Rc::new(Cell::new(false));
                    attach_ok_cancel(
                        &form,
                        notify.clone(),
                        Some(dirty_mark(ctx)),
                        hooks2.prevent_form_close.clone(),
                        close_claimed.clone(),
                        &closed,
                        move |f| IfProcessDraft::from_form(f).commit(&cmd2),
                    );
                    let cmd3 = cmd.clone();
                    let host2 = host.clone();
                    let hooks3 = hooks2.clone();
                    let hooks4 = hooks2.clone();
                    attach_if_chrome(&form, &hooks4, &close_claimed, move |f| {
                        IfProcessDraft::from_form(f).test(&cmd3, &*host2, &hooks3, f)
                    });
                }
                Ok(None) => finish_edit(ctx, dialog_id, DialogOutcome::Cancelled),
                Err(e) => {
                    finish_edit(ctx, dialog_id, DialogOutcome::Cancelled);
                    report_dialog_failure("open edit dialog", &e);
                }
            }
        }
        DialogKind::EditSetClip => edit2!(
            dialogs_edit2::open_edit_set_clip(&cmd, hooks2.clone()),
            |f: &crate::EditSetClipForm, c: &SharedCommand| {
                SetClipDraft::from_form(f).commit(c)
            }
        ),
        DialogKind::EditIncrClip => edit2!(
            dialogs_edit2::open_edit_incr_clip(&cmd, hooks2.clone()),
            |f: &crate::EditIncrClipForm, c: &SharedCommand| {
                IncrClipDraft::from_form(f).commit(c)
            }
        ),
        DialogKind::EditTypeText => edit2!(
            dialogs_edit2::open_edit_type_text(&cmd, hooks2.clone()),
            |f: &crate::EditTypeTextForm, c: &SharedCommand| {
                TypeTextDraft::from_form(f).commit(c)
            }
        ),
        DialogKind::EditTypeDate => edit2!(
            dialogs_edit2::open_edit_type_date(&cmd, hooks2.clone()),
            |f: &crate::EditTypeDateForm, c: &SharedCommand| {
                TypeDateDraft::from_form(f).commit(c)
            }
        ),
        DialogKind::EditTypeEnvir => edit2!(
            dialogs_edit2::open_edit_type_envir(&cmd, hooks2.clone()),
            |f: &crate::EditTypeEnvirForm, c: &SharedCommand| {
                TypeEnvirDraft::from_form(f).commit(c)
            }
        ),

        // ---------------- batch 3 (dialogs_edit3) ----------------
        DialogKind::EditFindPixel => edit3!(|cb| {
            dialogs_edit3::open_edit_find_pixel(cmd.clone(), host.clone(), hooks1.clone(), cb)
        }),
        DialogKind::EditIfPixelFound => edit3!(|cb| {
            dialogs_edit3::open_edit_if_pixel_found(cmd.clone(), host.clone(), hooks1.clone(), cb)
        }),
        DialogKind::EditIfPixel => edit3!(|cb| {
            dialogs_edit3::open_edit_if_pixel(cmd.clone(), host.clone(), hooks1.clone(), cb)
        }),
        DialogKind::EditFindImage => edit3!(|cb| {
            dialogs_edit3::open_edit_find_image(cmd.clone(), host.clone(), hooks1.clone(), cb)
        }),
        DialogKind::EditIfImage => edit3!(|cb| {
            dialogs_edit3::open_edit_if_image(cmd.clone(), host.clone(), hooks1.clone(), cb)
        }),

        // ---------------- batch 4 (dialogs_edit4) ----------------
        DialogKind::EditComment => {
            edit14!(|cb| { dialogs_edit4::open_edit_comment(cmd.clone(), hooks1.clone(), cb) })
        }
        DialogKind::EditCSharp => {
            edit14!(|cb| { dialogs_edit4::open_edit_csharp(cmd.clone(), hooks1.clone(), cb) })
        }
        DialogKind::EditGoto => {
            let label_values = {
                let state = ctx.state.borrow();
                dialogs_edit4::label_values_for_dialog(state.collection())
            };
            edit14!(|cb| {
                dialogs_edit4::open_edit_goto(cmd.clone(), label_values.clone(), hooks1.clone(), cb)
            })
        }
        DialogKind::EditIfClip => edit14!(|cb| {
            dialogs_edit4::open_edit_if_clip(cmd.clone(), host.clone(), hooks1.clone(), cb)
        }),
        DialogKind::EditIfCurIter => {
            edit14!(|cb| { dialogs_edit4::open_edit_if_cur_iter(cmd.clone(), hooks1.clone(), cb) })
        }
        DialogKind::EditIfMessage => {
            let playback = ctx.playback.clone();
            edit14!(|cb| {
                dialogs_edit4::open_edit_if_message(
                    cmd.clone(),
                    playback.clone(),
                    hooks1.clone(),
                    cb,
                )
            })
        }
        DialogKind::EditLabel => {
            edit14!(|cb| { dialogs_edit4::open_edit_label(cmd.clone(), hooks1.clone(), cb) })
        }
        DialogKind::EditMessageBox => {
            edit14!(|cb| { dialogs_edit4::open_edit_message_box(cmd.clone(), hooks1.clone(), cb) })
        }
        DialogKind::EditPlayMacro => {
            let browse: Rc<dyn Fn(&str, &str, &str) -> Option<String>> =
                Rc::new(pick_play_macro_file);
            edit14!(|cb| {
                dialogs_edit4::open_edit_play_macro(
                    cmd.clone(),
                    Some(browse.clone()),
                    hooks1.clone(),
                    cb,
                )
            })
        }
        DialogKind::EditRas => {
            // `EditRasForm_Load` -> `RASHelper.GetRASConnectionsFromFile`:
            // enumerates `rasphone.pbk` INI sections at the common-appdata
            // and per-user appdata locations (non-Windows uses documented
            // config-root approximations; missing file -> empty list).
            let ras_values = dialogs_edit4::ras_phonebook_connections();
            edit14!(|cb| {
                dialogs_edit4::open_edit_ras(cmd.clone(), ras_values.clone(), hooks1.clone(), cb)
            })
        }
        DialogKind::EditRepeat => {
            edit14!(|cb| { dialogs_edit4::open_edit_repeat(cmd.clone(), hooks1.clone(), cb) })
        }
        DialogKind::EditShutdown => {
            edit14!(|cb| { dialogs_edit4::open_edit_shutdown(cmd.clone(), hooks1.clone(), cb) })
        }
        DialogKind::EditURL => edit14!(|cb| {
            dialogs_edit4::open_edit_url(cmd.clone(), host.clone(), hooks1.clone(), cb)
        }),
    }
}

// ===========================================================================
// Misc dialogs
// ===========================================================================

/// `SettingsForm` — load, OK commits + persists a candidate copy
/// (hotkey conflicts / save failures keep the dialog open with the
/// specified message and leave the live settings untouched), then the
/// persisted settings replace the live copy and push into the recorder.
fn open_settings_dialog(ctx: &ShellCtx) {
    // `settingsToolStripMenuItem_Click` wraps `SettingsForm.ShowDialog`
    // in `UnregisterHotKeys()`/`RegisterHotKeys()` too.
    suspend_main_hotkeys(ctx);
    let form = match SettingsForm::new() {
        Ok(f) => f,
        Err(e) => {
            resume_main_hotkeys(ctx);
            report_dialog_failure("create settings dialog", &e);
            return;
        }
    };
    crate::bind_chrome_dark!(form);
    dialogs_misc::load_settings_form(&form, ctx.state.borrow().settings());
    // Once-guard: a queued second OK/Cancel after the close must
    // not re-persist settings or double-decrement the modal count
    // into a concurrently-open dialog's slot. Claimed only when
    // the dialog actually closes (conflict/persist errors stay up).
    let close_claimed = Rc::new(Cell::new(false));

    {
        let weak = form.as_weak();
        form.on_smart_rec_info(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if let Some(f) = weak.upgrade() {
                    let _ = f;
                    notify_user_titled(dialogs_misc::SMART_REC_INFO_TEXT, "Info");
                }
            })
        });
    }
    {
        let weak = form.as_weak();
        let ctx2 = ctx.clone();
        let claimed_ok = close_claimed.clone();
        form.on_ok(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if claimed_ok.get() {
                    return;
                }
                let Some(f) = weak.upgrade() else {
                    return;
                };
                // `hide`/`sync_settings`/`save_settings` can panic —
                // `resume_main_hotkeys` must still run or the suspend
                // flag latches and mains stay dead forever. The
                // conflict arm keeps the dialog open → still suspended.
                let committed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    // Commit into a candidate copy and persist THAT:
                    // applying to the live settings first meant a
                    // failed save followed by Cancel still kept (and
                    // later persisted) the unconfirmed edits, hotkeys
                    // included. Only a persisted candidate replaces
                    // the live settings + recorder copy.
                    let draft = dialogs_misc::settings_draft_from_form(&f);
                    let mut candidate = ctx2.state.borrow().settings().clone();
                    // Moving Record / Step-by-step onto an enabled
                    // launcher entry's chord creates the conflict
                    // the launcher's edit/enable paths refuse from
                    // the other direction — reject it here too,
                    // against the entries as currently persisted,
                    // before anything is applied or saved.
                    let launcher_entries = crate::launcher::LauncherStore::load()
                        .entries
                        .iter()
                        .map(|e| (e.vk, e.modifier, e.enabled))
                        .collect::<Vec<_>>();
                    let result = draft
                        .validate_launcher_entry_conflicts(&candidate, launcher_entries)
                        .map_err(dialogs_misc::SettingsCommitError::Conflict)
                        .and_then(|()| {
                            draft.commit_and_persist(&mut candidate, |s| eng::save_settings(s))
                        });
                    match result {
                        Ok(()) => {
                            *ctx2.state.borrow_mut().settings_mut() = candidate;
                            sync_settings(&ctx2);
                            let _ = f.hide();
                            true
                        }
                        Err(dialogs_misc::SettingsCommitError::Persist(e)) => {
                            // U6: do not close as if saved —
                            // keep the dialog open (hotkeys
                            // stay suspended, like the
                            // conflict arm) so OK can retry.
                            notify_user_titled(
                                &format!(
                                    "Could not save settings: {}\n\n\
                                     Fix the problem and press OK to try again.",
                                    bounded_error_line(&e)
                                ),
                                "Error",
                            );
                            false
                        }
                        Err(dialogs_misc::SettingsCommitError::Conflict(conflict)) => {
                            // C# shows conflict.message and keeps the dialog open.
                            notify_user_titled(conflict.message, "Error");
                            // The bad field may sit on a tab that is
                            // not showing: land on it once the
                            // message is dismissed.
                            dialogs_misc::reveal_settings_error(&f, &conflict);
                            false
                        }
                    }
                }));
                match committed {
                    Ok(true) => {
                        claimed_ok.set(true);
                        modal_dialog_close(&ctx2);
                        resume_main_hotkeys(&ctx2);
                        ctx2.refresh.set(true);
                    }
                    Ok(false) => {}
                    Err(payload) => {
                        claimed_ok.set(true);
                        modal_dialog_close(&ctx2);
                        resume_main_hotkeys(&ctx2);
                        std::panic::resume_unwind(payload);
                    }
                }
            })
        });
    }
    {
        let weak = form.as_weak();
        let ctx3 = ctx.clone();
        let claimed_cancel = close_claimed.clone();
        form.on_cancel(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if !claim_once(&claimed_cancel) {
                    return;
                }
                if let Some(f) = weak.upgrade() {
                    // Close modal + resume BEFORE hide: a `hide` panic
                    // must not latch `hotkeys_suspended`/the modal count.
                    modal_dialog_close(&ctx3);
                    resume_main_hotkeys(&ctx3);
                    let _ = f.hide();
                }
            })
        });
    }
    {
        // `SettingsForm_FormClosing` cancels the close whenever
        // `DialogResult == None` — the title-bar X and Alt+F4 are dead;
        // only OK/Cancel (which set DialogResult) can dismiss the form.
        form.window().on_close_requested(move || {
            crate::dialog_shell::guard_dialog_action_close(|| {
                slint::CloseRequestResponse::KeepWindowShown
            })
        });
    }
    if let Err(e) = show_placed(&form, false, DialogChromePick::Taskbar) {
        resume_main_hotkeys(ctx);
        report_dialog_failure("show settings dialog", &e);
    } else {
        // `ActiveControl` = btnOK. `modal_dialog_open` runs LAST —
        // nothing after it in this opener can panic and leak the count.
        form.invoke_focus_primary();
        modal_dialog_open(ctx);
    }
}

/// `tools.schedule` — moved here from `main.rs` so all misc dispatch
/// lives in one place. Port of `shedulerToolStripMenuItem_Click` ->
/// `ScheduleForm.ShowDialog` -> `SchedulerDialog` OK.
fn open_schedule_dialog(ctx: &ShellCtx) {
    // The path is carried verbatim (`PathBuf`) through the
    // dialog: a non-UTF-8 macro name schedules like any other
    // (the store's tagged unit array, the cron block's byte
    // encoding), and a backend that cannot represent it
    // reports `UnrepresentablePath` at register time with the
    // entry saved — the form's string field is display only.
    let file_path: Option<PathBuf> = ctx.state.borrow().file_path().map(Path::to_path_buf);
    // `shedulerToolStripMenuItem_Click`: non-admin relaunches elevated as
    // `" <file>" /sched` and exits (`Environment.Exit(0)`) — the elevated
    // instance then opens the scheduler itself. Windows-only in C#.
    #[cfg(windows)]
    if !ctx.state.borrow().is_admin {
        if let Some(f) = &file_path {
            restart_elevated(ctx, Some(f), true);
        }
        return;
    }
    let form = match crate::ScheduleForm::new() {
        Ok(f) => f,
        Err(e) => {
            report_dialog_failure("create schedule dialog", &e);
            return;
        }
    };
    crate::bind_chrome_dark!(form);
    // Reopening the scheduler for an already-scheduled macro
    // edits that schedule: prefill from the stored entry so an
    // unchanged OK rewrites the same schedule instead of silently
    // resetting frequency/time/interval to the fresh defaults.
    // No stored entry (or no config dir): `DateTimePicker.Value`
    // defaults to now and the radio defaults to One time —
    // without this the picker's 2024-01-01 defaults make every OK
    // click schedule a stale date.
    let spec = file_path
        .as_deref()
        .and_then(|path| {
            let mut store = app::scheduler::ScheduledMacros::platform_default()?;
            store.load();
            // One bounded identity batch for every stored
            // spelling that can still win (unknown stays
            // not-the-same), not a pairwise probe per entry.
            app::scheduler::matching_scheduled_entry(&store.all, path)
                .map(dialogs_misc::ScheduleSpec::from_entry)
        })
        .unwrap_or_else(dialogs_misc::ScheduleSpec::new);
    let draft = dialogs_misc::ScheduleDraft::from_spec(
        &spec,
        &file_path
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default(),
    );
    dialogs_misc::apply_schedule_draft_to_form(&draft, &form);
    // Once-guard (see Settings): a queued second OK must not
    // create the scheduled task twice; claimed only on close.
    let close_claimed = Rc::new(Cell::new(false));

    {
        let weak = form.as_weak();
        let ctx2 = ctx.clone();
        let claimed_ok = close_claimed.clone();
        // Verbatim seeded path for OK — never the form's
        // display string, which lossy-renders a non-UTF-8 name.
        let macro_file_path = file_path.clone().unwrap_or_default();
        form.on_ok(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if claimed_ok.get() {
                    return;
                }
                let Some(form) = weak.upgrade() else { return };
                let draft = dialogs_misc::schedule_draft_from_form(&form);
                // C#'s DateTimePicker can't emit an invalid date so OK never
                // fails; our text field can — keep the dialog open on error.
                match draft.to_spec() {
                    Ok(spec) => {
                        // `create_scheduled_task` can panic (store I/O,
                        // rfd error prompt) — the sheet closes regardless,
                        // so run it under `catch_unwind` and release the
                        // modal count + hide BEFORE re-raising, or
                        // `modal_dialogs_open` latches and every later
                        // action/quit is refused.
                        let created =
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                create_scheduled_task(&spec, &macro_file_path)
                            }));
                        // `false` = the user declined replacing a
                        // same-basename macro's schedule, or the
                        // final validation gate rejected the spec;
                        // keep the dialog open so they can Cancel
                        // or adjust instead of losing the form.
                        if matches!(created, Ok(false)) {
                            return;
                        }
                        claimed_ok.set(true);
                        // Modal close BEFORE hide (`ShowDialog` owner
                        // re-enabled when the form closes).
                        modal_dialog_close(&ctx2);
                        let _ = form.hide();
                        if let Err(payload) = created {
                            std::panic::resume_unwind(payload);
                        }
                    }
                    Err(e) => {
                        openrecorder_engine::err_line!(
                            "openrecorder: cannot schedule macro: {}",
                            bounded_display_line(&format!("{e:?}"))
                        );
                        // C#'s DateTimePicker can't emit an invalid date; our
                        // text field can — surface the failure instead of
                        // silently swallowing it (dialog stays open).
                        let detail = dialogs_misc::schedule_error_detail(e);
                        message_dialog()
                            .set_title("Schedule")
                            .set_description(&detail)
                            .set_level(rfd::MessageLevel::Warning)
                            .show();
                    }
                }
            })
        });
    }
    {
        let weak = form.as_weak();
        let ctx3 = ctx.clone();
        let claimed_cancel = close_claimed.clone();
        form.on_cancel(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if !claim_once(&claimed_cancel) {
                    return;
                }
                if let Some(form) = weak.upgrade() {
                    modal_dialog_close(&ctx3);
                    let _ = form.hide();
                }
            })
        });
    }
    {
        // Native caption close (traffic lights / Alt+F4) bypasses the
        // drawn-X `cancel` callback — route it through the same close
        // so the modal count can't leak.
        let ctx4 = ctx.clone();
        let claimed_x = close_claimed.clone();
        form.window().on_close_requested(move || {
            crate::dialog_shell::guard_dialog_action_close(|| {
                if claim_once(&claimed_x) {
                    modal_dialog_close(&ctx4);
                }
                slint::CloseRequestResponse::HideWindow
            })
        });
    }
    {
        // The picker's `commit-edit` carries the raw buffer here; a
        // good parse writes the five value properties (the picker's
        // own sync then restores the canonical text). A bad parse
        // leaves the buffer exactly as typed: restoring the old
        // canonical text would make a following OK click silently
        // schedule the old date (mouse-down on OK moves focus here
        // first, so this commit runs before the click), instead of
        // failing validation and keeping the dialog open like the
        // Enter path. See `dialogs_misc::first_run_commit_value`.
        let weak = form.as_weak();
        form.on_first_run_commit(move |text| {
            crate::dialog_shell::guard_dialog_action(|| {
                let Some(form) = weak.upgrade() else { return };
                if let Some(dt) = dialogs_misc::first_run_commit_value(&text) {
                    form.set_first_run_year(dt.year);
                    form.set_first_run_month(dt.month as i32);
                    form.set_first_run_day(dt.day as i32);
                    form.set_first_run_hour(dt.hour as i32);
                    form.set_first_run_minute(dt.minute as i32);
                }
            })
        });
    }
    {
        form.on_open_task_scheduler(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                // `Process.Start("control.exe", "schedtasks")` /
                // cross-platform design `open -a 'System Settings'` on macOS.
                // `linkLabel1_LinkClicked` only runs
                // `Process.Start("control.exe", "schedtasks")` — it does NOT
                // set DialogResult, so the form stays open. A failed
                // spawn (or no equivalent on this platform) used to
                // be discarded / only `eprintln!`d, so the click
                // silently did nothing; report it over the still-open
                // schedule dialog instead.
                #[cfg(windows)]
                let launched = std::process::Command::new("control.exe")
                    .arg("schedtasks")
                    .spawn()
                    .map(|_| ())
                    .map_err(|e| {
                        format!(
                            "Could not open the task scheduler: {}",
                            bounded_error_line(&e)
                        )
                    });
                #[cfg(target_os = "macos")]
                let launched = std::process::Command::new("open")
                    .arg("x-apple.systempreferences:com.apple.loginitems")
                    .spawn()
                    .map(|_| ())
                    .map_err(|e| {
                        format!(
                            "Could not open the task scheduler: {}",
                            bounded_error_line(&e)
                        )
                    });
                #[cfg(not(any(windows, target_os = "macos")))]
                let launched: Result<(), String> =
                    Err("There is no task scheduler to open on this platform.".into());
                if let Err(msg) = launched {
                    message_dialog()
                        .set_title("Error")
                        .set_description(msg)
                        .set_level(rfd::MessageLevel::Warning)
                        .show();
                }
            })
        });
    }

    if let Err(e) = show_placed(&form, false, DialogChromePick::Taskbar) {
        report_dialog_failure("show schedule dialog", &e);
    } else {
        // `ActiveControl` = btnOK. `modal_dialog_open` runs LAST so a
        // panic in the opener can't leak the count.
        form.invoke_focus_primary();
        modal_dialog_open(ctx);
    }
}

/// `tools.bind-hotkeys` — `ShowHotkeyBind`: when the sibling
/// `openrecorder-launcher` binary exists next to the current exe, spawn
/// it with `nominimize` and exit once it is actually up; otherwise
/// fall back to the display-only `HotkeyBindDialog`. Spawn success
/// alone is not enough: a launcher that dies instantly (missing
/// library, corrupt install) previously still took the recorder down
/// with it, so the exit waits for the handoff verdict
/// ([`UiRequest::HandoffFinished`]) — still running after the grace
/// window, or exited 0 by forwarding to an already-running launcher.
fn launch_hotkey_launcher(ctx: &ShellCtx) {
    let exe_name = format!("openrecorder-launcher{}", std::env::consts::EXE_SUFFIX);
    let launcher = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join(&exe_name)));
    if let Some(path) = launcher {
        if path.is_file() {
            match spawn_handoff(
                ctx,
                std::process::Command::new(&path).arg("nominimize"),
                "hotkey launcher",
                false,
                Some(std::time::Duration::from_millis(1500)),
            ) {
                // Verdict arrives via `HandoffFinished`; a second
                // click while it is pending is a no-op.
                HandoffSpawn::Started | HandoffSpawn::AlreadyInFlight => return,
                HandoffSpawn::Failed => {}
            }
        }
    }
    open_hotkey_bind_dialog(ctx);
}

/// Why the compile dialog must refuse `output`, or `None` to proceed.
/// Runs as the picker's `validate` step, before the overwrite
/// confirm, so a certainly-doomed pick is refused without first
/// asking the user to confirm replacing the existing file (and
/// showing the trial reminder) for a compile that then fails in
/// `compile_commands` — the same pre-prompt guards the compile CLI
/// runs before its overwrite question.
///
/// The pick naming the open macro's own source file is the
/// destructive case: the compile CLI and `app::compile_macro`
/// already refuse input == output, but the UI compiles the live
/// document via `app::compile_commands`, which never sees the
/// source path, so without this check typing the open macro's
/// `foo.mcr` name in the save picker (a typed extension overrides
/// the `*.exe` filter) overwrote the source `.mcr` on disk with
/// exe bytes. `ensure_output_differs` also folds `./`/`..`
/// spellings and symlinked parents. An unsaved document (`None`)
/// has no source file to protect. The remaining guards — the
/// runner template itself, an application binary, a name Windows
/// would mangle, a non-regular or hard-linked output, a missing
/// output directory — mirror the CLI's; `compile_commands`
/// re-checks every one before writing and again before the
/// rename regardless, so a pick swapped after validation is
/// still refused there.
fn compile_output_rejection(output: &Path, source: Option<&Path>, runner: &Path) -> Option<String> {
    // The app guards return `anyhow::Result`, which this crate
    // does not name directly; the generic helper only needs the
    // error's alternate-Debug chain rendering.
    fn reject<E: std::fmt::Debug + std::fmt::Display>(result: Result<(), E>) -> Option<String> {
        result
            .err()
            .map(|e| bounded_display_line(&format!("{e:#}")))
    }
    if let Some(source) = source {
        if let Some(msg) = reject(app::ensure_output_differs(source, output)) {
            return Some(msg);
        }
    }
    if app::paths_same(output, runner) {
        return Some(format!(
            "output path is the runner template: {}",
            bounded_display_line(&output.display().to_string())
        ));
    }
    reject(app::ensure_compile_output_not_app_binary(output))
        .or_else(|| reject(app::ensure_compile_output_name_not_mangled(output)))
        .or_else(|| reject(app::ensure_compile_output_replaceable_path(output)))
        .or_else(|| reject(app::ensure_compile_output_parent_exists(output)))
}

/// Pick the compile output together with the overwrite snapshot
/// the compile must honour. The snapshot is captured inside the
/// pick loop, immediately before the overwrite confirm runs on
/// the final (DefaultExt-appended, validated) path — the same
/// point the compile CLI captures before its prompt — and is
/// threaded through everything after the pick (the trial-cap
/// reminder dialog included) to
/// [`app::compile_commands_with_expectation`]. Capturing only at
/// compile entry, as plain [`app::compile_commands`] does, let a
/// file that appeared after a no-existing-output pick, or was
/// swapped in for the file the user confirmed replacing, while
/// the confirm/reminder dialogs were open be snapshotted as the
/// confirmed file and clobbered unasked; now either divergence
/// refuses the compile with the current file untouched, and the
/// user re-runs to confirm the file that is actually there.
///
/// Where the save picker confirms natively (macOS/Linux), the
/// final path is only known once the picker returns, so the
/// capture runs immediately on that return, before any further
/// dialog; the residual window is the native confirm-to-return
/// gap itself, which no caller-side snapshot can precede. A
/// "No" re-pick discards the earlier snapshot: the returned
/// expectation always describes the returned path.
fn pick_compile_output_path(
    pick: impl FnMut() -> Option<PathBuf>,
    validate: impl FnMut(&Path) -> OverwriteAnswer,
    confirm: impl FnMut(&Path, bool) -> OverwriteAnswer,
) -> Option<(PathBuf, app::CompileOutputExpectation)> {
    pick_save_path_capturing(
        pick,
        Some("exe"),
        validate,
        confirm,
        app::CompileOutputExpectation::capture,
    )
}

/// Everything the compile size check needs, resolved before the
/// save picker opens: the runner template path and its exact
/// validated bytes. The bytes are handed to the compile, so a
/// template swapped while the picker is open can neither change
/// what gets compiled nor invalidate the size check.
#[derive(Debug)]
struct CompilePreflight {
    runner: PathBuf,
    template: Vec<u8>,
}

/// Resolve the runner template and size-check the framed exe
/// before anything is asked or written. The size guard inside
/// the compile already ran before any write, so an oversize
/// compile never clobbered an existing output — but it ran
/// after the save picker and its overwrite confirm, so the user
/// picked a destination, possibly confirmed replacing it, and
/// only then learned the compile could not proceed. Resolving
/// the sizing inputs here (commands, settings and licence state
/// are snapshotted by the caller; the payload is serialized
/// exactly as the compile embeds it, trial truncation included,
/// against the exact template bytes) moves that failure ahead
/// of the question, like the compile CLI. A missing or invalid
/// runner template is likewise reported before the picker
/// instead of after it, as is an abort/pause pair on the same
/// chord — the live Settings can carry that pair (hand-edited
/// or older store), `compile_commands` rejects it because the
/// runner arms abort first and pause would silently never
/// fire, and the compile CLI likewise rejects it before its
/// overwrite prompt. `cap` is explicit so tests can pin the
/// boundary without hundreds of megabytes; production passes
/// [`app::MAX_COMPILED_EXE_BYTES`], and the compile re-checks
/// against the real cap before writing regardless.
fn compile_preflight(
    commands: &[SharedCommand],
    settings: &eng::CompiledExeSettings,
    licensed: bool,
    runner: Option<PathBuf>,
    cap: u64,
) -> Result<CompilePreflight, String> {
    let Some(runner) = runner else {
        return Err("Template file extp.etl is missing.".to_string());
    };
    // Same order as the compile CLI: runner resolved, then the
    // duplicate-chord rejection, then the template read — all
    // before anything is asked. `compile_commands` re-checks
    // before writing regardless.
    app::ensure_compile_hotkeys_distinct(settings)
        .map_err(|e| bounded_display_line(&format!("{e:#}")))?;
    let template =
        app::read_runner_template(&runner).map_err(|e| bounded_display_line(&format!("{e:#}")))?;
    // No output path exists yet — the picker has not run — so the
    // size error names the compiled macro itself rather than a
    // file the user never chose.
    app::ensure_compile_within_reader_cap(
        commands,
        Path::new("the compiled macro"),
        template.len(),
        settings,
        licensed,
        cap,
    )
    .map_err(|e| bounded_display_line(&format!("{e:#}")))?;
    Ok(CompilePreflight { runner, template })
}

/// Run the compile `preflight` before the save `pick`: a compile
/// that cannot proceed (missing/invalid runner template, abort
/// and pause on the same chord, framed
/// exe over the reader cap) is rejected without showing the save
/// picker or its overwrite confirm, while a cancelled pick stays
/// a silent `None` exactly as before. The pick receives the
/// preflight so its validate step can refuse a pick naming the
/// resolved runner template before the overwrite confirm.
fn preflight_then_pick<P, T>(
    preflight: impl FnOnce() -> Result<P, String>,
    pick: impl FnOnce(&P) -> Option<T>,
) -> Result<Option<(P, T)>, String> {
    let preflight = preflight()?;
    Ok(pick(&preflight).map(|picked| (preflight, picked)))
}

/// `file.compile-exe`: resolve and size-check the compile (see
/// [`compile_preflight`]), then the save picker (DefaultExt
/// `exe`, filter `"EXE files|*.exe"`), the trial-cap reminder
/// when unlicensed (>30 commands), then
/// `"Build successful"`/`"Build complete"`.
fn compile_to_exe(ctx: &ShellCtx) {
    // Snapshot everything sizing depends on before the picker:
    // the live commands and compile settings, and a fresh licence
    // load per invocation instead of the startup snapshot (same
    // fresh-load pattern as `About`/`Register`/`CheckUpdates`
    // below). The picker is modal, so the document cannot change
    // under it; sizing and embedding therefore see one snapshot.
    let (commands, compile_settings, source) = {
        let state = ctx.state.borrow();
        (
            state.collection().commands().to_vec(),
            eng::CompiledExeSettings::from(state.settings()),
            state.file_path().map(Path::to_path_buf),
        )
    };
    let licensed = crate::licensing::LicenseState::load().is_licensed();

    // The save dialog's default extension appends `exe` when the
    // typed name has none; the overwrite confirm runs on that final
    // path, a "No" re-shows the picker, Cancel returns silently.
    // Refusing to compile over the open macro's own source file (see
    // `compile_output_rejection`) is the picker's `validate` step, so
    // that certain rejection is reported — same Error surface as a
    // failed build, nothing written yet — without first asking the
    // user to confirm replacing the source file. The overwrite
    // snapshot is taken at the confirm (see
    // `pick_compile_output_path`), not at compile entry, so the
    // trial reminder below cannot widen the window in which an
    // appeared/swapped output would be clobbered unasked.
    let picked = preflight_then_pick(
        || {
            compile_preflight(
                &commands,
                &compile_settings,
                licensed,
                app::default_runner_template(),
                app::MAX_COMPILED_EXE_BYTES,
            )
        },
        |preflight| {
            pick_compile_output_path(
                || save_file_dialog(&[("EXE files", &["exe"])], None, None, "Save As"),
                |path| match compile_output_rejection(path, source.as_deref(), &preflight.runner) {
                    Some(msg) => {
                        message_dialog()
                            .set_title("Error")
                            .set_description(msg)
                            .set_level(rfd::MessageLevel::Error)
                            .show();
                        OverwriteAnswer::Abort
                    }
                    None => OverwriteAnswer::Proceed,
                },
                confirm_save_overwrite,
            )
        },
    );
    let (preflight, (output, expectation)) = match picked {
        Ok(Some(pair)) => pair,
        // Cancelled picker / aborted confirm: silent, as before.
        Ok(None) => return,
        Err(msg) => {
            message_dialog()
                .set_title("Error")
                .set_description(msg)
                .set_level(rfd::MessageLevel::Error)
                .show();
            return;
        }
    };

    // The reminder only shows for unlicensed builds over the cap.
    if !licensed && commands.len() > app::TRIAL_COMMAND_LIMIT {
        message_dialog()
            .set_title("Reminder")
            .set_description(app::TRIAL_LIMIT_MESSAGE)
            .show();
    }

    match app::compile_commands_with_expectation_and_template(
        &commands,
        &output,
        &preflight.runner,
        &compile_settings,
        licensed,
        &expectation,
        &preflight.template,
    ) {
        Ok(_) => {
            message_dialog()
                .set_title("Build complete")
                .set_description("Build successful")
                .show();
        }
        Err(e) => {
            message_dialog()
                .set_title("Error")
                .set_description(bounded_display_line(&format!("{e:#}")))
                .set_level(rfd::MessageLevel::Error)
                .show();
        }
    }
}

/// `tools.bind-hotkeys` — cross-platform design `HotkeyBindDialog` (display-only grid)
/// fed from the persisted launcher hotkey store.
fn open_hotkey_bind_dialog(ctx: &ShellCtx) {
    let entries: Vec<dialogs_misc::HotkeyBindEntry> = crate::launcher::LauncherStore::load()
        .entries
        .iter()
        .map(|e| dialogs_misc::HotkeyBindEntry {
            // Display-only grid: lossy spelling is fine here.
            file: e.path_display(),
            vk: e.vk,
            modifier: e.modifier,
        })
        .collect();
    let form = match HotkeyBindDialog::new() {
        Ok(f) => f,
        Err(e) => {
            report_dialog_failure("create hotkey-bind dialog", &e);
            return;
        }
    };
    crate::bind_chrome_dark!(form);
    dialogs_misc::apply_hotkey_bind_rows(&form, &entries);
    let close_claimed = Rc::new(Cell::new(false));
    {
        let weak = form.as_weak();
        let ctx2 = ctx.clone();
        let claimed = close_claimed.clone();
        form.on_closed(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if !claim_once(&claimed) {
                    return;
                }
                if let Some(f) = weak.upgrade() {
                    modal_dialog_close(&ctx2);
                    let _ = f.hide();
                }
            })
        });
    }
    {
        // Native caption close bypasses the drawn-X `closed` callback —
        // same close semantics (C# AcceptButton=Close just dismisses).
        let ctx3 = ctx.clone();
        let claimed = close_claimed.clone();
        form.window().on_close_requested(move || {
            crate::dialog_shell::guard_dialog_action_close(|| {
                if claim_once(&claimed) {
                    modal_dialog_close(&ctx3);
                }
                slint::CloseRequestResponse::HideWindow
            })
        });
    }
    // `FormBorderStyle.Sizable` + default boxes -> resizable chrome
    // with the full min/max/close caption set.
    {
        let weak = form.as_weak();
        form.on_minimize(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if let Some(f) = weak.upgrade() {
                    f.window().set_minimized(true);
                }
            })
        });
        let weak = form.as_weak();
        form.on_maximize_toggle(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if let Some(f) = weak.upgrade() {
                    let maximized =
                        crate::strips::toggle_window_maximize(f.window(), f.get_window_maximized());
                    f.set_window_maximized(maximized);
                }
            })
        });
    }
    if let Err(e) = form.show() {
        report_dialog_failure("show hotkey-bind dialog", &e);
        return;
    }
    center_dialog(&form);
    crate::strips::install_dialog_chrome(&form);
    apply_linux_x11_modality(&form);
    // Focus the bind grid on open so its list keys (arrows/page/
    // Home/End) work before the first click or Tab.
    form.invoke_focus_primary();
    // `HotkeyBindDialog.Show(owner)` is `ShowDialog` — the owner is
    // disabled while it's up. `modal_dialog_open` runs LAST.
    modal_dialog_open(ctx);
}

/// Refresh the startup licensed snapshot (`AppState::is_licensed` +
/// `license_title_suffix`, seeded once in `run_ui`) from a fresh
/// license read. Split out so the snapshot transition is unit-testable
/// without minting a real serial.
fn sync_licensed_snapshot(state: &mut AppState, is_licensed: bool, title_suffix: String) {
    state.is_licensed = is_licensed;
    state.license_title_suffix = title_suffix;
}

/// `Register()` result -> the specified side effects: `OK` shows the
/// thank-you box then `Application.Exit`; `Wrong` shows "This serial
/// number is invalid"; `Expired` shows nothing inside `Register` —
/// `show_expired_prompt` adds the `TrialForm.btnRegister_Click`
/// upgrade Yes/No (the UpdateFailForm path discards the result, so it
/// passes `false`). Returns `true` only when the `Ok` exit actually
/// initiated — a Cancel at the dirty prompt refuses it (U4), and the
/// still-visible TrialForm's modal count must then be restored by
/// the caller (see [`release_modal_for_exit`]).
fn apply_register_result(
    ctx: &ShellCtx,
    result: dialogs_misc::LicenseVerify,
    show_expired_prompt: bool,
) -> bool {
    use crate::licensing;
    match result {
        dialogs_misc::LicenseVerify::Ok => {
            // `register` already persisted the credentials before this
            // verdict, so the app IS licensed from here on — but the
            // exit below can be refused (dirty-prompt Cancel, a
            // pending dialog, a failed save) or panic, leaving the
            // app running. Sync the startup snapshot first or the
            // surviving session stays stale-unlicensed: Register menu
            // still visible and the title still "(UNLICENSED)" until
            // restart, even though fresh-load paths (About, compile
            // cap) already see the license. Harmless when the exit
            // succeeds — the process is going away anyway.
            let license = licensing::LicenseState::load();
            sync_licensed_snapshot(
                &mut ctx.state.borrow_mut(),
                license.is_licensed(),
                license.title_suffix(),
            );
            ctx.refresh.set(true);
            message_dialog()
                .set_description(licensing::REGISTER_THANKS_MESSAGE)
                .show();
            // `LicenseChecker.Register` calls `Application.Exit`,
            // which runs `MainForm_FormClosing` — dirty prompt +
            // geometry write-back — before the app quits.
            exit_app(ctx)
        }
        dialogs_misc::LicenseVerify::Invalid => {
            message_dialog()
                .set_description(licensing::REGISTER_INVALID_MESSAGE)
                .show();
            false
        }
        dialogs_misc::LicenseVerify::Expired
            if show_expired_prompt
                && confirm_yes_no_titled(
                    licensing::TRIAL_SERIAL_EXPIRED_MESSAGE,
                    licensing::TRIAL_SERIAL_EXPIRED_TITLE,
                ) =>
        {
            open_url_reported(&**ctx.recorder.host(), dialogs_misc::TRIAL_UPGRADE_URL);
            false
        }
        _ => false,
    }
}

/// `help.about` — `AboutForm` + `load_about_form` (real license text).
/// `new AboutForm().ShowDialog()` resolves its owner to the ACTIVE
/// window (MainForm), so the owner is disabled while it's up — modal
/// count but NO hotkey suspend (no `UnregisterHotKeys` in `ShowAbout`).
fn open_about_dialog(ctx: &ShellCtx) {
    let form = match AboutForm::new() {
        Ok(f) => f,
        Err(e) => {
            report_dialog_failure("create about dialog", &e);
            return;
        }
    };
    crate::bind_chrome_dark!(form);
    let license = crate::licensing::LicenseState::load();
    dialogs_misc::load_about_form(&form, license.registered_user());
    let close_claimed = Rc::new(Cell::new(false));
    {
        let weak = form.as_weak();
        let ctx2 = ctx.clone();
        let claimed = close_claimed.clone();
        form.on_ok(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if !claim_once(&claimed) {
                    return;
                }
                if let Some(f) = weak.upgrade() {
                    modal_dialog_close(&ctx2);
                    let _ = f.hide();
                }
            })
        });
    }
    {
        // Native caption close bypasses the drawn-X `ok` callback.
        let ctx3 = ctx.clone();
        let claimed = close_claimed.clone();
        form.window().on_close_requested(move || {
            crate::dialog_shell::guard_dialog_action_close(|| {
                if claim_once(&claimed) {
                    modal_dialog_close(&ctx3);
                }
                slint::CloseRequestResponse::HideWindow
            })
        });
    }
    if let Err(e) = show_placed(&form, true, DialogChromePick::Taskbar) {
        report_dialog_failure("show about dialog", &e);
    } else {
        // `ActiveControl` = btnOK. `modal_dialog_open` runs LAST.
        form.invoke_focus_primary();
        modal_dialog_open(ctx);
    }
}

/// `help.register` — `TrialForm` with Evaluate disabled. Real license
/// state drives the captions; Register runs the real verify+persist.
fn open_register_dialog(ctx: &ShellCtx) {
    let form = match TrialForm::new() {
        Ok(f) => f,
        Err(e) => {
            report_dialog_failure("create register dialog", &e);
            return;
        }
    };
    crate::bind_chrome_dark!(form);
    let view = crate::licensing::LicenseState::load().register_view();
    dialogs_misc::load_trial_form(&form, &view);
    // Once-guard for the closing paths (Evaluate/X/native): a
    // queued second close must not double-decrement the modal
    // count, and a queued Register after a close must not run.
    // Register itself does not claim — Invalid/Expired and a
    // refused exit keep the form live for a retry.
    let close_claimed = Rc::new(Cell::new(false));

    {
        let weak = form.as_weak();
        let host = ctx.recorder.host().clone();
        form.on_purchase(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                // `btnPurchase_Click` only opens the URL — the dialog
                // stays open.
                open_url_reported(&*host, dialogs_misc::TRIAL_PURCHASE_URL);
                let _ = weak.upgrade();
            })
        });
    }
    {
        let weak = form.as_weak();
        let ctx2 = ctx.clone();
        let claimed_register = close_claimed.clone();
        form.on_register(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if claimed_register.get() {
                    return;
                }
                let Some(f) = weak.upgrade() else {
                    return;
                };
                let draft = dialogs_misc::trial_draft_from_form(&f);
                // A panic inside `register` leaves the sheet OPEN — the
                // modal count correctly stays held (the form is still
                // up and its Evaluate/X/close paths still decrement),
                // so there is nothing to release here. Catch + report
                // explicitly and bail: re-raising would only make
                // `guard_dialog_action` show the same ExceptionForm.
                let result = match std::panic::catch_unwind(
                    std::panic::AssertUnwindSafe(|| {
                        crate::licensing::LicenseState::load()
                            .register(&draft.username, &draft.serial)
                    }),
                ) {
                    Ok(Ok(r)) => r,
                    // `regKey.SetValue`/`File.WriteAllText` throw —
                    // the unhandled exception surfaces as the
                    // ExceptionForm, same as a handler panic.
                    Ok(Err(e)) => {
                        show_exception_dialog_in_loop(&format!(
                            "LicenseChecker.Register failed to persist credentials: {}",
                            bounded_error_line(&e)
                        ));
                        return;
                    }
                    Err(e) => {
                        report_dialog_panic(&*e);
                        return;
                    }
                };
                // `Ok` exits the app via `close_app` — release the modal
                // count first or `pending_dialog_blocks` would refuse
                // the quit, and restore it if the exit is refused
                // (dirty-prompt Cancel): the form is still up (U4).
                // `Invalid`/`Expired` keep the form open, count held.
                if result == dialogs_misc::LicenseVerify::Ok {
                    release_modal_for_exit(
                        || modal_dialog_close(&ctx2),
                        || modal_dialog_open(&ctx2),
                        || apply_register_result(&ctx2, result, true),
                    );
                } else {
                    apply_register_result(&ctx2, result, true);
                }
            })
        });
    }
    {
        let weak = form.as_weak();
        let ctx3 = ctx.clone();
        let claimed = close_claimed.clone();
        form.on_evaluate(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                // `btnEvaluate.DialogResult = OK` closes the form.
                // Disabled on the Register path (`register_view`
                // force-disables it, `DisableEvaluateBtn()`); the
                // startup gate uses the live view, where Evaluate is
                // enabled while trial days remain.
                if !claim_once(&claimed) {
                    return;
                }
                if let Some(f) = weak.upgrade() {
                    modal_dialog_close(&ctx3);
                    let _ = f.hide();
                }
            })
        });
    }
    {
        // Drawn caption X + native close — C# TrialForm's X just closes
        // the form (DialogResult.Cancel); no state is applied.
        let weak = form.as_weak();
        let ctx4 = ctx.clone();
        let claimed = close_claimed.clone();
        form.on_closed(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if !claim_once(&claimed) {
                    return;
                }
                if let Some(f) = weak.upgrade() {
                    modal_dialog_close(&ctx4);
                    let _ = f.hide();
                }
            })
        });
        let ctx5 = ctx.clone();
        let claimed = close_claimed.clone();
        form.window().on_close_requested(move || {
            crate::dialog_shell::guard_dialog_action_close(|| {
                if claim_once(&claimed) {
                    modal_dialog_close(&ctx5);
                }
                slint::CloseRequestResponse::HideWindow
            })
        });
    }
    if let Err(e) = show_placed(&form, true, DialogChromePick::Taskbar) {
        report_dialog_failure("show register dialog", &e);
    } else {
        // `ActiveControl` = btnEvaluate. `modal_dialog_open` runs LAST.
        form.invoke_focus_primary();
        modal_dialog_open(ctx);
    }
}

/// Startup `TrialForm` gate (DOC-2/L1) — the reference behaviour's
/// `Program.Main` gate, dropped by the reference implementation (H22) and restored
/// here. Same form as Help > Register (`open_register_dialog`) — the
/// purchase/register handlers mirror it verbatim — but with the live
/// ctor view (`LicenseState::trial_view()`: Evaluate enabled while
/// trial days remain, expired captions otherwise) and gate close
/// semantics: Evaluate resolves the gate (`DialogResult.OK`), closing
/// the form exits the app (`DialogResult != OK`), and a successful
/// Register exits via the thank-you path. Showing the form also starts
/// the trial clock — the ctor's `GetTrialDaysLeft(40)` creates the
/// marker on first launch.
fn open_startup_trial_gate(ctx: &ShellCtx) {
    let form = match TrialForm::new() {
        Ok(f) => f,
        // Never fail open: resolving the gate here would hand an
        // unlicensed launch the full app with no trial check at
        // all. Fatal like the C# ctor throw (ExceptionForm + exit).
        Err(e) => startup_gate_form_failed("create", &e),
    };
    crate::bind_chrome_dark!(form);
    let view = crate::licensing::LicenseState::load().trial_view();
    dialogs_misc::load_trial_form(&form, &view);
    // Once-guard for the closing paths (Evaluate/X/native): a
    // queued second close must not double-decrement the modal
    // count, and a queued Register after a close must not run.
    // Register itself does not claim — Invalid/Expired and a
    // refused exit keep the form live for a retry.
    let close_claimed = Rc::new(Cell::new(false));

    {
        let weak = form.as_weak();
        let host = ctx.recorder.host().clone();
        form.on_purchase(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                // `btnPurchase_Click` only opens the URL — the dialog
                // stays open.
                open_url_reported(&*host, dialogs_misc::TRIAL_PURCHASE_URL);
                let _ = weak.upgrade();
            })
        });
    }
    {
        let weak = form.as_weak();
        let ctx2 = ctx.clone();
        let claimed_register = close_claimed.clone();
        form.on_register(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if claimed_register.get() {
                    return;
                }
                let Some(f) = weak.upgrade() else {
                    return;
                };
                let draft = dialogs_misc::trial_draft_from_form(&f);
                // A panic inside `register` leaves the sheet OPEN — the
                // modal count correctly stays held (the form is still
                // up and its Evaluate/X/close paths still decrement),
                // so there is nothing to release here. Catch + report
                // explicitly and bail: re-raising would only make
                // `guard_dialog_action` show the same ExceptionForm.
                let result = match std::panic::catch_unwind(
                    std::panic::AssertUnwindSafe(|| {
                        crate::licensing::LicenseState::load()
                            .register(&draft.username, &draft.serial)
                    }),
                ) {
                    Ok(Ok(r)) => r,
                    // `regKey.SetValue`/`File.WriteAllText` throw —
                    // the unhandled exception surfaces as the
                    // ExceptionForm, same as a handler panic.
                    Ok(Err(e)) => {
                        show_exception_dialog_in_loop(&format!(
                            "LicenseChecker.Register failed to persist credentials: {}",
                            bounded_error_line(&e)
                        ));
                        return;
                    }
                    Err(e) => {
                        report_dialog_panic(&*e);
                        return;
                    }
                };
                // `Ok` exits the app via `close_app` — release the modal
                // count first or `pending_dialog_blocks` would refuse
                // the quit, and restore it if the exit is refused
                // (dirty-prompt Cancel): the form is still up (U4).
                // `Invalid`/`Expired` keep the form open, count held.
                if result == dialogs_misc::LicenseVerify::Ok {
                    release_modal_for_exit(
                        || modal_dialog_close(&ctx2),
                        || modal_dialog_open(&ctx2),
                        || apply_register_result(&ctx2, result, true),
                    );
                } else {
                    apply_register_result(&ctx2, result, true);
                }
            })
        });
    }
    {
        let weak = form.as_weak();
        let ctx3 = ctx.clone();
        let claimed = close_claimed.clone();
        form.on_evaluate(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                // `btnEvaluate.DialogResult = OK` closes the form and
                // `Program.Main` proceeds to `MainForm` — the gate
                // resolves. Evaluate is only enabled while trial days
                // remain (`trial_view`). Claimed once: a queued
                // second Evaluate must not resolve the gate (show
                // main + autoplay + Welcome) twice.
                if !claim_once(&claimed) {
                    return;
                }
                if let Some(f) = weak.upgrade() {
                    modal_dialog_close(&ctx3);
                    let _ = f.hide();
                    resolve_startup_gate(&ctx3);
                }
            })
        });
    }
    {
        // Drawn caption X + native close — C# TrialForm's X just closes
        // the form (`DialogResult.Cancel`); `Program.Main` exits unless
        // the dialog returned OK, so the gate close exits the app.
        // `modal_dialog_close` runs first or `close_app` refuses
        // (`pending_dialog_blocks`); the document is clean at startup
        // so no dirty prompt appears.
        let weak = form.as_weak();
        let ctx4 = ctx.clone();
        let claimed = close_claimed.clone();
        form.on_closed(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if !claim_once(&claimed) {
                    return;
                }
                if let Some(f) = weak.upgrade() {
                    modal_dialog_close(&ctx4);
                    let _ = f.hide();
                    exit_from_startup_gate(&ctx4);
                }
            })
        });
        let ctx5 = ctx.clone();
        let claimed = close_claimed.clone();
        form.window().on_close_requested(move || {
            crate::dialog_shell::guard_dialog_action_close(|| {
                if claim_once(&claimed) {
                    modal_dialog_close(&ctx5);
                    exit_from_startup_gate(&ctx5);
                }
                slint::CloseRequestResponse::HideWindow
            })
        });
    }
    if let Err(e) = show_placed(&form, true, DialogChromePick::Taskbar) {
        // Same no-fail-open rule as the create path above.
        startup_gate_form_failed("show", &e);
    } else {
        // `ActiveControl` = btnEvaluate. `modal_dialog_open` runs LAST.
        form.invoke_focus_primary();
        modal_dialog_open(ctx);
    }
}

/// Gate close (`DialogResult != OK`): exit without releasing the main
/// window. Mirrors the Register-`Ok` exit in `apply_register_result`.
fn exit_from_startup_gate(ctx: &ShellCtx) {
    exit_app(ctx);
}

/// `Updater.UpdateApplication` + `PromptAndInstallUpdates` reduced to
/// its UI steps (`licensing::check_for_updates`). `show_latest_ver_msg`
/// is `Updater.ShowLatestVerMsg` — `true` only for the manual
/// Help > Check for updates path.
pub fn run_update_check(ctx: &ShellCtx, show_latest_ver_msg: bool) {
    use crate::licensing::{self, LicenseState, UpdateCheck, UpdatePromptChoice};
    let check_for_updates = ctx.state.borrow().settings().check_for_updates;
    // `Updater` ctor reads `LastUpdateCheck` — never written in the specified,
    // so days-since is always 0 and the <5-day gate only engages when
    // updates are disabled.
    if licensing::update_check_skipped(check_for_updates, 0) {
        return;
    }
    match licensing::check_for_updates(&LicenseState::load(), show_latest_ver_msg) {
        UpdateCheck::Silent => {}
        UpdateCheck::OpenReleasesPage => {
            // No updater backend exists to ask, so a manual check
            // opens the releases page (failure reported, like every
            // other external link) instead of claiming the running
            // build is the latest.
            open_url_reported(&**ctx.recorder.host(), dialogs_misc::TRIAL_UPGRADE_URL);
        }
        UpdateCheck::ExpiredLicense => open_update_fail_dialog(ctx),
        UpdateCheck::NewVersionPrompt => {
            // `PromptAndInstallUpdates`: YesNoCancel; Yes would download
            // + launch the installer and `Environment.Exit(0)` — stubbed
            // (no network), documented in licensing.rs.
            let choice = message_dialog()
                .set_title(licensing::UPDATE_PROMPT_TITLE)
                .set_description(licensing::UPDATE_PROMPT_MESSAGE)
                .set_buttons(rfd::MessageButtons::YesNoCancel)
                .show();
            let mapped = match choice {
                rfd::MessageDialogResult::Yes => UpdatePromptChoice::Yes,
                rfd::MessageDialogResult::No => UpdatePromptChoice::No,
                _ => UpdatePromptChoice::Cancel,
            };
            let mut state = ctx.state.borrow_mut();
            if licensing::apply_update_prompt(mapped, state.settings_mut()) {
                drop(state);
                // `UpdateProgressForm` is shown while the (stubbed)
                // download "runs"; the specified then exits the app — this implementation
                // must not.
                let form = match UpdateProgressForm::new() {
                    Ok(f) => f,
                    Err(e) => {
                        report_dialog_failure("create update progress", &e);
                        return;
                    }
                };
                crate::bind_chrome_dark!(form);
                dialogs_misc::apply_update_progress_status(
                    &form,
                    dialogs_misc::UPDATE_PROGRESS_DEFAULT_STATUS,
                );
                // UpdateProgressForm: FixedSingle, ShowInTaskbar=true,
                // TopMost=false, modeless .Show() — CenterScreen +
                // taskbar-kept chrome with NO topmost raise.
                if let Err(e) = show_placed(&form, true, DialogChromePick::TaskbarPlain) {
                    report_dialog_failure("show update progress", &e);
                    return;
                }
                // The C# progress form stays up ~1.2 s while the
                // (stubbed) download runs — a blocking sleep here would
                // freeze the whole shell tick, so defer the hide like
                // the UpdateFailForm 4 s path does.
                let weak = form.as_weak();
                slint::Timer::single_shot(std::time::Duration::from_millis(1200), move || {
                    crate::dialog_shell::guard_dialog_action(|| {
                        if let Some(f) = weak.upgrade() {
                            let _ = f.hide();
                        }
                    });
                });
            } else {
                state.persist_settings_now();
            }
        }
    }
}

/// `help.check-updates` — `Settings.CheckForUpdates = true` then
/// `Updater{ShowLatestVerMsg=true}.UpdateApplication()`.
fn open_check_updates_dialog(ctx: &ShellCtx) {
    {
        let mut state = ctx.state.borrow_mut();
        state.settings_mut().check_for_updates = true;
        state.persist_settings_now();
    }
    run_update_check(ctx, true);
}

/// The `UpdateFailForm` sheet — shown for `UpdateCheck::ExpiredLicense`
/// and reachable through the licensing stub's fail paths. Choice
/// handling: Dismiss persists `CheckForUpdates=false`, CheckPricing
/// opens the purchase URL (dialog stays up 4s like the specified
/// `Thread.Sleep(4000)`), EnterSerial calls `license_register` inline
/// and discards the result.
/// Once-gate for dialog close paths: returns `true` only for the
/// first claim. Slint dialogs here are modeless, so a queued second
/// OK/Cancel/X event can fire after the first close hid the form —
/// without a gate it would re-run the close action (re-apply a
/// bulk shift, re-create a scheduled task, start recording twice)
/// and double-decrement the modal count into a concurrently-open
/// dialog's slot. Dialogs that stay open on a validation error
/// claim only at the actual close, never on the rejected attempt.
fn claim_once(flag: &Cell<bool>) -> bool {
    !flag.replace(true)
}

fn open_update_fail_dialog(ctx: &ShellCtx) {
    let form = match UpdateFailForm::new() {
        Ok(f) => f,
        Err(e) => {
            report_dialog_failure("create update dialog", &e);
            return;
        }
    };
    crate::bind_chrome_dark!(form);
    dialogs_misc::apply_update_fail_to_form(&form, UpdateFailChoice::CheckPricing, "", "");
    // The CheckPricing arm closes through a 4s deferred timer while the
    // window stays clickable — a dismiss during the sleep plus the
    // timer's own hide would double-decrement the modal count. The
    // once-flag makes every close path idempotent.
    let modal_closed = Rc::new(Cell::new(false));
    // U8: OK is single-shot — see `claim_once`.
    let ok_claimed = Rc::new(Cell::new(false));
    {
        // Caption X — `Updater` ignores `ShowDialog()`'s result, so
        // dismissing must not apply `choice` (no CancelButton either).
        let weak = form.as_weak();
        let ctx2 = ctx.clone();
        let modal_closed = modal_closed.clone();
        let ok_claimed_dismiss = ok_claimed.clone();
        form.on_dismissed(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                // Dismissing also claims OK: a queued OK after the
                // X must not apply the choice / open the URL.
                let _ = claim_once(&ok_claimed_dismiss);
                if !modal_closed.replace(true) {
                    modal_dialog_close(&ctx2);
                }
                if let Some(f) = weak.upgrade() {
                    let _ = f.hide();
                }
            })
        });
    }
    {
        let weak = form.as_weak();
        let ctx3 = ctx.clone();
        let modal_closed = modal_closed.clone();
        let ok_claimed = ok_claimed.clone();
        form.on_ok(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                // U8: ignore repeat OK while the CheckPricing 4s
                // timer is pending (or after any arm dismissed).
                if !claim_once(&ok_claimed) {
                    return;
                }
                let Some(f) = weak.upgrade() else {
                    return;
                };
                // Every arm below dismisses the sheet (directly or via
                // the 4s CheckPricing timer) — a panic before the
                // once-guarded `modal_dialog_close` would latch
                // `modal_dialogs_open` and refuse every later
                // action/quit. Run the fallible body under
                // `catch_unwind`; on fault release the count + hide,
                // then re-raise so `guard_dialog_action` reports it.
                // The once-flag also covers a panic AFTER the
                // CheckPricing timer was armed (it will fire later and
                // find the count already released).
                let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let (choice, username, serial) =
                        dialogs_misc::update_fail_draft_from_form(&f);
                    {
                        let mut state = ctx3.state.borrow_mut();
                        dialogs_misc::update_fail_apply_choice(choice, state.settings_mut());
                        state.persist_settings_now();
                    }
                    match choice {
                        UpdateFailChoice::CheckPricing => {
                            // `btnOK_Click`: `Process.Start(url)` then
                            // `Thread.Sleep(4000)` — the dialog stays open
                            // (frozen) for 4s before `AcceptButton` closes it.
                            open_url_reported(
                                &**ctx3.recorder.host(),
                                dialogs_misc::TRIAL_PURCHASE_URL,
                            );
                            let weak2 = f.as_weak();
                            let ctx4 = ctx3.clone();
                            let modal_closed = modal_closed.clone();
                            // `Timer::single_shot` runs on the UI thread —
                            // unlike `invoke_from_event_loop` its closure
                            // needn't be `Send`, so `ShellCtx` captures fine.
                            slint::Timer::single_shot(std::time::Duration::from_secs(4), move || {
                                crate::dialog_shell::guard_dialog_action(|| {
                                    if !modal_closed.replace(true) {
                                        modal_dialog_close(&ctx4);
                                    }
                                    if let Some(f) = weak2.upgrade() {
                                        let _ = f.hide();
                                    }
                                });
                            });
                        }
                        _ => {
                            if !modal_closed.replace(true) {
                                modal_dialog_close(&ctx3);
                            }
                            let _ = f.hide();
                            // `btnOK_Click` calls `LicenseChecker.Register(username,
                            // serial)` inline and discards the RESULT — but
                            // `Register`'s own side effects still run (thank-you
                            // + exit on OK, invalid box on Wrong; NO upgrade
                            // prompt — that's TrialForm-only).
                            if choice == UpdateFailChoice::EnterSerial {
                                // `Ok` exits via `close_app` — the modal count
                                // is already released above and the form is
                                // hidden, so a refused exit (U4) has no
                                // modal state to restore here.
                                match crate::licensing::LicenseState::load()
                                    .register(&username, &serial)
                                {
                                    Ok(result) => {
                                        apply_register_result(&ctx3, result, false);
                                    }
                                    // Same unhandled-exception surface as
                                    // the specified `SetValue`/`WriteAllText` throw.
                                    Err(e) => {
                                        show_exception_dialog_in_loop(&format!(
                                            "LicenseChecker.Register failed to persist credentials: {}",
                                            bounded_error_line(&e)
                                        ));
                                    }
                                }
                            }
                        }
                    }
                    ctx3.refresh.set(true);
                }));
                if let Err(payload) = ran {
                    if !modal_closed.replace(true) {
                        modal_dialog_close(&ctx3);
                    }
                    let _ = f.hide();
                    ctx3.refresh.set(true);
                    std::panic::resume_unwind(payload);
                }
            })
        });
    }
    {
        // Native caption close bypasses the drawn-X `dismissed` callback.
        let ctx5 = ctx.clone();
        let modal_closed = modal_closed.clone();
        let ok_claimed_x = ok_claimed.clone();
        form.window().on_close_requested(move || {
            crate::dialog_shell::guard_dialog_action_close(|| {
                let _ = claim_once(&ok_claimed_x);
                if !modal_closed.replace(true) {
                    modal_dialog_close(&ctx5);
                }
                slint::CloseRequestResponse::HideWindow
            })
        });
    }
    if let Err(e) = show_placed(&form, true, DialogChromePick::Taskbar) {
        report_dialog_failure("show update dialog", &e);
    } else {
        // `ActiveControl` = rbCheckPricing. `modal_dialog_open` runs LAST.
        form.invoke_focus_primary();
        modal_dialog_open(ctx);
    }
}

/// `Program.Main` shows `TrialForm`/`WelcomeForm` BEFORE `MainForm` —
/// the main window stays hidden until the gate resolves.
fn release_main_window(ctx: &ShellCtx) {
    // `MainForm_Load` -> `RegisterHotKeys`: the main hotkeys only arm
    // once the startup gate has resolved and MainForm is shown. This is
    // the initial arming (not a dialog resume), so it registers
    // unconditionally — `register_main_hotkeys` dedupes anyway. The
    // suspend depth is force-reset first: no live dialog can hold a
    // suspend at the startup gate.
    ctx.recorder.reset_main_hotkey_suspend_pub();
    ctx.recorder.register_main_hotkeys_pub();
    ctx.recorder.set_main_window_visible(true);
    ctx.refresh.set(true);
    if let Some(win) = ctx.window.upgrade() {
        let _ = win.window().show();
        // `listCommands` is the default-focused control at startup
        // (AL15a) — arrows/Space/type-ahead work before the first click.
        // Same pattern as the launcher's `invoke_focus_list` after show;
        // a Welcome dialog opening right after focuses its own primary
        // control while it is up.
        win.invoke_focus_command_list();
    }
}

/// Startup gate — `Program.Main` shows `TrialForm` whenever
/// `VerifySerialNumber() != OK` and exits unless the dialog returns
/// `DialogResult.OK` (runtime-licensing L1, internal notes H22). The cross-platform design
/// reference dropped the gate; the reference specified kept it, and the
/// specified product is the fidelity target, so the gate is restored
/// here. Licensed launches skip it entirely; unlicensed launches show
/// the trial form first and only release the main window when the user
/// Evaluates (trial days remain) — closing the form exits the app, and
/// a successful Register exits via the thank-you path
/// (`apply_register_result`), exactly like the specified behaviour. The startup
/// update probe stays dropped (internal notes A2 — dead HTTP channel).
pub fn maybe_show_startup_gate(ctx: &ShellCtx) {
    if crate::licensing::LicenseState::load().is_licensed() {
        resolve_startup_gate(ctx);
        return;
    }
    open_startup_trial_gate(ctx);
}

/// The post-gate release shared by the licensed fast path and the
/// TrialForm Evaluate path: show MainForm, fire pending autoplay, then
/// Welcome. The three steps must stay together and in this order:
/// `MainForm_Shown` autoplay/Welcome semantics assume the main window
/// is visible.
fn resolve_startup_gate(ctx: &ShellCtx) {
    release_main_window(ctx);
    launch_pending_autoplay(ctx);
    maybe_show_welcome(ctx);
}

/// Release every gate Welcome holds, on EVERY close path (Record,
/// recent pick, Close/Esc/X): the open flag, the OS-level modality,
/// the counted modal slot and the main-hotkey suspend. Welcome joins
/// the counted modal set and suspends the mains while it is up (see
/// [`maybe_show_welcome`]) — a path that only cleared the flag would
/// latch `pending_dialog_blocks` and the hotkey suspend forever.
/// The flag clears FIRST so a panic in a caller's commit/hide tail
/// cannot leave `WELCOME_OPEN` latched (the `/sched` auto-open timer
/// waits on it), and the sheet detaches before the counted release
/// hands activation back to the owner.
fn release_welcome_gate(ctx: &ShellCtx, form: &WelcomeForm) {
    set_welcome_open(false);
    release_welcome_modality(ctx, form);
    modal_dialog_close(ctx);
    resume_main_hotkeys(ctx);
}

/// `WelcomeForm_FormClosed` tail shared by the Close button, Esc and the
/// window chrome: persist `DisableStartupScreen`, hide, sync, refresh.
fn finish_welcome(ctx: &ShellCtx, form: &WelcomeForm) {
    release_welcome_gate(ctx, form);
    let draft = dialogs_misc::welcome_draft_from_form(form);
    {
        let mut state = ctx.state.borrow_mut();
        draft.commit_disable_startup(state.settings_mut());
    }
    let _ = form.hide();
    sync_settings(ctx);
    if let Err(e) = ctx.recorder.save_settings() {
        notify_user_titled(
            &format!("Could not save settings: {}", bounded_error_line(&e)),
            "Error",
        );
    }
    ctx.refresh.set(true);
}

/// Welcome screen — shown once at startup while
/// `Settings.DisableStartupScreen` is false (the specified `MainForm_Shown`
/// welcome branch). `record` starts a Replace recording, `recent-picked`
/// opens the file, `closed` persists the disable checkbox.
pub fn maybe_show_welcome(ctx: &ShellCtx) {
    // `MainForm_Shown`: `!DisableStartupScreen && listCommands.Items
    // .IsListEmpty()` — a `.mcr` loaded at startup suppresses Welcome.
    // A Finder open-documents batch already queued (double-clicked
    // while the Trial gate was up) suppresses it too: the collection
    // is only empty because that file has not drained yet, and
    // Welcome's Record/recent choices would race the queued open.
    if crate::open_documents::has_pending_open_documents() {
        return;
    }
    {
        let state = ctx.state.borrow();
        if state.settings().disable_startup_screen || !state.collection().is_empty() {
            return;
        }
    }
    let form = match WelcomeForm::new() {
        Ok(f) => f,
        Err(e) => {
            report_dialog_failure("create welcome dialog", &e);
            return;
        }
    };
    crate::bind_chrome_dark!(form);
    let recent = ctx.state.borrow().recent_files().to_vec();
    let draft = dialogs_misc::WelcomeDraft::from_recent_files(&recent);
    dialogs_misc::apply_welcome_draft_to_form(&draft, &form);

    // Once-guard across record/recent/Close/native-X: a queued
    // second event must not start a second recording, reopen the
    // file, or re-run the close tail.
    let close_claimed = Rc::new(Cell::new(false));
    // `WelcomeForm_FormClosed` writes `DisableStartupScreen` on EVERY
    // close path — record, recent-pick and Close alike.
    let commit_disable = |ctx: &ShellCtx, form: &WelcomeForm| {
        let disable = form.get_disable_startup();
        ctx.state.borrow_mut().settings_mut().disable_startup_screen = disable;
        sync_settings(ctx);
        if let Err(e) = ctx.recorder.save_settings() {
            notify_user_titled(
                &format!("Could not save settings: {}", bounded_error_line(&e)),
                "Error",
            );
        }
    };
    {
        let weak = form.as_weak();
        let ctx2 = ctx.clone();
        let claimed = close_claimed.clone();
        form.on_record(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if !claim_once(&claimed) {
                    return;
                }
                if let Some(f) = weak.upgrade() {
                    release_welcome_gate(&ctx2, &f);
                    commit_disable(&ctx2, &f);
                    let _ = f.hide();
                }
                handle_menu_outcome(
                    &ctx2,
                    MenuOutcome::Record(eng::RecordMergeMode::Replace),
                    "welcome.record",
                );
            })
        });
    }
    {
        let weak = form.as_weak();
        let ctx2 = ctx.clone();
        let claimed = close_claimed.clone();
        // Verbatim entries behind the display rows: the pick
        // emits a row index, since a non-UTF-8 path cannot
        // ride the form's string model.
        let recent_entries = draft.recent_files.clone();
        form.on_recent_picked(move |index| {
            crate::dialog_shell::guard_dialog_action(|| {
                if !claim_once(&claimed) {
                    return;
                }
                if let Some(f) = weak.upgrade() {
                    release_welcome_gate(&ctx2, &f);
                    commit_disable(&ctx2, &f);
                    let _ = f.hide();
                }
                let Some(path) = usize::try_from(index)
                    .ok()
                    .and_then(|i| recent_entries.get(i).cloned())
                else {
                    return;
                };
                // `MainForm_Shown` routes the pick through `OpenFile`,
                // which applies the `WasChanged` "Changes are not saved!"
                // gate. Reachable only in the dirty+empty corner —
                // Welcome requires an empty list but `dirty` survives
                // clearing all rows. An unloadable pick skips the
                // prompt (same probe as the recent-menu gate): Yes
                // would only produce the load error below, and No
                // would suppress it and the stale-entry prune.
                let needs_prompt = {
                    let state = ctx2.state.borrow();
                    state.dirty() && !state.picked_file_cannot_load(&path)
                };
                if needs_prompt && !confirm_discard_open() {
                    return;
                }
                // Display only: a recorded path may contain a
                // newline/bidi/escape that would forge extra lines
                // in the error box (and the log) verbatim — render
                // the bounded escaped line, as the file-drop
                // load-error path does. Opening used `path` itself.
                let shown_path = crate::file_drop::path_notice_line(&path);
                match ctx2.state.borrow_mut().open_recent_file(&path) {
                    FileOutcome::Loaded { .. } => post_dialog_after_load(&ctx2),
                    FileOutcome::ReadError(e) | FileOutcome::ParseError(e) => {
                        // Same error surface as the recent-menu open.
                        // The error text itself is bounded too: read
                        // errors embed the path and parse errors can
                        // embed file content, either of which could
                        // forge lines verbatim.
                        let error = bounded_display_line(&e);
                        openrecorder_engine::err_line!(
                            "openrecorder: cannot load {shown_path}: {error}"
                        );
                        message_dialog()
                            .set_level(rfd::MessageLevel::Error)
                            .set_description(format!("Cannot load {shown_path}:\n{error}"))
                            .show();
                    }
                    // Deleted/moved since recorded: `open_recent_file`
                    // pruned the stale entry; tell the user instead of
                    // the Welcome dialog just vanishing.
                    FileOutcome::NotFound => {
                        openrecorder_engine::err_line!(
                            "openrecorder: cannot load {shown_path}: not found"
                        );
                        message_dialog()
                            .set_level(rfd::MessageLevel::Error)
                            .set_description(format!(
                                "Cannot load {shown_path}:\nFile not found. It may have been moved or deleted."
                            ))
                            .show();
                    }
                }
            })
        });
    }
    {
        let weak = form.as_weak();
        let ctx2 = ctx.clone();
        let claimed = close_claimed.clone();
        form.on_closed(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if !claim_once(&claimed) {
                    return;
                }
                let Some(f) = weak.upgrade() else {
                    return;
                };
                finish_welcome(&ctx2, &f);
            })
        });
    }
    {
        // Window chrome close (X) — `FormClosed` fires identically.
        let weak = form.as_weak();
        let ctx2 = ctx.clone();
        let claimed = close_claimed.clone();
        form.window().on_close_requested(move || {
            crate::dialog_shell::guard_dialog_action_close(|| {
                if claim_once(&claimed) {
                    if let Some(f) = weak.upgrade() {
                        finish_welcome(&ctx2, &f);
                    }
                }
                slint::CloseRequestResponse::HideWindow
            })
        });
    }
    set_welcome_open(true);
    // The mains armed in `release_main_window` BEFORE Welcome shows,
    // and a global chord fires regardless of the OS owner-disable —
    // suspend them for the dialog's whole lifetime, like Settings.
    // Before `show()` so a chord pressed during the show cannot start
    // a recording/playback behind the sheet; resumed on show failure
    // and on every close path (`release_welcome_gate`).
    suspend_main_hotkeys(ctx);
    // WelcomeForm is the one C# Sizable dialog: CenterParent + resizable
    // chrome with no min/max boxes (not the FixedDialog trio).
    let shown = form.show().map(|()| {
        center_dialog(&form);
        crate::strips::install_welcome_dialog_chrome(&form);
        // No ActiveControl in C# — the desktop UI focuses TabIndex 0 = btnRecord.
        form.invoke_focus_primary();
    });
    if let Err(e) = shown {
        set_welcome_open(false);
        resume_main_hotkeys(ctx);
        report_dialog_failure("show welcome dialog", &e);
    } else {
        // Join the counted modal set: the OS owner-disable alone does
        // not bite everywhere (Wayland-native has no client modal
        // primitive; the X11 modal transient is a WM hint), so menu/
        // toolbar/palette/context/list actions and the owner close
        // must refuse in-process while Welcome is up, exactly like
        // every other `ShowDialog(owner)` sheet. Otherwise inserting,
        // pasting or opening behind Welcome and then choosing its
        // Record/recent entry overwrites that work, and a Settings/
        // edit dialog stacks under its sheet. `modal_dialog_open`
        // runs after the successful show, like the other openers.
        modal_dialog_open(ctx);
        // `ShowDialog(this)` owner-disable — see [`install_welcome_modality`].
        install_welcome_modality(ctx, &form);
    }
}

// ---------------------------------------------------------------------------
// WelcomeForm modality (ShowDialog owner-disable)
// ---------------------------------------------------------------------------

/// `WelcomeForm.ShowDialog(this)` disables the OWNER window while the
/// dialog is up — Slint has no modal windows, so the owner is disabled
/// at the OS level instead: an `NSWindow` sheet on macOS (AppKit blocks
/// all input to the parent and dims it — the same owner-modal
/// semantics), `EnableWindow(FALSE)` on Windows, and an X11 modal
/// transient on Linux. Wayland-native keeps the modeless gap.
fn install_welcome_modality(ctx: &ShellCtx, form: &WelcomeForm) {
    schedule_welcome_modality(ctx.clone(), form.as_weak(), 0);
}

/// Undo [`install_welcome_modality`] — every Welcome close path calls
/// this BEFORE hiding the dialog so the OS-level attach can be undone
/// while both windows still exist.
fn release_welcome_modality(ctx: &ShellCtx, form: &WelcomeForm) {
    #[cfg(target_os = "macos")]
    detach_welcome_sheet(ctx, form);
    #[cfg(windows)]
    {
        let _ = form;
        // Welcome's own counted acquire (and any other counted
        // modal/edit dialog) may still hold the owner disabled (see
        // `owner_disable_acquire`) — only re-enable when nothing
        // else does; the counted release right after this re-enables
        // on the last hold.
        if owner_disable_depth() == 0 {
            set_main_window_enabled(ctx, true);
        }
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = (ctx, form);
    }
}

/// Retry loop for [`install_welcome_modality`]: the native window
/// handles only exist after the event loop has realised both windows
/// (the gate runs before `window.run()`), so poll like
/// [`center_dialog_retry`]. Stops when the apply succeeds, the form is
/// gone, or attempts run out — the modal-level chrome raise remains as
/// the fallback approximation.
fn schedule_welcome_modality(ctx: ShellCtx, weak: slint::Weak<WelcomeForm>, attempt: u8) {
    const MAX_ATTEMPTS: u8 = 60;
    const RETRY: std::time::Duration = std::time::Duration::from_millis(50);
    // Closed before the native handles realised: applying modality
    // now would disable/sheet the owner with no dialog up to
    // release it.
    if !welcome_dialog_open() {
        return;
    }
    let Some(form) = weak.upgrade() else {
        return;
    };
    if try_apply_welcome_modality(&ctx, &form) || attempt + 1 >= MAX_ATTEMPTS {
        return;
    }
    slint::Timer::single_shot(RETRY, move || {
        crate::dialog_shell::guard_dialog_action(|| {
            schedule_welcome_modality(ctx, weak, attempt + 1);
        })
    });
}

/// One modality attempt; `true` = applied (or nothing to do), `false` =
/// native handles not realised yet — keep retrying.
#[cfg(target_os = "macos")]
fn try_apply_welcome_modality(ctx: &ShellCtx, form: &WelcomeForm) -> bool {
    let (Some(sheet), Some(parent)) = (
        component_ns_window(form),
        ctx.window.upgrade().and_then(|w| component_ns_window(&w)),
    ) else {
        return false;
    };
    // `beginSheet:` reparents the dialog under the owner — input to
    // the parent is blocked until `endSheet:`/order-out.
    parent.beginSheet_completionHandler(&sheet, None);
    true
}

#[cfg(windows)]
fn try_apply_welcome_modality(ctx: &ShellCtx, _form: &WelcomeForm) -> bool {
    set_main_window_enabled(ctx, false);
    // `EnableWindow` is only meaningful once the HWND exists; report
    // whether it resolved so the retry loop stops appropriately.
    main_window_hwnd(ctx).is_some()
}

#[cfg(target_os = "linux")]
fn try_apply_welcome_modality(_ctx: &ShellCtx, form: &WelcomeForm) -> bool {
    // X11 modal transient of the main window (UI-1); retries while
    // the native handles realise, skips if the owner is hidden.
    try_apply_linux_x11_modality(form)
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
fn try_apply_welcome_modality(_ctx: &ShellCtx, _form: &WelcomeForm) -> bool {
    true
}

/// Resolve a component's realised `NSWindow` (raw-window-handle gives
/// the `NSView*`; `-[NSView window]` walks up to its window).
#[cfg(target_os = "macos")]
fn component_ns_window<T: ComponentHandle>(
    form: &T,
) -> Option<objc2::rc::Retained<objc2_app_kit::NSWindow>> {
    use objc2_app_kit::NSView;
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let handle = form.window().window_handle();
    let rwh = handle.window_handle().ok()?;
    let RawWindowHandle::AppKit(appkit) = rwh.as_raw() else {
        return None;
    };
    // SAFETY: `ns_view` is the live NSView of a realised window; the
    // returned `Retained` keeps the NSWindow alive for the caller.
    unsafe {
        let view = &*(appkit.ns_view.as_ptr() as *const NSView);
        view.window()
    }
}

/// `endSheet:` the Welcome dialog off the owner — guarded by `isSheet`
/// so a never-attached (or already-detached) window is a no-op.
#[cfg(target_os = "macos")]
fn detach_welcome_sheet(ctx: &ShellCtx, form: &WelcomeForm) {
    let (Some(sheet), Some(parent)) = (
        component_ns_window(form),
        ctx.window.upgrade().and_then(|w| component_ns_window(&w)),
    ) else {
        return;
    };
    if sheet.isSheet() {
        parent.endSheet(&sheet);
    }
}

#[cfg(windows)]
fn main_window_hwnd(ctx: &ShellCtx) -> Option<isize> {
    component_hwnd(&ctx.window.upgrade()?)
}

/// A component's realised Win32 HWND, if any.
#[cfg(windows)]
fn component_hwnd<T: ComponentHandle>(form: &T) -> Option<isize> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let handle = form.window().window_handle();
    let rwh = handle.window_handle().ok()?;
    let RawWindowHandle::Win32(w) = rwh.as_raw() else {
        return None;
    };
    Some(w.hwnd.get())
}

/// `EnableWindow` on the owner HWND — the Win32 equivalent of the
/// `ShowDialog` owner-disable. No-op until the HWND is realised.
#[cfg(windows)]
fn set_main_window_enabled(ctx: &ShellCtx, enabled: bool) {
    if let Some(hwnd) = main_window_hwnd(ctx) {
        set_hwnd_enabled(hwnd, enabled);
    }
}

#[cfg(windows)]
fn set_hwnd_enabled(hwnd: isize, enabled: bool) {
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
    unsafe {
        EnableWindow(hwnd as HWND, enabled as i32);
    }
}

// ===========================================================================
// Prompts (PromptFind / bulk / integer / playback UiRequests)
// ===========================================================================

/// Show a [`PromptForm`] configured by `spec`; `on_result` receives the
/// read-back spec. The form has only an OK button (behaviour compatibility).
/// `respond_on_close`: C# playback callers (`SetClipboardCommand`,
/// `RepeatCommand.PromptForValue`) ignore `ShowDialog`'s result and read
/// the control values after ANY close — the worker must never be left
/// waiting, so those callers reply on window-close too. UI callers keep
/// the `DialogResult.OK`-only semantics (close discards).
/// `modal_ctx`: `Some` for menu-initiated prompts (Find / bulk X-Y /
/// Play-X-times) — `PromptForm.ShowDialog(this)` disables the owner,
/// so the shell counts them on `AppState` for the duration. Playback
/// prompts pass `None`: their owner is the already-hidden PlaybackForm
/// and `transport_live` already blocks the main window's dispatch.
fn show_prompt_form(
    spec: &dialogs_misc::PromptSpec,
    respond_on_close: bool,
    center_screen: bool,
    modal_ctx: Option<ShellCtx>,
    on_result: impl Fn(dialogs_misc::PromptSpec, bool) + 'static,
) {
    let form = match PromptForm::new() {
        Ok(f) => f,
        Err(e) => {
            // Report BEFORE replying: playback workers block on the
            // reply exactly like on ShowDialog, so the user
            // acknowledges the failure before the macro proceeds
            // with the cancel answer below.
            report_dialog_failure("create prompt dialog", &e);
            // Playback callers block on `reply.recv()` — a form that
            // never appears must still produce an answer or the worker
            // hangs forever. Report the spec untouched as cancelled.
            on_result(spec.clone(), false);
            return;
        }
    };
    crate::bind_chrome_dark!(form);
    dialogs_misc::apply_prompt_spec_to_form(spec, &form);
    dialogs_misc::wire_prompt_ctrl_enter(&form);
    // Not a form property: pass it to every read-back spec so
    // OK validation and dismiss see the shown prompt's sentinel
    // rule (typed negative/fraction must not become the
    // deliberate 0 — infinite playback / zero repeats).
    let zero_is_sentinel = spec.zero_is_sentinel;
    let on_result = std::sync::Arc::new(on_result);
    // Once-guard: the three close paths (native X / drawn X / OK) all
    // hide the window — a queued second event must not
    // double-decrement the modal count into a concurrently-open
    // dialog's slot, nor fire `on_result` twice (bulk X/Y would
    // shift coordinates by twice the delta, Play-X-times would
    // start twice). Claimed only at the actual close, so the
    // invalid-integer OK retry stays live.
    let modal_once = Rc::new(Cell::new(false));
    {
        // Caption X — C# PromptForm has AcceptButton=btnOK and NO
        // CancelButton: X yields DialogResult.Cancel. Playback callers
        // still read the values afterwards; UI callers discard.
        let weak = form.as_weak();
        let on_result = on_result.clone();
        let modal_ctx = modal_ctx.clone();
        let modal_once = modal_once.clone();
        form.window().on_close_requested(move || {
            crate::dialog_shell::guard_dialog_action_close(|| {
                if modal_once.replace(true) {
                    return slint::CloseRequestResponse::HideWindow;
                }
                if let Some(mc) = &modal_ctx {
                    modal_dialog_close(mc);
                }
                let Some(f) = weak.upgrade() else {
                    return slint::CloseRequestResponse::HideWindow;
                };
                if respond_on_close {
                    let spec =
                        dialogs_misc::prompt_spec_from_form(&f, zero_is_sentinel);
                    let _ = f.hide();
                    on_result(spec, false);
                }
                slint::CloseRequestResponse::HideWindow
            })
        });
    }
    {
        let weak = form.as_weak();
        let on_result = on_result.clone();
        let modal_ctx = modal_ctx.clone();
        let modal_once = modal_once.clone();
        form.on_ok(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if modal_once.get() {
                    return;
                }
                let Some(f) = weak.upgrade() else {
                    return;
                };
                let spec = dialogs_misc::prompt_spec_from_form(&f, zero_is_sentinel);
                // U2: cleared/garbage integer text keeps the prompt
                // open (before consuming the modal once-guard)
                // instead of silently returning the previous value.
                if spec.mode == dialogs_misc::PromptMode::Integer
                    && spec.validated_int_result().is_none()
                {
                    notify_user_titled("Invalid number.", "Error");
                    return;
                }
                if modal_once.replace(true) {
                    return;
                }
                if let Some(mc) = &modal_ctx {
                    modal_dialog_close(mc);
                }
                let _ = f.hide();
                on_result(spec, true);
            })
        });
    }
    {
        // Drawn caption X — same semantics as the native close path:
        // C# PromptForm has no CancelButton, so X is a Cancel that still
        // yields the form values to playback callers.
        let weak = form.as_weak();
        let on_result = on_result.clone();
        let modal_ctx = modal_ctx.clone();
        let modal_once = modal_once.clone();
        form.on_dismissed(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if modal_once.replace(true) {
                    return;
                }
                if let Some(mc) = &modal_ctx {
                    modal_dialog_close(mc);
                }
                let Some(f) = weak.upgrade() else {
                    return;
                };
                if respond_on_close {
                    let spec =
                        dialogs_misc::prompt_spec_from_form(&f, zero_is_sentinel);
                    let _ = f.hide();
                    on_result(spec, false);
                } else {
                    let _ = f.hide();
                }
            })
        });
    }
    // C# PromptForm defaults to CenterScreen + TopMost + taskbar entry;
    // only `MainForm.Find` overrides StartPosition to CenterParent.
    if let Err(e) = show_placed(&form, center_screen, DialogChromePick::Taskbar) {
        // Claim before replying so no queued event can answer twice.
        modal_once.set(true);
        report_dialog_failure("show prompt dialog", &e);
        // Same hang guard as the `PromptForm::new` failure above: no
        // window means no OK/close event will ever fire `on_result`.
        let spec = dialogs_misc::prompt_spec_from_form(&form, zero_is_sentinel);
        on_result.as_ref()(spec, false);
    } else {
        // `ActiveControl` = numericUpDown1 (Integer) / textBox1 (String*).
        form.invoke_focus_primary();
        // `modal_dialog_open` runs LAST — `modal_ctx` is `None` for the
        // playback prompts whose owner is the hidden PlaybackForm.
        if let Some(mc) = &modal_ctx {
            modal_dialog_open(mc);
        }
    }
}

/// `edit.find` — `FindCommand` string prompt -> `AppState::find`.
fn open_find_prompt(ctx: &ShellCtx) {
    let ctx = ctx.clone();
    let modal_ctx = Some(ctx.clone());
    // Prefill the previous query (selected): Enter advances to the
    // next match, typing replaces it with a fresh query.
    let query = ctx.state.borrow().find_query().to_string();
    show_prompt_form(
        &dialogs_misc::PromptSpec::for_find(&query),
        false,
        false,
        modal_ctx,
        move |spec, ok| {
            if ok {
                let found = ctx.state.borrow_mut().find(&spec.string_result());
                // `Find` calls `listCommands.EnsureVisible` (:1224).
                if let Some(idx) = found {
                    ctx.state.borrow_mut().request_ensure_visible(idx);
                }
                ctx.refresh.set(true);
            }
        },
    );
}

/// `edit.bulk-delays` — `BulkEditTimeoutsForm` -> `bulk_set_delays`.
fn open_bulk_timeouts_dialog(ctx: &ShellCtx) {
    let form = match BulkEditTimeoutsForm::new() {
        Ok(f) => f,
        Err(e) => {
            report_dialog_failure("create bulk-timeouts dialog", &e);
            return;
        }
    };
    crate::bind_chrome_dark!(form);
    // Once-guard (see Settings): claimed only on close, so the
    // invalid-number OK retry stays live.
    let close_claimed = Rc::new(Cell::new(false));
    dialogs_misc::apply_bulk_draft_to_form(
        &dialogs_misc::BulkTimeoutsDraft {
            mode: 0,
            milliseconds: 0,
            milliseconds_text: "0".into(),
        },
        &form,
    );
    {
        let weak = form.as_weak();
        let ctx2 = ctx.clone();
        let claimed_ok = close_claimed.clone();
        form.on_ok(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if claimed_ok.get() {
                    return;
                }
                let Some(f) = weak.upgrade() else {
                    return;
                };
                // OK always closes the sheet — a panic reading the draft
                // must not latch `modal_dialogs_open`: release the count
                // + hide BEFORE re-raising so `guard_dialog_action`
                // still reports the fault.
                let draft = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let draft = dialogs_misc::bulk_draft_from_form(&f);
                    // U2: invalid text rejects — applying the stale
                    // value here would reset delays destructively.
                    draft.validated_result()
                }));
                let (mode, value) = match draft {
                    Ok(Some(v)) => v,
                    Ok(None) => {
                        notify_user_titled("Invalid number in \"Milliseconds\".", "Error");
                        return;
                    }
                    Err(payload) => {
                        claimed_ok.set(true);
                        modal_dialog_close(&ctx2);
                        let _ = f.hide();
                        std::panic::resume_unwind(payload);
                    }
                };
                claimed_ok.set(true);
                modal_dialog_close(&ctx2);
                let _ = f.hide();
                ctx2.state.borrow_mut().bulk_set_delays(mode, value);
                post_dialog(&ctx2);
            })
        });
    }
    {
        let weak = form.as_weak();
        let ctx3 = ctx.clone();
        let claimed_cancel = close_claimed.clone();
        form.on_cancel(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if !claim_once(&claimed_cancel) {
                    return;
                }
                if let Some(f) = weak.upgrade() {
                    modal_dialog_close(&ctx3);
                    let _ = f.hide();
                }
            })
        });
    }
    {
        // Native caption close bypasses the drawn-X `cancel` callback.
        let ctx4 = ctx.clone();
        let claimed_x = close_claimed.clone();
        form.window().on_close_requested(move || {
            crate::dialog_shell::guard_dialog_action_close(|| {
                if claim_once(&claimed_x) {
                    modal_dialog_close(&ctx4);
                }
                slint::CloseRequestResponse::HideWindow
            })
        });
    }
    if let Err(e) = show_placed(&form, false, DialogChromePick::Taskbar) {
        report_dialog_failure("show bulk-timeouts dialog", &e);
    } else {
        // `ActiveControl` = ntbMilliseconds. `modal_dialog_open` LAST.
        form.invoke_focus_primary();
        modal_dialog_open(ctx);
    }
}

/// `PromptInteger` — bulk X/Y delta or "Play X times".
fn open_integer_prompt(ctx: &ShellCtx, prompt: IntegerPrompt) {
    match prompt {
        IntegerPrompt::BulkCoordDelta { is_x } => {
            let spec = dialogs_misc::PromptSpec::for_bulk_coord_delta(is_x);
            let ctx = ctx.clone();
            let modal_ctx = Some(ctx.clone());
            show_prompt_form(&spec, false, true, modal_ctx, move |spec, ok| {
                if ok {
                    ctx.state
                        .borrow_mut()
                        .bulk_shift_coords(is_x, spec.int_result());
                    // In-place command mutation — same `Arc`s, so the
                    // row fingerprint can't see it (zau fast path).
                    ctx.rows_stale.set(true);
                    ctx.refresh.set(true);
                }
            });
        }
        IntegerPrompt::PlayCount => {
            // C# playXTimesToolStripMenuItem_Click calls ReplayAll()
            // unconditionally: cancelling the prompt still plays with the
            // previous NumberOfPlaybacks (only OK stores _tmpXTimesPlayback
            // + the new count).
            let spec = dialogs_misc::PromptSpec::for_play_count();
            let ctx2 = ctx.clone();
            let modal_ctx = Some(ctx.clone());
            show_prompt_form(&spec, true, true, modal_ctx, move |spec, ok| {
                let outcome = if ok {
                    ctx2.state.borrow_mut().play_x_times(spec.int_result())
                } else {
                    ctx2.state.borrow_mut().play_all()
                };
                handle_menu_outcome(&ctx2, outcome, "play.x-times");
            });
        }
    }
}

/// `Program.Main` catch-all: `new ExceptionForm { ExceptionText =
/// ex.ToString() }.ShowDialog()` — CenterScreen + taskbar entry. Called
/// from `main` after a panic escapes `run_ui`; runs its own event loop
/// until the dialog closes (the specified path then exits the process).
/// Shared builder for the specified `ExceptionForm` path: creates the form,
/// wires copy-details/close handlers and shows it centered on screen.
/// The returned handle may be dropped — a shown Slint window stays
/// alive on its own (same as every other dialog here).
fn build_exception_dialog(text: &str) -> Option<ExceptionForm> {
    let form = match ExceptionForm::new() {
        Ok(f) => f,
        Err(e) => {
            // Last-resort surface: the ExceptionForm itself could not
            // be created (backend dead), so show the original text in
            // a native box instead of exiting silently.
            let error = bounded_error_line(&e);
            openrecorder_engine::err_line!("openrecorder: cannot create exception dialog: {error}");
            message_dialog()
                .set_title("Error")
                .set_description(format!(
                    "{text}\n\n(Could not show the exception dialog: {error})"
                ))
                .set_level(rfd::MessageLevel::Warning)
                .show();
            return None;
        }
    };
    crate::bind_chrome_dark!(form);
    dialogs_misc::apply_exception_to_form(&form, text);
    {
        let weak = form.as_weak();
        let text = text.to_string();
        form.on_copy_details(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                let Some(f) = weak.upgrade() else {
                    return;
                };
                let host = openrecorder_engine::create_host();
                if dialogs_misc::exception_copy_details(&*host, &text) {
                    f.set_copy_enabled(false);
                } else {
                    // Write never landed (another application may be
                    // holding the clipboard): keep btnCopy enabled so
                    // the user can retry instead of believing the
                    // details were copied.
                    openrecorder_engine::err_line!(
                        "openrecorder: could not copy exception details: \
                         the clipboard could not be updated"
                    );
                }
            })
        });
    }
    {
        let weak = form.as_weak();
        form.on_closed(move || {
            crate::dialog_shell::guard_dialog_action(|| {
                if weak.upgrade().is_some() {
                    let _ = slint::quit_event_loop();
                }
            })
        });
    }
    {
        let weak = form.as_weak();
        form.window().on_close_requested(move || {
            crate::dialog_shell::guard_dialog_action_close(|| {
                if weak.upgrade().is_some() {
                    let _ = slint::quit_event_loop();
                }
                slint::CloseRequestResponse::HideWindow
            })
        });
    }
    if let Err(e) = show_placed(&form, true, DialogChromePick::Taskbar) {
        let error = bounded_error_line(&e);
        openrecorder_engine::err_line!("openrecorder: cannot show exception dialog: {error}");
        message_dialog()
            .set_title("Error")
            .set_description(format!(
                "{text}\n\n(Could not show the exception dialog: {error})"
            ))
            .set_level(rfd::MessageLevel::Warning)
            .show();
        return None;
    }
    // `ActiveControl` = txException.
    form.invoke_focus_primary();
    Some(form)
}

/// Post-mortem variant for callers OUTSIDE the event loop (the
/// `catch_unwind` net in `main`): shows `ExceptionForm` and runs a
/// dedicated event loop until it closes — the specified
/// `ExceptionForm.ShowDialog(ex.ToString())` block.
pub fn show_exception_dialog(text: &str) {
    if build_exception_dialog(text).is_none() {
        // Already surfaced by the native-box fallback in the builder.
        return;
    }
    let _ = slint::run_event_loop();
}

/// In-loop variant for callers already inside `run_event_loop` (the
/// launcher's `on_fatal` marshalled via `invoke_from_event_loop`):
/// shows the same dialog WITHOUT a nested loop — closing it quits the
/// main loop so the process exits like C#'s `ExceptionForm` + return.
pub fn show_exception_dialog_in_loop(text: &str) {
    let _ = build_exception_dialog(text);
}

// ===========================================================================
// Playback UiRequests
// ===========================================================================

/// Report a caught dialog-callback panic through the ExceptionForm —
/// the ExceptionForm path is itself panic-capable, so it gets its own
/// `catch_unwind`.
fn report_dialog_panic(payload: &(dyn std::any::Any + Send)) {
    let text = panic_text(payload);
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        show_exception_dialog_in_loop(&text);
    }));
}

/// Panic boundary for dialog `on_*` callback bodies — same contract as
/// the recorder's `guard_ui_action`: a panic surfaces via the
/// ExceptionForm instead of unwinding through the i-slint trampoline
/// and aborting the process.
pub fn guard_dialog_action(f: impl FnOnce()) {
    if let Err(e) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        report_dialog_panic(&*e);
    }
}

/// [`guard_dialog_action`] for `window().on_close_requested` bodies —
/// the callback must return a [`slint::CloseRequestResponse`]; on panic
/// the window is kept shown (nothing is dismissed on a faulted close).
pub fn guard_dialog_action_close(
    f: impl FnOnce() -> slint::CloseRequestResponse,
) -> slint::CloseRequestResponse {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(r) => r,
        Err(e) => {
            report_dialog_panic(&*e);
            slint::CloseRequestResponse::KeepWindowShown
        }
    }
}

/// Run a caller-supplied UI action under `catch_unwind` — a panic
/// inside a Slint callback/tick would unwind through the i-slint
/// trampoline and abort the process; surface it via the ExceptionForm
/// instead, matching the top-level net's contract.
fn run_ui_action(action: Box<dyn FnOnce() + Send>) {
    if let Err(e) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(action)) {
        show_exception_dialog_in_loop(&panic_text(&*e));
    }
}

/// Drain `PlaybackHost` requests with real dialogs where a Slint form
/// exists: `ConfirmYesNo` -> rfd Yes/No, `PromptString`/`PromptInt` ->
/// `PromptForm` in string/integer mode (the specified `PlaybackForm.Prompt*`
/// helpers both show `PromptForm`). `ShowMessage` -> the specified
/// `TopMostMessageBox` modal (caption `"Message"`, OK, Information icon,
/// blocks playback until dismissed), `RunOnUiThread` runs inline (the
/// drain already runs on the UI thread).
pub fn service_ui_request(ctx: &ShellCtx, req: UiRequest) {
    match req {
        UiRequest::ShowMessage(text) => {
            message_dialog()
                .set_title("Message")
                .set_description(&text)
                .set_level(rfd::MessageLevel::Info)
                .show();
        }
        UiRequest::ShowMessageTitled { text, title } => {
            message_dialog()
                .set_title(&title)
                .set_description(&text)
                .set_level(rfd::MessageLevel::Info)
                .show();
        }
        UiRequest::ShowMessageTitledModal { text, title, reply } => {
            // Playback-host captioned box: the reply releases the
            // worker only after dismissal (modal contract).
            guarded_reply_rfd(reply, (), || {
                message_dialog()
                    .set_title(&title)
                    .set_description(&text)
                    .set_level(rfd::MessageLevel::Info)
                    .show();
            });
        }
        UiRequest::ShowMessageModal { text, reply } => {
            // Blocks the UI thread until dismissed; the reply releases
            // the playback worker — the modal contract. Windows shows
            // the native `MessageBoxW` (caption "Message", Information
            // icon, `MB_DEFAULT_DESKTOP_ONLY`); elsewhere rfd.
            guarded_reply_rfd(reply, (), || {
                message_box_command_dialog(&text);
            });
        }
        UiRequest::RunOnUiThread(action) => run_ui_action(action),
        // Replace-mode overwrite prompt reached via the RECORD
        // hotkey — same Yes/No as the menu path. The generation
        // re-check drops a press queued before a modal suspend
        // (Settings/edit/Welcome) tore the arming down, and a request
        // `start_record` already resolved inline: the prompt must
        // not stack behind the dialog or overwrite a document that
        // changed there.
        UiRequest::ConfirmRecordOverwrite { gen } => {
            if ctx.recorder.record_confirm_request_live(gen) {
                // A panic in the rfd prompt must not leave
                // `pending_record_confirm` latched — the outer drain
                // catch (main.rs) only shows the ExceptionForm, so the
                // stale confirm would swallow the next record attempt.
                // Cancel is the safe answer for a faulted prompt.
                let answer = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    confirm_yes_no_titled(RECORD_OVERWRITE_MESSAGE, "Confirmation")
                }));
                match answer {
                    Ok(true) => {
                        ctx.recorder.confirm_record_start();
                    }
                    Ok(false) => {
                        ctx.recorder.cancel_record_start();
                    }
                    Err(e) => {
                        ctx.recorder.cancel_record_start();
                        report_dialog_panic(&*e);
                    }
                }
            }
        }
        // `ReplayCurrent()`: `Skip(SelectedItems[0].Index)` then play
        // that one command (`PlaybackModes.Current`). An empty selection
        // still runs `OnPlaybackBarClosed(0)` -> selects row 0.
        UiRequest::StepPlayback { gen } => {
            let sel = ctx.state.borrow().selection().to_vec();
            // `play_at_cursor` covers both arms: a valid selection plays
            // that one command; an empty one runs C#'s degenerate
            // `Finished(0)` playback (strip flashes, selects row 0).
            // The generation re-check drops a press queued before a
            // modal suspend tore the arming down — it must not play
            // behind the dialog that opened after the press.
            ctx.recorder.play_at_cursor_from_step_request(gen, &sel);
        }
        UiRequest::ConfirmYesNo { text, reply } => {
            // `IfMessageCommand` -> `TopMostMessageBox(text, form,
            // "Question", YesNo, Question)`.
            guarded_reply_rfd(reply, false, || {
                native_message_box(
                    "Question",
                    &text,
                    NativeMessageIcon::Question,
                    NativeMessageButtons::YesNo,
                ) == NativeMessageResult::Yes
            });
        }
        UiRequest::PromptString {
            text,
            multiline,
            reply,
        } => {
            let spec = dialogs_misc::PromptSpec::for_playback_string(&text, multiline);
            guarded_reply_prompt(&spec, reply, String::new(), |spec| spec.string_result());
        }
        UiRequest::PromptInt {
            text,
            default_value,
            reply,
        } => {
            let spec = dialogs_misc::PromptSpec::for_playback_int(&text, default_value);
            guarded_reply_prompt(&spec, reply, default_value, |spec| spec.int_result());
        }
        // Launcher-only — the recorder's host callback updates its own
        // strip state directly and never queues this.
        UiRequest::PlaybackWaitUser { .. } => {}
        UiRequest::HandoffFinished { elevated, success } => {
            finish_handoff(ctx, elevated, success);
        }
    }
}

/// `PlaybackForm.PromptString`/`PromptInt` — the playback worker blocks
/// on `rx.recv()`, so EVERY failure path must still send an answer.
/// `show_prompt_form` already replies on its own `Err` paths; this
/// guard additionally covers a panic mid-open (the caller's
/// `catch_unwind` would otherwise drop `reply` unanswered and wedge
/// `playing` with the hotkeys never re-armed). `fallback` is the same
/// answer a never-shown prompt yields — empty string / the int default.
fn guarded_reply_prompt<T: Clone + 'static>(
    spec: &dialogs_misc::PromptSpec,
    reply: std::sync::mpsc::Sender<T>,
    fallback: T,
    result: impl Fn(dialogs_misc::PromptSpec) -> T + 'static,
) {
    let fallback_reply = reply.clone();
    // The `on_result` send must survive a panic inside `result(spec)`
    // too — `show_prompt_form` hides the window BEFORE invoking
    // `on_result`, so a fault there would skip the send and wedge the
    // playback worker on `rx.recv()` forever. `int_result`/
    // `string_result` can't realistically panic, but the guard costs
    // nothing (the `fallback` is `Clone` — String / i32 callers).
    // `on_result` is `Fn` (callable on every close path), so the
    // fallback travels in an `Arc` and is cloned per send.
    let inner_fallback = std::sync::Arc::new(fallback.clone());
    let inner_fallback_reply = reply.clone();
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        show_prompt_form(
            spec,
            true,
            true,
            // Playback prompts are owned by the hidden PlaybackForm —
            // `transport_live` already blocks the main window's
            // dispatch, so no modal count.
            None,
            move |spec, _ok| match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                result(spec)
            })) {
                Ok(answer) => {
                    let _ = reply.send(answer);
                }
                Err(e) => {
                    report_dialog_panic(&*e);
                    let _ = inner_fallback_reply.send((*inner_fallback).clone());
                }
            },
        );
    }));
    if let Err(e) = panicked {
        report_dialog_panic(&*e);
        let _ = fallback_reply.send(fallback);
    }
}

/// Same wedge guard as [`guarded_reply_prompt`] for the rfd message /
/// Yes-No replies: if dialog construction or `show()` panics, the
/// caller's `catch_unwind` would drop `reply` unanswered and the
/// playback worker would block on `recv()` forever. `fallback` is the
/// answer a dismissed dialog yields — `()` / `false`.
fn guarded_reply_rfd<T: 'static>(
    reply: std::sync::mpsc::Sender<T>,
    fallback: T,
    show: impl FnOnce() -> T,
) {
    let fallback_reply = reply.clone();
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(show));
    match panicked {
        Ok(answer) => {
            let _ = reply.send(answer);
        }
        Err(e) => {
            report_dialog_panic(&*e);
            let _ = fallback_reply.send(fallback);
        }
    }
}

/// Service a playback [`UiRequest`] WITHOUT a recorder [`ShellCtx`] — used
/// by the Macro Launcher binary, whose `PlaybackForm` supplies the same
/// `IPlaybackHost` dialogs but has no command list / recorder state.
/// `StepPlayback` is recorder-only and ignored here (the launcher exposes
/// no step-by-step control).
pub fn service_playback_ui_request(req: UiRequest) {
    match req {
        UiRequest::ShowMessage(text) => {
            message_dialog()
                .set_title("Message")
                .set_description(&text)
                .set_level(rfd::MessageLevel::Info)
                .show();
        }
        UiRequest::ShowMessageTitled { text, title } => {
            message_dialog()
                .set_title(&title)
                .set_description(&text)
                .set_level(rfd::MessageLevel::Info)
                .show();
        }
        UiRequest::ShowMessageTitledModal { text, title, reply } => {
            guarded_reply_rfd(reply, (), || {
                message_dialog()
                    .set_title(&title)
                    .set_description(&text)
                    .set_level(rfd::MessageLevel::Info)
                    .show();
            });
        }
        UiRequest::ShowMessageModal { text, reply } => {
            guarded_reply_rfd(reply, (), || {
                message_box_command_dialog(&text);
            });
        }
        UiRequest::RunOnUiThread(action) => run_ui_action(action),
        // Recorder-only requests — the launcher has no command list
        // and no restart-as-admin / bind-hotkeys handoff.
        UiRequest::ConfirmRecordOverwrite { .. }
        | UiRequest::StepPlayback { .. }
        | UiRequest::HandoffFinished { .. } => {}
        // The recorder applies WAIT FOR USER strip state inside the host
        // callback; this variant is launcher-only.
        UiRequest::PlaybackWaitUser { .. } => {}
        UiRequest::ConfirmYesNo { text, reply } => {
            guarded_reply_rfd(reply, false, || {
                native_message_box(
                    "Question",
                    &text,
                    NativeMessageIcon::Question,
                    NativeMessageButtons::YesNo,
                ) == NativeMessageResult::Yes
            });
        }
        UiRequest::PromptString {
            text,
            multiline,
            reply,
        } => {
            let spec = dialogs_misc::PromptSpec::for_playback_string(&text, multiline);
            guarded_reply_prompt(&spec, reply, String::new(), |spec| spec.string_result());
        }
        UiRequest::PromptInt {
            text,
            default_value,
            reply,
        } => {
            let spec = dialogs_misc::PromptSpec::for_playback_int(&text, default_value);
            guarded_reply_prompt(&spec, reply, default_value, |spec| spec.int_result());
        }
    }
}

// ===========================================================================
// MenuOutcome dispatch
// ===========================================================================

/// Handle a [`MenuOutcome`] — the single entry point `main.rs` calls for
/// `menu-action`, `toolbar-action`, forwarded `ShowMe` requests and
/// scheduler auto-open. Recurses for chained outcomes.
pub fn handle_menu_outcome(ctx: &ShellCtx, outcome: MenuOutcome, _action: &str) {
    // A panic mid-outcome (e.g. inside dialog construction after
    // `pending_dialog` was set and the main hotkeys were dropped for
    // a modal suspend) would otherwise leave every later edit/insert
    // refused and the hotkeys dead until restart — `guard_ui_action`
    // only shows the ExceptionForm. Recover the pending dialog through
    // the Cancel path and restore the mains, then re-panic so the
    // ExceptionForm still surfaces the fault.
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        handle_menu_outcome_inner(ctx, outcome, _action);
    }));
    if let Err(payload) = result {
        // Recovery itself must not panic — a second fault would mask
        // the specified behaviour payload. `cancel_dialog` drops any pending
        // edit/insert through the real Cancel path; `cancel_record_start`
        // clears a latched record-overwrite confirm whose prompt never
        // answered; `resume_main_hotkeys` re-arms mains dropped by ANY
        // modal suspend — `pending_dialog_is_edit` alone misses the
        // Settings dialog, a MiscDialog that never sets
        // `pending_dialog`. `post_dialog` then runs the same
        // collection sync + refresh a normal dialog close does, so a
        // cancelled Insert's phantom row can't linger in the recorder
        // collection (still playable via the PLAY hotkey).
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = ctx.state.borrow_mut().cancel_dialog();
            // A panic inside a counted dialog's open/close path can
            // leave `modal_dialogs_open` latched — zero it so menu/
            // toolbar actions aren't blocked forever (a dialog that
            // closes later saturates at 0 harmlessly).
            ctx.state.borrow_mut().modal_dialogs_reset();
            // Same latch risk for the OS-level owner-disable depth —
            // a faulted dialog path must not leave the main window
            // `EnableWindow(FALSE)` forever.
            owner_disable_reset(ctx);
            ctx.recorder.cancel_record_start();
            resume_main_hotkeys(ctx);
            post_edit_dialog(ctx);
        }));
        std::panic::resume_unwind(payload);
    }
}

fn handle_menu_outcome_inner(ctx: &ShellCtx, outcome: MenuOutcome, _action: &str) {
    match outcome {
        MenuOutcome::Handled => {
            // Keep the recorder's settings clone in step — it persists
            // its own copy via `recorder.save_settings()`, so a stale
            // clone would clobber direct `Settings` writes (toolbar
            // toggles, X-times, CheckForUpdates).
            sync_settings(ctx);
            // `Handled` covers every collection-mutating menu/toolbar/
            // context action (insert placeholder, delete, undo/redo,
            // paste, reorder, bulk ops) — flag the row rebuild even
            // though the `Arc` fingerprint catches most of them, so
            // in-place writes can't slip through (zau fast path).
            ctx.rows_stale.set(true);
            ctx.refresh.set(true);
        }
        MenuOutcome::Unhandled => {}
        MenuOutcome::Notify(msg) => {
            // C# callers use `MessageBox.Show` — a modal box, not a log,
            // with the exact per-site icon (see `NotifyIcon`).
            let icon = match msg.icon {
                NotifyIcon::None => NativeMessageIcon::None,
                NotifyIcon::Warning => NativeMessageIcon::Warning,
                NotifyIcon::Information => NativeMessageIcon::Information,
            };
            native_message_box(
                msg.title.as_deref().unwrap_or(""),
                &msg.text,
                icon,
                NativeMessageButtons::Ok,
            );
            ctx.refresh.set(true);
        }
        MenuOutcome::ConfirmDiscard(payload) => {
            // `ConfirmDiscard` -> "Are you sure? Changes are not
            // saved!" Yes/No; Yes re-dispatches the specified behaviour action.
            if confirm_discard_open() {
                let next = ctx.state.borrow_mut().menu_action_confirmed(&payload);
                handle_menu_outcome(ctx, next, &payload);
            }
        }
        MenuOutcome::PickOpenFile => {
            // `open_file` takes `&Path`: a non-UTF-8 pick (legal on
            // Unix) opens verbatim, like the argv path. Only the
            // error text below renders it lossily, for display.
            if let Some(path) = pick_open_file() {
                // The discard prompt comes after the picker, and
                // only for a pick that can actually load (same
                // probe as the recent-menu gate): prompting first
                // meant No kept the picker from ever opening, and
                // Yes followed by cancelling the picker — or
                // picking an unloadable file — read as a discard
                // that never happened. An unloadable pick falls
                // through to `open_file` so its load error surfaces.
                let needs_prompt = {
                    let state = ctx.state.borrow();
                    state.dirty() && !state.picked_file_cannot_load(&path)
                };
                if needs_prompt && !confirm_discard_open() {
                    ctx.refresh.set(true);
                    return;
                }
                // Bounded escaped line for the error text/log only
                // (see the Welcome recent pick); `open_file` still
                // receives the verbatim `path`.
                let shown_name = crate::file_drop::path_notice_line(&path);
                let outcome = ctx.state.borrow_mut().open_file(&path);
                match outcome {
                    FileOutcome::Loaded { .. } => post_dialog_after_load(ctx),
                    // A picked file that is missing (typed path in the
                    // fallback picker, a directory, deleted between
                    // pick and load) must not be a silent dead click —
                    // same error surface as the recent-list open. The
                    // document is untouched either way.
                    FileOutcome::NotFound => {
                        openrecorder_engine::err_line!(
                            "openrecorder: cannot load {shown_name}: not found"
                        );
                        message_dialog()
                            .set_level(rfd::MessageLevel::Error)
                            .set_description(format!(
                                "Cannot load {shown_name}:\nFile not found. It may have been moved or deleted."
                            ))
                            .show();
                        ctx.refresh.set(true);
                    }
                    FileOutcome::ReadError(e) | FileOutcome::ParseError(e) => {
                        // `ReadCommandsFromFile`/`File.ReadLines`
                        // throws out of `LoadFile` -> unhandled-exception
                        // dialog. This implementation can't reproduce the .NET crash
                        // box; an error dialog is the closest surface.
                        // Bounded error text, as on the Welcome
                        // recent pick: it can embed the picked path
                        // or file content.
                        let error = bounded_display_line(&e);
                        openrecorder_engine::err_line!(
                            "openrecorder: cannot load {shown_name}: {error}"
                        );
                        message_dialog()
                            .set_level(rfd::MessageLevel::Error)
                            .set_description(format!("Cannot load {shown_name}:\n{error}"))
                            .show();
                        ctx.refresh.set(true);
                    }
                }
            }
        }
        MenuOutcome::FileOpenFailed { path, error } => {
            // Same surface as the PickOpenFile read/parse failure —
            // `LoadFile` would crash with an unhandled exception.
            // The recorded path is untrusted display text: bounded
            // escaped line, never verbatim (see Welcome above).
            let shown_path = crate::file_drop::path_notice_line(Path::new(&path));
            // Bounded error text too (see PickOpenFile).
            let error = bounded_display_line(&error);
            openrecorder_engine::err_line!("openrecorder: cannot load {shown_path}: {error}");
            message_dialog()
                .set_level(rfd::MessageLevel::Error)
                .set_description(format!("Cannot load {shown_path}:\n{error}"))
                .show();
            ctx.refresh.set(true);
        }
        MenuOutcome::PickSaveFile => {
            // `save_as_file` takes `&Path`: a non-UTF-8 pick saves
            // under exactly the chosen name, never a U+FFFD-mangled
            // namesake.
            if let Some((path, snapshot)) = pick_save_file() {
                // Bounded escaped line for the log only (see the
                // load/import errors); saving uses verbatim `path`,
                // and the error text is bounded too because save
                // errors embed the target path in their message.
                let shown_save_name = crate::file_drop::path_notice_line(&path);
                // `SaveAS` tail — rewrites `Text` (drops the license
                // suffix) before `SaveFile` writes the bytes. The
                // picker's confirm-time snapshot is honoured, so a
                // target that appeared/changed during the prompt
                // refuses here instead of being clobbered.
                match ctx
                    .state
                    .borrow_mut()
                    .save_as_file_expecting(&path, &snapshot)
                {
                    Ok(()) => post_dialog(ctx),
                    // Reference `SaveFile` catch -> `MessageBox.Show(ex.Message,
                    // "Error")`; the specified behaviour crashes (no try/catch). Surface
                    // the io error instead of only logging it.
                    Err(e) => {
                        let error = bounded_error_line(&e);
                        openrecorder_engine::err_line!(
                            "openrecorder: cannot save {shown_save_name}: {error}"
                        );
                        message_dialog()
                            .set_level(rfd::MessageLevel::Error)
                            .set_title("Error")
                            .set_description(error)
                            .show();
                    }
                }
            }
        }
        MenuOutcome::PickImportFile => {
            // Verbatim `&Path` pick, like PickOpenFile.
            if let Some(path) = pick_open_file() {
                // Bounded escaped line for the error text/log only,
                // as in PickOpenFile; import uses verbatim `path`.
                let shown_name = crate::file_drop::path_notice_line(&path);
                // Snapshot row identities first: if a Replace
                // recording started while the picker was up, only
                // the imported rows may join its merge base.
                let before = document_command_ptrs(&ctx.state);
                let outcome = ctx.state.borrow_mut().import_file(&path);
                match outcome {
                    FileOutcome::Loaded { .. } => post_dialog_after_import(ctx, &before),
                    // Same silent-dead-click fix as PickOpenFile: a
                    // picked import file that is missing surfaces the
                    // not-found error instead of closing quietly.
                    FileOutcome::NotFound => {
                        openrecorder_engine::err_line!(
                            "openrecorder: cannot import {shown_name}: not found"
                        );
                        message_dialog()
                            .set_level(rfd::MessageLevel::Error)
                            .set_description(format!(
                                "Cannot import {shown_name}:\nFile not found. It may have been moved or deleted."
                            ))
                            .show();
                        ctx.refresh.set(true);
                    }
                    FileOutcome::ReadError(e) | FileOutcome::ParseError(e) => {
                        // Bounded error text, as in PickOpenFile.
                        let error = bounded_display_line(&e);
                        openrecorder_engine::err_line!(
                            "openrecorder: cannot import {shown_name}: {error}"
                        );
                        message_dialog()
                            .set_level(rfd::MessageLevel::Error)
                            .set_description(format!("Cannot import {shown_name}:\n{error}"))
                            .show();
                        ctx.refresh.set(true);
                    }
                }
            }
        }
        MenuOutcome::ShowEditDialog {
            index,
            kind,
            dialog_id,
        } => {
            open_edit_dialog(ctx, index, kind, dialog_id);
        }
        MenuOutcome::PromptFind => open_find_prompt(ctx),
        MenuOutcome::ShowBulkTimeouts => open_bulk_timeouts_dialog(ctx),
        MenuOutcome::PromptInteger(prompt) => open_integer_prompt(ctx, prompt),
        MenuOutcome::Play(request) => {
            dispatch_play(ctx, &request);
            sync_transport_live(ctx);
        }
        // Same path as `UiRequest::StepPlayback` — `ReplayCurrent`
        // uses `SelectedItems[0]`; `play_at_cursor` takes the first
        // (lowest) selected index and plays that one command.
        MenuOutcome::PlayStep => {
            let sel = ctx.state.borrow().selection().to_vec();
            ctx.recorder.play_at_cursor(&sel);
            sync_transport_live(ctx);
        }
        MenuOutcome::Record(mode) => {
            // `begin_record_confirmed` already cleared the document
            // for Replace and the caller synced that empty document
            // into the recorder — if the start is refused (tap
            // failure / veto / declined prompt) give the macro back
            // and re-sync, like the hotkey path which never clears
            // before the tap succeeds.
            match start_record(ctx, mode) {
                crate::record_play::RecordStartOutcome::Started => {
                    ctx.state.borrow_mut().commit_record_start();
                }
                crate::record_play::RecordStartOutcome::AlreadyRecording => {
                    // A hotkey session owns the recorder collection —
                    // restore the document but don't sync over the
                    // live session's merge base.
                    ctx.state.borrow_mut().rollback_failed_record_start();
                }
                _ => {
                    ctx.state.borrow_mut().rollback_failed_record_start();
                    sync_recorder_collection(&ctx.state, &ctx.recorder);
                }
            }
            sync_transport_live(ctx);
        }
        MenuOutcome::ConfirmRecordOverwrite(mode) => {
            // "Recording will overwrite your existing macro" — Yes ->
            // `begin_record_confirmed`, No -> stay idle (a No keeps
            // the document). A suspending modal up before the prompt,
            // or opened while it was up, drops the press instead of
            // stacking behind the dialog / overwriting a document
            // that changed there.
            if !ctx.recorder.main_hotkeys_suspended_pub()
                && confirm_yes_no_titled(RECORD_OVERWRITE_MESSAGE, "Confirmation")
                && !ctx.recorder.main_hotkeys_suspended_pub()
            {
                let next = ctx.state.borrow_mut().begin_record_confirmed(mode);
                // The document was just cleared — re-sync so the
                // recorder's collection is empty and `record_start`
                // doesn't raise its own second overwrite prompt.
                sync_recorder_collection(&ctx.state, &ctx.recorder);
                handle_menu_outcome(ctx, next, _action);
            }
        }
        MenuOutcome::ShowMiscDialog(misc) => match misc {
            MiscDialog::Settings => open_settings_dialog(ctx),
            MiscDialog::Schedule => open_schedule_dialog(ctx),
            MiscDialog::HotkeyBind => open_hotkey_bind_dialog(ctx),
            MiscDialog::About => open_about_dialog(ctx),
            MiscDialog::Register => open_register_dialog(ctx),
            MiscDialog::CheckUpdates => open_check_updates_dialog(ctx),
        },
        MenuOutcome::OpenUrl(url) => open_url_reported(&**ctx.recorder.host(), &url),
        MenuOutcome::OpenExternal(path) => {
            // `edit.in-notepad` — spawn a real text editor (the
            // `.mcr` association points back at this app, so the
            // shell-open path would just refocus the recorder);
            // report a failed launch instead of failing silently.
            edit_in_text_editor_reported(&path);
        }
        MenuOutcome::RestartAsAdmin => restart_as_admin(ctx),
        MenuOutcome::LaunchHotkeyLauncher => launch_hotkey_launcher(ctx),
        MenuOutcome::CompileExe => compile_to_exe(ctx),
        MenuOutcome::Exit => {
            // `exitToolStripMenuItem1_Click` -> `Application.Exit()` runs
            // `MainForm_FormClosing`: dirty prompt AND the geometry
            // write-back, same as the OS close path.
            exit_app(ctx);
        }
    }
}

/// `MainForm_FormClosing`: a dirty document
/// gets `"Changes are not saved! Would you like to save your changes?"`
/// (title `"Confirm"`, YesNoCancel, Question icon, default Yes).
/// Yes -> `Save()` then close (unless the write fails — see
/// [`close_may_proceed_after_yes`]); No -> close without saving;
/// Cancel -> abort the close. Shared by `file.exit` and the macOS
/// `windowShouldClose:` guard so both quit paths behave identically.
/// Returns `true` when the app may exit.
pub fn confirm_app_close(ctx: &ShellCtx) -> bool {
    if !ctx.state.borrow().dirty() {
        return true;
    }
    // `MessageBoxIcon.Question` (32) + `MessageBoxDefaultButton`
    // `.Button1` (Yes) — exact on Windows via `MessageBoxW`
    // (`MB_DEFBUTTON1` is 0); off Windows rfd has no Question level,
    // and Yes stays first/default there too, matching Button1 (the
    // macOS No-first swap only applies to `Second` prompts).
    let choice = native_message_box(
        "Confirm",
        "Changes are not saved! Would you like to save your changes?",
        NativeMessageIcon::Question,
        NativeMessageButtons::YesNoCancel,
    );
    match choice {
        NativeMessageResult::Yes => close_may_proceed_after_yes(save_for_close(ctx)),
        NativeMessageResult::No => true,
        _ => false, // Cancel — FormClosing sets e.Cancel = true.
    }
}

/// Outcome of the `Save()` inside `FormClosing`'s Yes branch.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SaveForClose {
    /// Written (or nothing to write).
    Saved,
    /// Untitled SaveAs picker cancelled — the user asked to save and
    /// then backed out of choosing where, so the close is aborted
    /// and the document stays open untouched.
    PickerCancelled,
    /// A write was attempted and failed (error already surfaced).
    Failed,
}

/// Whether the close may proceed after the Yes branch's `Save()`.
/// Only a completed save may: a failed write keeps the app open
/// (the error was surfaced; exiting would lose the changes the
/// user just tried to keep), and so does a cancelled Save-As
/// picker — Yes meant "save my changes", so backing out of the
/// picker cannot silently become "discard them and exit". The
/// user can close again and pick No to discard deliberately.
fn close_may_proceed_after_yes(outcome: SaveForClose) -> bool {
    outcome == SaveForClose::Saved
}

/// `Save()` inside `FormClosing`: named file writes directly;
/// Untitled + non-empty raises SaveAs (a cancelled picker aborts
/// the close — see [`close_may_proceed_after_yes`]);
/// Untitled + empty is a no-op.
fn save_for_close(ctx: &ShellCtx) -> SaveForClose {
    let (named, empty) = {
        let state = ctx.state.borrow();
        (
            state.file_path().map(Path::to_path_buf),
            state.collection().is_empty(),
        )
    };
    if let Some(path) = named {
        // `SaveFile` has no try/catch — an IO error is an unhandled
        // FormClosing exception (process death, H1 class). Surface the
        // same "Error" dialog the manual save path uses instead of
        // silently losing the write.
        if let Err(e) = ctx.state.borrow_mut().save_file(&path) {
            // Bounded escaped path + error (see PickSaveFile): the
            // recorded path is untrusted display text.
            let error = bounded_error_line(&e);
            openrecorder_engine::err_line!(
                "openrecorder: cannot save {}: {error}",
                crate::file_drop::path_notice_line(&path)
            );
            message_dialog()
                .set_level(rfd::MessageLevel::Error)
                .set_title("Error")
                .set_description(error)
                .show();
            return SaveForClose::Failed;
        }
        SaveForClose::Saved
    } else if !empty {
        // Untitled `Save()` routes through `SaveAS` — the picked
        // path rewrites `Text`, dropping the license suffix. The
        // pick is verbatim (`&Path`), non-UTF-8 included; only an
        // actual picker cancel reaches `PickerCancelled`, which
        // aborts the close with the document intact.
        match pick_save_file() {
            None => SaveForClose::PickerCancelled,
            Some((path, snapshot)) => {
                if let Err(e) = ctx
                    .state
                    .borrow_mut()
                    .save_as_file_expecting(&path, &snapshot)
                {
                    let error = bounded_error_line(&e);
                    openrecorder_engine::err_line!(
                        "openrecorder: cannot save {}: {error}",
                        crate::file_drop::path_notice_line(&path)
                    );
                    message_dialog()
                        .set_level(rfd::MessageLevel::Error)
                        .set_title("Error")
                        .set_description(error)
                        .show();
                    return SaveForClose::Failed;
                }
                SaveForClose::Saved
            }
        }
    } else {
        SaveForClose::Saved
    }
}

/// `Settings.WindowTop`/`WindowLeft` getter clamps any stored `<0`
/// to 0 — but this implementation encodes "never stored" as a `-1` sentinel that
/// is omitted on save (`settings_to_json_map` drops `Window* == -1`),
/// so a real window position of exactly `-1` would be dropped and
/// reload centred instead of clamping to 0 (internal notes W9 residual).
/// Rewrite exactly `-1` to `0` at save time — the exact value the specified
/// getter yields for it — so the position round-trips. Every other
/// value (including other negatives) passes through raw and clamps at
/// apply time (`csharp_window_origin`) like the specified getter.
fn clamp_saved_window_origin(value: i32) -> i32 {
    if value == -1 {
        0
    } else {
        value
    }
}

/// `MainForm_FormClosing` tail: `StartMaximized`
/// reflects `WindowState == Maximized`; otherwise `Top`/`Left`/`Width`/
/// `Height` are written back. C# stores them in the registry — this implementation
/// persists through the JSON settings store like every other setting.
/// `component_maximized` is the Slint-side `window-maximized` flag —
/// `window.is_maximized()` is unreliable on borderless NSWindows, so
/// every caller ORs it with the flag its maximize paths keep in sync
/// (same pattern as `main.rs` caption toggles / `strips.rs`).

/// Geometry write-back decision for [`save_window_geometry`]:
/// `geometry` is `(left, top, width, height)` in stored logical
/// units, `None` when maximized (the maximized frame is not a
/// restore rect). Maximized records only the flag; a normal close
/// records the rect and clears the flag. A minimized close (taskbar
/// or tray exit) records nothing: the minimized frame is not a
/// restore rect either — on Windows it sits at (-32000, -32000)
/// with a caption-sized rect, so writing it back would make the
/// next launch open a tiny window clamped to (0, 0) instead of
/// where the user left it. The stored rect and flag survive, which
/// also keeps `start_maximized` when the window was minimized from
/// maximized but the component flag was lost.
fn apply_window_geometry_writeback(
    settings: &mut eng::Settings,
    maximized: bool,
    minimized: bool,
    geometry: Option<(i32, i32, i32, i32)>,
) {
    if minimized && !maximized {
        return;
    }
    if let Some((left, top, width, height)) = geometry {
        settings.window_left = left;
        settings.window_top = top;
        settings.window_width = width;
        settings.window_height = height;
    }
    settings.start_maximized = maximized;
}

pub fn save_window_geometry(ctx: &ShellCtx, window: &slint::Window, component_maximized: bool) {
    let mut state = ctx.state.borrow_mut();
    let mut settings = state.settings().clone();
    let sf = window.scale_factor();
    let pos = window.position();
    let size = window.size();
    // `FormClosing`: `StartMaximized` reflects `WindowState ==
    // Maximized`; the Top/Left/Width/Height write-back only happens in
    // the else branch. With native chrome `is_maximized()` is the real
    // OS state and `position()`/`size()` are outer-origin/client-size —
    // C# Width/Height are outer dims, so add the frame extras back,
    // including the emulated Windows non-client frame our borderless
    // window does not have (`WIN_FRAME_EMU`, see `apply_startup_geometry`).
    let maximized = component_maximized || window.is_maximized();
    let minimized = window.is_minimized() || crate::strips::native_window_minimized(window);
    let geometry = if maximized || minimized {
        None
    } else {
        let (ex, ey) = crate::strips::native_frame_extra(window);
        let (emu_w, emu_h) = crate::strips::WIN_FRAME_EMU;
        Some((
            clamp_saved_window_origin((pos.x as f32 / sf) as i32),
            clamp_saved_window_origin((pos.y as f32 / sf) as i32),
            ((size.width as f32 + ex) / sf + emu_w) as i32,
            (((size.height as f32 + ey) / sf) + emu_h).max(1.0) as i32,
        ))
    };
    apply_window_geometry_writeback(&mut settings, maximized, minimized, geometry);
    // Write back into the live state too — a later `save_settings()`
    // from another path must not clobber the geometry with the stale
    // in-memory copy.
    *state.settings_mut() = settings.clone();
    drop(state);
    if let Err(e) = eng::save_settings(&settings) {
        openrecorder_engine::err_line!(
            "openrecorder: cannot persist window geometry: {}",
            bounded_error_line(&e)
        );
    }
}

/// Programmatic exit (`file.exit`, register-`Ok`, hotkey-launcher
/// hand-off, startup-gate close): `Application.Exit()` runs
/// `MainForm_FormClosing`, so route through [`close_app`] whenever the
/// main window is alive. The dead-weak fallback applies the same
/// pending-dialog gate as `close_app` — without it a quit could kill a
/// pending edit dialog and serialize its uncommitted insert row, which
/// the specified modal owner-disable made unreachable (AD12).
/// Returns whether the exit actually initiated — `false` when a
/// pending dialog or a dirty-prompt Cancel refused it (U4: callers
/// that pre-released modal state for the attempt must restore it).
fn exit_app(ctx: &ShellCtx) -> bool {
    match ctx.window.upgrade() {
        Some(w) => close_app(ctx, w.window(), ctx.autoclose),
        None => {
            if !ctx.state.borrow_mut().pending_dialog_blocks() && confirm_app_close(ctx) {
                let _ = slint::quit_event_loop();
                true
            } else {
                false
            }
        }
    }
}

/// The accepted-close tail shared by `file.exit`, the OS
/// `on_close_requested` paths and the playback-finished autoclose
/// `WM_CLOSE` (`frmPlay_PlaybackFinished` posts message 16, which runs
/// `FormClosing` — dirty prompt + geometry save + exit). `autoclose`
/// is `_bAutoClose`: geometry persists only for `args==1 || !_bAutoClose`.
/// Returns `true` when the app may exit.
pub fn close_app(ctx: &ShellCtx, window: &slint::Window, autoclose: bool) -> bool {
    // C# edit/insert dialogs are `ShowDialog` — the owner is disabled,
    // so the OS close (caption X / Cmd+Q / Alt+F4) cannot fire while
    // one is pending. The Slint dialogs are modeless; gate here so a
    // close can't kill the pending dialog and its uncommitted edit.
    if ctx.state.borrow_mut().pending_dialog_blocks() {
        return false;
    }
    if !confirm_app_close(ctx) {
        return false;
    }
    if std::env::args_os().count() == 1 || !autoclose {
        // `is_maximized()` is unreliable on borderless NSWindows — OR it
        // with the Slint-side `window-maximized` flag. `ctx.window` is
        // the `MainWindow` weak and `close_app` only ever persists the
        // main window's geometry (`MainForm_FormClosing`), so the flag
        // is read straight from the component; a dead weak falls back
        // to the OS query alone.
        let component_maximized = ctx
            .window
            .upgrade()
            .map(|w| w.get_window_maximized())
            .unwrap_or(false);
        save_window_geometry(ctx, window, component_maximized);
    }
    let _ = slint::quit_event_loop();
    true
}

/// Synchronously refresh `AppState::transport_live` after a transport
/// outcome — the 50ms app tick (`main.rs`) would otherwise leave a
/// window where menu mutations stay reachable while playback/recording
/// owns the document. Uses the same formula as the tick.
fn sync_transport_live(ctx: &ShellCtx) {
    let live = ctx.recorder.is_playing()
        || ctx.recorder.is_recording()
        || !ctx.recorder.main_window_visible();
    ctx.state.borrow_mut().set_transport_live(live);
}

/// `MenuOutcome::Play` -> the matching `RecorderApp::play_*` entry.
/// `PlayRequest` carries only the sliced command list, so the variant
/// is recovered by comparing `Arc` identities against the document
/// collection (the slices share the same `SharedCommand`s).
fn dispatch_play(ctx: &ShellCtx, request: &PlayRequest) {
    // X-times / settings mutations live on `AppState`; keep the
    // recorder's copy in step before playback reads it.
    sync_settings(ctx);
    if request.commands.is_empty() {
        // `Replay()` still opens the PlaybackForm on an empty
        // `cmdCollection`: the strip flashes "Stopped." and only
        // autoclose modes (Current / HidePlayWnd / autoplay) close it
        // immediately — the finish tail runs on strip Close.
        ctx.recorder
            .play_empty_slice(request.start_index, request.is_current);
        return;
    }

    let coll = ctx.state.borrow().collection().commands().to_vec();
    let same = |a: &SharedCommand, b: &SharedCommand| Arc::ptr_eq(a, b);

    if request.is_current {
        if let Some(i) = coll.iter().position(|c| same(c, &request.commands[0])) {
            ctx.recorder.play_at_cursor(&[i]);
        }
        return;
    }
    // Whole list -> Play All (PlayThenRecord rides the same request with
    // its flag set -> `PlayMode::PlayAllThenRecord`, which chains into
    // Append recording on finish like `AutoCloseAfterPlayback`).
    if coll.len() == request.commands.len()
        && coll.iter().zip(&request.commands).all(|(a, b)| same(a, b))
    {
        if request.play_then_record {
            ctx.recorder.play_all_then_record();
        } else {
            ctx.recorder.play_all();
        }
        return;
    }
    // Suffix -> Play From Cursor.
    if request.commands.len() < coll.len() {
        let start = coll.len() - request.commands.len();
        if coll[start..]
            .iter()
            .zip(&request.commands)
            .all(|(a, b)| same(a, b))
        {
            ctx.recorder.play_from_cursor(&[start]);
            return;
        }
        // Prefix -> Play To Cursor.
        if coll[..request.commands.len()]
            .iter()
            .zip(&request.commands)
            .all(|(a, b)| same(a, b))
        {
            ctx.recorder.play_to_cursor(&[request.commands.len() - 1]);
            return;
        }
    }
    // Arbitrary subset -> Play Selection (indices recovered by identity).
    let indices: Vec<usize> = request
        .commands
        .iter()
        .filter_map(|c| coll.iter().position(|x| same(x, c)))
        .collect();
    if !indices.is_empty() {
        ctx.recorder.play_selection(&indices);
    }
}

/// `MenuOutcome::Record` — start the input recorder; a pending
/// overwrite confirm gets the specified Yes/No dialog. Returns the
/// start outcome so the caller can commit or roll back the
/// document's up-front Replace clear.
fn start_record(
    ctx: &ShellCtx,
    mode: eng::RecordMergeMode,
) -> crate::record_play::RecordStartOutcome {
    // A suspending modal owns the owner: never raise the overwrite
    // prompt (or start) behind it. Callers roll the document back
    // on the not-started outcome. Non-suspending dialogs (insert)
    // keep their established record-over behaviour.
    if ctx.recorder.main_hotkeys_suspended_pub() {
        return crate::record_play::RecordStartOutcome::Failed;
    }
    // `recordAtCursorinsert` anchors `RecordAt` at
    // `SelectedItems[0].Index` at click time; the merge adds +1 itself.
    let at_index = if mode == eng::RecordMergeMode::InsertAtCursor {
        ctx.state.borrow().selection().iter().min().copied()
    } else {
        None
    };
    let mut outcome = ctx.recorder.record_start(mode, at_index);
    if outcome == crate::record_play::RecordStartOutcome::AwaitingConfirmation {
        if confirm_yes_no_titled(RECORD_OVERWRITE_MESSAGE, "Confirmation") {
            outcome = ctx.recorder.confirm_record_start();
            if outcome == crate::record_play::RecordStartOutcome::AwaitingConfirmation {
                // Defensive: a second pending confirm can't happen, but
                // don't leave the recorder armed on an anomaly.
                ctx.recorder.cancel_record_start();
            }
        } else {
            ctx.recorder.cancel_record_start();
            // Declined after the document's up-front Replace clear —
            // report as not-started so the caller rolls it back.
            outcome = crate::record_play::RecordStartOutcome::Failed;
        }
    }
    ctx.refresh.set(true);
    outcome
}

/// `VistaSecurity.IsAdmin()` — Windows checks the elevated token. Other
/// platforms return `false` so the "Restart as administrator" item stays
/// visible (the specified behaviour is Windows-only; this implementation keeps the item as a
/// best-effort `osascript`/`pkexec` relaunch there).
#[cfg(windows)]
pub fn platform_is_admin() -> bool {
    // `VistaSecurity.IsAdmin()` = `WindowsPrincipal(current).IsInRole(
    // Administrator)` — advapi32's `IsUserAnAdmin` performs the same
    // enabled-Administrators-group check on the process token, in
    // process (no `net.exe` spawn, no locale-dependent output parse).
    unsafe { windows_sys::Win32::UI::Shell::IsUserAnAdmin() != 0 }
}

#[cfg(not(windows))]
pub fn platform_is_admin() -> bool {
    false
}

/// One process handoff (elevated relaunch / hotkey launcher) at a
/// time: the original stays open while the auth prompt / launcher
/// start is pending, so without this a second menu click would spawn
/// a second prompt/helper. Cleared when the verdict is serviced.
static HANDOFF_IN_FLIGHT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Bound on a relay handoff helper (powershell / osascript /
/// pkexec+sh): generous, because the wait includes the user
/// answering the auth prompt, but finite — a wedged helper used to
/// hold the monitor thread in `child.wait()` forever, so the
/// verdict never arrived, `HANDOFF_IN_FLIGHT` never cleared, and
/// every later handoff click was silently ignored. Past the bound
/// the helper is killed and the verdict is failure (this instance
/// stays open), exactly like a cancelled auth prompt.
const HANDOFF_RELAY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

enum HandoffSpawn {
    /// Helper spawned; verdict arrives as `HandoffFinished`.
    Started,
    /// A previous handoff is still pending — ignore the click.
    AlreadyInFlight,
    /// Helper could not even spawn — caller falls back / reports.
    Failed,
}

/// Spawn a handoff helper and monitor it on a thread, queueing
/// [`UiRequest::HandoffFinished`] with the verdict. Spawn success
/// alone never exits this instance: cancelling the UAC / pkexec /
/// osascript auth prompt, or a launcher dying instantly, must leave
/// the recorder open instead of vanishing with nothing in its place.
///
/// `grace` is for helpers that ARE the replacement process (the
/// launcher): still running after the grace window counts as
/// started, an exit inside it counts by its status (0 = forwarded
/// to an already-running launcher). Without `grace` the helper is a
/// short-lived relay (powershell / osascript / pkexec+sh) whose exit
/// status is the auth verdict.
fn spawn_handoff(
    ctx: &ShellCtx,
    cmd: &mut std::process::Command,
    what: &str,
    elevated: bool,
    grace: Option<std::time::Duration>,
) -> HandoffSpawn {
    use std::sync::atomic::Ordering;
    if HANDOFF_IN_FLIGHT.swap(true, Ordering::SeqCst) {
        return HandoffSpawn::AlreadyInFlight;
    }
    // No stdio channel is read: the verdict is the exit status
    // alone. Null all three so the helper cannot block on (or
    // consume) an inherited terminal, and its output cannot spray
    // a console the GUI user never sees.
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => {
            HANDOFF_IN_FLIGHT.store(false, Ordering::SeqCst);
            openrecorder_engine::err_line!(
                "openrecorder: cannot start {what}: {}",
                bounded_error_line(&e)
            );
            return HandoffSpawn::Failed;
        }
    };
    let recorder = ctx.recorder.clone();
    std::thread::spawn(move || {
        let success = handoff_verdict(&mut child, grace);
        recorder.queue_ui_request(UiRequest::HandoffFinished { elevated, success });
    });
    HandoffSpawn::Started
}

/// The monitor-thread verdict for [`spawn_handoff`] — split out so
/// the grace/status logic is unit-testable with real short-lived
/// children.
fn handoff_verdict(child: &mut std::process::Child, grace: Option<std::time::Duration>) -> bool {
    handoff_verdict_bounded(child, grace, HANDOFF_RELAY_TIMEOUT)
}

/// [`handoff_verdict`] with the relay bound injectable for tests.
/// The grace (replacement-process) path is unchanged: survival
/// past the grace window is success and the child is left running.
/// The relay path polls instead of `child.wait()`: an exit inside
/// the bound counts by its status exactly as before, while a
/// helper still running past it is killed, reaped with a bounded
/// grace (a plain post-kill `wait()` would re-open the hang for a
/// child stuck uninterruptible), and read as failure.
fn handoff_verdict_bounded(
    child: &mut std::process::Child,
    grace: Option<std::time::Duration>,
    relay_timeout: std::time::Duration,
) -> bool {
    match grace {
        None => {
            let deadline = std::time::Instant::now() + relay_timeout;
            loop {
                match child.try_wait() {
                    Ok(Some(status)) => return status.success(),
                    Ok(None) if std::time::Instant::now() >= deadline => {
                        let _ = child.kill();
                        let reap_deadline =
                            std::time::Instant::now() + std::time::Duration::from_secs(2);
                        loop {
                            match child.try_wait() {
                                Ok(Some(_)) | Err(_) => break,
                                Ok(None) if std::time::Instant::now() >= reap_deadline => break,
                                Ok(None) => {
                                    std::thread::sleep(std::time::Duration::from_millis(10));
                                }
                            }
                        }
                        return false;
                    }
                    Ok(None) => {
                        std::thread::sleep(std::time::Duration::from_millis(25));
                    }
                    Err(_) => return false,
                }
            }
        }
        Some(grace) => {
            let deadline = std::time::Instant::now() + grace;
            loop {
                match child.try_wait() {
                    Ok(Some(status)) => return status.success(),
                    Ok(None) if std::time::Instant::now() >= deadline => return true,
                    Ok(None) => {
                        std::thread::sleep(std::time::Duration::from_millis(25));
                    }
                    Err(_) => return false,
                }
            }
        }
    }
}

/// Service a [`UiRequest::HandoffFinished`] verdict on the UI thread:
/// only a successful handoff exits this instance.
fn finish_handoff(ctx: &ShellCtx, elevated: bool, success: bool) {
    HANDOFF_IN_FLIGHT.store(false, std::sync::atomic::Ordering::SeqCst);
    match (elevated, success) {
        (true, true) => {
            // The document was clean at dispatch (dirty gate), but
            // the auth prompt gave the user time to edit / start a
            // recording — quitting now would silently discard that.
            // Stay open and say so; the elevated instance is already
            // running (on Windows it forwards back here and exits
            // once its lock retry expires).
            if ctx.state.borrow().dirty()
                || ctx.recorder.is_recording()
                || ctx.recorder.is_playing()
            {
                message_dialog()
                    .set_level(rfd::MessageLevel::Warning)
                    .set_title("Restart as administrator")
                    .set_description(
                        "The elevated instance has started, but this instance \
                         has unsaved changes or is recording/playing, so it \
                         will stay open. Save your changes, then close this \
                         instance manually.",
                    )
                    .show();
                return;
            }
            // `Environment.Exit(0)` parity: no FormClosing, no dirty
            // prompt, no geometry save.
            let _ = slint::quit_event_loop();
        }
        (true, false) => {
            // Auth cancelled / helper failed — the recorder stays.
            message_dialog()
                .set_level(rfd::MessageLevel::Error)
                .set_title("Restart as administrator")
                .set_description(
                    "Could not start the elevated instance. \
                     The application will stay open.",
                )
                .show();
        }
        (false, true) => {
            // `Application.Exit()` runs `MainForm_FormClosing`:
            // dirty prompt + geometry write-back, same as `file.exit`.
            exit_app(ctx);
        }
        (false, false) => {
            message_dialog()
                .set_level(rfd::MessageLevel::Error)
                .set_title("Bind macros to hotkeys")
                .set_description(
                    "The hotkey launcher exited immediately. \
                     Showing the bound hotkeys instead.",
                )
                .show();
            open_hotkey_bind_dialog(ctx);
        }
    }
}

/// Whether the elevated relaunch must refuse `file`: on Windows
/// and macOS the macro path is interpolated into a `String`
/// command (PowerShell / AppleScript), so a name that is not
/// representable as a string (non-UTF-8, or containing a line
/// break) would reach the elevated instance U+FFFD-mangled or
/// break the AppleScript literal — it would open a different (or
/// no) file while this instance exits as if the hand-off had
/// succeeded. The Linux pkexec relay passes the path as argv
/// verbatim, so it never refuses.
fn elevated_relaunch_refuses_file(file: Option<&Path>, via_string_command: bool) -> bool {
    via_string_command && file.is_some_and(|f| !path_representable_as_string(f))
}

/// Whether the elevated relaunch must refuse to run from `exe`:
/// the executable path is interpolated into the same Windows /
/// macOS string command as the macro path, so an unrepresentable
/// install path (non-UTF-8, or containing a line break) would
/// name a U+FFFD-mangled namesake that does not exist — the
/// failure would only surface as the relay's generic hand-off
/// verdict after the auth prompt, instead of a clear refusal up
/// front. The Linux pkexec relay passes the exe as argv verbatim,
/// so it never refuses. Spaces, quotes, `$`, backticks and other
/// shell/PowerShell metacharacters are quoted exactly by the
/// relays and do not refuse.
fn elevated_relaunch_refuses_exe(exe: &Path, via_string_command: bool) -> bool {
    via_string_command && !path_representable_as_string(exe)
}

/// The shared "stay open" report for an elevated relaunch that
/// could not even be attempted (no exe path, helper spawn
/// failure) — a log line alone is invisible in the GUI.
fn report_could_not_start_elevated() {
    message_dialog()
        .set_level(rfd::MessageLevel::Error)
        .set_title("Restart as administrator")
        .set_description(
            "Could not start the elevated instance. \
             The application will stay open.",
        )
        .show();
}

/// `VistaSecurity.RestartElevated(arguments, exitOriginal: true)` —
/// relaunch the binary elevated and exit this instance once the
/// helper reports the auth verdict (see [`spawn_handoff`]). The
/// elevated instance gets `/restart-admin` so it waits for this
/// instance's single-instance lock instead of forwarding to it.
fn restart_elevated(ctx: &ShellCtx, file: Option<&Path>, sched: bool) {
    // Refuse before spawning anything: this instance stays open
    // with the macro still loaded, instead of exiting into an
    // elevated instance holding a mangled path (see
    // `elevated_relaunch_refuses_file`). The scheduler entry point
    // already refuses non-UTF-8 names earlier; this covers the
    // plain restart-as-administrator path.
    if elevated_relaunch_refuses_file(file, cfg!(any(windows, target_os = "macos"))) {
        message_dialog()
            .set_level(rfd::MessageLevel::Error)
            .set_title("Restart as administrator")
            .set_description(
                "Cannot restart as administrator with a macro whose file name \
                 is not valid UTF-8 or contains a line break. \
                 The application will stay open.",
            )
            .show();
        return;
    }
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            openrecorder_engine::err_line!(
                "openrecorder: cannot relaunch as admin: {}",
                bounded_error_line(&e)
            );
            report_could_not_start_elevated();
            return;
        }
    };
    // Same refusal for the executable path itself (see
    // `elevated_relaunch_refuses_exe`): refuse before the auth
    // prompt instead of interpolating a lossy spelling into the
    // string command and failing only via the hand-off verdict.
    // Past this guard the `display()` / `to_string_lossy()` calls
    // in the Windows/macOS relays below are exact, not lossy.
    if elevated_relaunch_refuses_exe(&exe, cfg!(any(windows, target_os = "macos"))) {
        message_dialog()
            .set_level(rfd::MessageLevel::Error)
            .set_title("Restart as administrator")
            .set_description(
                "Cannot restart as administrator because the application path \
                 is not valid UTF-8 or contains a line break. \
                 The application will stay open.",
            )
            .show();
        return;
    }
    let spawned = {
        #[cfg(windows)]
        {
            // `ProcessStartInfo.Arguments` hands the string to
            // `CreateProcess` verbatim; the PowerShell relay wraps both
            // paths in single quotes, where a literal `'` must be doubled
            // (`''`) or the quote terminates the string early and the
            // relaunch breaks on paths like `C:\it's\macro.mcr`.
            // `-ErrorAction Stop` makes a cancelled UAC prompt a
            // terminating error — without it Start-Process writes a
            // non-terminating error and powershell still exits 0, so
            // the monitor would read the cancel as success.
            let ps_quote = |s: &str| s.replace('\'', "''");
            let exe = ps_quote(&exe.display().to_string());
            let mut arguments = match file {
                Some(f) => format!(" \"{}\"", f.display()),
                None => String::new(),
            };
            if sched {
                arguments.push_str(" /sched");
            }
            arguments.push_str(" /restart-admin");
            let command = format!(
                "Start-Process -FilePath '{exe}' -ArgumentList '{}' -Verb RunAs -ErrorAction Stop",
                ps_quote(&arguments)
            );
            spawn_handoff(
                ctx,
                std::process::Command::new("powershell").args(["-NoProfile", "-Command", &command]),
                "elevated relaunch",
                true,
                None,
            )
        }
        #[cfg(target_os = "macos")]
        {
            // `osascript ... with administrator privileges` is the macOS
            // equivalent of `runas`; it prompts for the user's password.
            // The inner command is a shell string, so every path is
            // POSIX single-quoted first (a macro named
            // `$(touch /tmp/pwn).mcr` must not execute as admin), then
            // the whole script is escaped for the AppleScript string.
            // The elevated app is backgrounded (`nohup ... &`) so
            // osascript exits with the auth verdict instead of waiting
            // for the whole GUI session; the `kill -0` probe turns an
            // instantly-crashing elevated instance into a failure
            // verdict too. A cancelled password prompt exits nonzero.
            let sh_quote = |s: &str| format!("'{}'", s.replace('\'', "'\\''"));
            let mut inner = format!("nohup {}", sh_quote(&exe.display().to_string()));
            if let Some(f) = file {
                inner.push(' ');
                inner.push_str(&sh_quote(&f.to_string_lossy()));
            }
            if sched {
                inner.push_str(" /sched");
            }
            inner.push_str(" /restart-admin >/dev/null 2>&1 & pid=$!; sleep 1; kill -0 \"$pid\"");
            let script = format!(
                "do shell script \"{}\" with administrator privileges",
                inner.replace('\\', "\\\\").replace('"', "\\\"")
            );
            spawn_handoff(
                ctx,
                std::process::Command::new("osascript").args(["-e", &script]),
                "elevated relaunch",
                true,
                None,
            )
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            // pkexec itself waits for the program it elevates, so
            // elevating the GUI directly would leave this instance
            // open for the whole elevated session (and its exit
            // status would be the session's, not the auth verdict).
            // Elevate a tiny `sh` relay instead: it backgrounds the
            // real binary and exits, so pkexec's status is exactly
            // "auth approved + instance survived its first second"
            // (126/127 on cancel/error). Paths travel as argv
            // (`"$@"`), never interpolated into the shell string, so
            // a path containing `$(...)`/backticks/spaces cannot
            // break out. The auth dialog names `/bin/sh` with the
            // full command line in its details.
            let mut cmd = std::process::Command::new("pkexec");
            cmd.args([
                "/bin/sh",
                "-c",
                "nohup \"$@\" >/dev/null 2>&1 & pid=$!; sleep 1; kill -0 \"$pid\"",
                "openrecorder-restart",
            ]);
            cmd.arg(&exe);
            if let Some(f) = file {
                cmd.arg(f);
            }
            if sched {
                cmd.arg("/sched");
            }
            cmd.arg("/restart-admin");
            spawn_handoff(ctx, &mut cmd, "elevated relaunch (pkexec)", true, None)
        }
    };
    if matches!(spawned, HandoffSpawn::Failed) {
        report_could_not_start_elevated();
    }
}

/// `file.exit`/`ConfirmDiscard` share the dirty prompt;
/// `restartAsAdministratorToolStripMenuItem_Click` restarts elevated —
/// with `" \"<file>\""` when a file is saved (`_strCurrentFile !=
/// "Untitled"`), bare otherwise.
fn restart_as_admin(ctx: &ShellCtx) {
    let file = ctx
        .state
        .borrow()
        .file_path()
        .filter(|p| *p != Path::new("Untitled"))
        .map(Path::to_path_buf);
    restart_elevated(ctx, file.as_deref(), false);
}

// ===========================================================================
// Scheduler backend (moved from main.rs)
// ===========================================================================

/// `tools.schedule` frequency -> the store's `Frequency` strings
/// (`Every` is the Hourly interval choice, like cross-platform design `SchedulerDialog`).
fn scheduler_frequency(f: dialogs_misc::ScheduleFrequency) -> app::scheduler::Frequency {
    use app::scheduler::Frequency as F;
    match f {
        dialogs_misc::ScheduleFrequency::Daily => F::Daily,
        dialogs_misc::ScheduleFrequency::Weekly => F::Weekly,
        dialogs_misc::ScheduleFrequency::Monthly => F::Monthly,
        dialogs_misc::ScheduleFrequency::OneTime => F::OneTime,
        dialogs_misc::ScheduleFrequency::Every => F::Hourly,
    }
}

/// The store entry an OK on the schedule dialog registers for
/// `macro_file_path`. The dialog has no path field — the path is
/// seeded verbatim from the open macro file and only the
/// frequency / first-run controls are editable — so it registers
/// exactly as seeded, never healed like a typed path field:
/// single-line healing turned a CR/LF in the name into a
/// different file (LF to space, CR dropped) that the task then
/// ran or missed, and stripping padding/quotes after the literal
/// file was deleted scheduled a namesake instead of reporting
/// the open file missing. A verbatim CR/LF path reaches the
/// backends, which reject it loudly where they cannot represent
/// it, and reopening the dialog prefills from the same spelling
/// the entry was stored under.
fn scheduled_macro_entry(
    spec: &dialogs_misc::ScheduleSpec,
    macro_file_path: &Path,
) -> app::scheduler::ScheduledMacro {
    let fr = spec.first_run;
    app::scheduler::ScheduledMacro::at_first_run(
        macro_file_path,
        scheduler_frequency(spec.frequency),
        fr.year,
        fr.month,
        fr.day,
        fr.hour,
        fr.minute,
        spec.hours,
        spec.minutes,
    )
}

/// The dialog (level, title, body) a `register` outcome must show,
/// or `None` for clean success. `save_error` and `marker_error`
/// are orthogonal to the apply outcome — the OS task may exist
/// while `scheduled.json` could not be written, and the entry may
/// be saved while its applied-spec record could not be — so both
/// details ride every branch: dropping either closed the dialog
/// exactly like plain success (or claimed "the entry was saved")
/// over a registration the app could not fully record.
fn schedule_register_notice(
    outcome: &app::scheduler::RegisterOutcome,
    entry_file: &Path,
    store_path: &str,
) -> Option<(rfd::MessageLevel, String, String)> {
    use app::scheduler::ApplyOutcome;

    let save_note = outcome.save_error.as_ref().map(|e| {
        format!(
            "\n\nThe entry could NOT be saved to {store_path}:\n{}",
            bounded_error_line(e)
        )
    });
    let marker_note = outcome.marker_error.as_ref().map(|e| {
        format!(
            "\n\nIts applied-spec record (next to {store_path}) could NOT be saved:\n{}",
            bounded_error_line(e)
        )
    });
    let extra = format!(
        "{}{}",
        save_note.as_deref().unwrap_or_default(),
        marker_note.as_deref().unwrap_or_default()
    );
    match &outcome.apply {
        ApplyOutcome::Applied => match (save_note, marker_note) {
            (None, None) => None,
            (Some(note), marker) => Some((
                rfd::MessageLevel::Error,
                "Scheduled task created but not saved".into(),
                // Orphan task: it will run, but without the store
                // entry the app cannot list, heal, or remove it.
                // Not rolled back (see RegisterOutcome): scheduling
                // again after fixing the store overwrites the same
                // task and records the entry.
                format!(
                    "The scheduled task was created and will run, but \
                     OpenMacroRecorder has no record of it:{note}{}\n\n\
                     Until it is saved, the app cannot list, update, \
                     or remove this task. Fix the problem above \
                     (disk space / permissions), then schedule the \
                     macro again to record it.",
                    marker.as_deref().unwrap_or_default()
                ),
            )),
            (None, Some(note)) => Some((
                rfd::MessageLevel::Warning,
                "Scheduled task created, record incomplete".into(),
                format!(
                    "The scheduled task was created and will run, and \
                     the entry was saved, but OpenMacroRecorder could \
                     not record that this exact schedule was applied:{note}\n\n\
                     It will be registered again at the next startup. \
                     Fix the problem above (disk space / permissions), \
                     then schedule the macro again — or restart the \
                     app — to record it."
                ),
            )),
        },
        // `register` still upserts + saves the entry, but no OS
        // task was created because the .mcr file is missing
        // (deleted/moved after the dialog opened). Surface it
        // instead of closing as if the schedule had succeeded.
        ApplyOutcome::SkippedMissingFile => Some((
            rfd::MessageLevel::Warning,
            "Cannot schedule macro".into(),
            format!(
                "The macro file was not found:\n{}\n\n{}{extra}",
                bounded_display_line(&entry_file.to_string_lossy()),
                if save_note.is_some() {
                    "No scheduled task was created."
                } else {
                    "The entry was saved to scheduled.json, but no \
                     scheduled task was created."
                }
            ),
        )),
        // `register` still upserts + saves the entry on this
        // outcome (only `Failed` early-returns), so the dialog
        // "succeeds" but the task can never fire — tell the user
        // instead of only logging to stderr.
        ApplyOutcome::UnsupportedPlatform => Some((
            rfd::MessageLevel::Warning,
            "Cannot schedule macro".into(),
            if save_note.is_some() {
                format!("Scheduled tasks are not supported on this platform.{extra}")
            } else {
                format!(
                    "Scheduled tasks are not supported on this platform.\n\n\
                     The entry was saved to scheduled.json, but it will never run.{extra}"
                )
            },
        )),
        // The backend cannot represent this path (non-UTF-8 in
        // a launchd plist / schtasks argv): no task was
        // created, but the entry WAS saved verbatim, so
        // reopening the dialog edits it and a later build /
        // platform can register it. Say both halves.
        ApplyOutcome::UnrepresentablePath(e) => Some((
            rfd::MessageLevel::Error,
            "Cannot schedule macro".into(),
            format!(
                "The scheduled task could not be registered:\n{}\n\n{}\n\n\
                 The macro file is:\n{}{extra}",
                bounded_error_line(e),
                if save_note.is_some() {
                    "The entry could not be saved either."
                } else {
                    "The entry was saved to scheduled.json, but no \
                     scheduled task was created and the macro will not run \
                     on this platform."
                },
                bounded_display_line(&entry_file.to_string_lossy())
            ),
        )),
        // `register` early-returns on `Failed` WITHOUT
        // upserting/saving scheduled.json, so nothing was
        // persisted; surface the failure instead of silently
        // reporting success.
        ApplyOutcome::Failed(e) => Some((
            rfd::MessageLevel::Error,
            "Cannot schedule macro".into(),
            format!(
                "The scheduled task could not be registered:\n{}\n\n\
                 The entry was NOT saved to scheduled.json.{extra}",
                bounded_error_line(e)
            ),
        )),
    }
}

/// Create the scheduled task for `spec`: build the
/// [`app::scheduler::ScheduledMacro`] entry (the `SchedulerDialog`
/// OK-click mapping), then `register` it — upsert into `scheduled.json`
/// by task name (the file's basename) and apply the OS backend.
/// Returns `false` when the user declines replacing a
/// same-basename macro's schedule, declines running a past
/// one-time pick right away, or the final validation gate
/// rejects the spec, so the caller keeps the dialog open; every
/// other outcome closes it as before.
fn create_scheduled_task(spec: &dialogs_misc::ScheduleSpec, macro_file_path: &Path) -> bool {
    use app::scheduler::{ApplyOutcome, ScheduledMacros, SchedulerEnv};

    if let Err(e) = spec.validate(macro_file_path) {
        // Reachable when no macro file is open (or a future caller
        // hands over an invalid spec):
        // surface it and keep the dialog open like the draft-parse
        // rejection — returning `true` here closed the dialog
        // exactly like a successful schedule while registering
        // nothing.
        openrecorder_engine::err_line!(
            "openrecorder: cannot schedule macro: {}",
            bounded_display_line(&format!("{e:?}"))
        );
        message_dialog()
            .set_title("Schedule")
            .set_description(dialogs_misc::schedule_error_detail(e))
            .set_level(rfd::MessageLevel::Warning)
            .show();
        return false;
    }
    // A one-time pick in an already-passed minute does not run
    // at the picked time: every backend rolls the boundary
    // forward to about a minute from registration. Confirm
    // before registering, so a wrong day/month — or reopening
    // an entry that already fired and clicking OK unchanged —
    // cannot run the macro almost immediately behind a dialog
    // that closed exactly like a future schedule. Declining
    // keeps the dialog open to fix the pick.
    if spec.onetime_pick_is_past(dialogs_misc::FirstRunDateTime::now())
        && !confirm_yes_no_titled(
            &format!(
                "The picked time ({}) is in the past.\n\n\
                 A one-time schedule in the past runs in about a minute \
                 instead of at the picked time.\n\nContinue?",
                spec.first_run.format()
            ),
            "Schedule",
        )
    {
        return false;
    }
    let entry = scheduled_macro_entry(spec, macro_file_path);
    let Some(mut store) = ScheduledMacros::platform_default() else {
        // Nothing was created or saved — closing silently here looked
        // exactly like success.
        openrecorder_engine::err_line!("openrecorder: no config directory for scheduled macros");
        message_dialog()
            .set_level(rfd::MessageLevel::Error)
            .set_title("Cannot schedule macro")
            .set_description(
                "No config directory is available for scheduled macros.\n\n\
                 No scheduled task was created and nothing was saved.",
            )
            .show();
        return true;
    };
    store.load();
    // Task names derive from the file's basename only, so scheduling
    // this macro would silently replace the schedule of a
    // same-basename macro in another folder (one shared OS task) —
    // including, where the OS slot folds case, a basename differing
    // only in letter case. Confirm first, naming both files;
    // declining registers nothing.
    if let Some(other) = app::scheduler::colliding_schedule_entry(&store.all, &entry.file) {
        let replace = confirm_yes_no_titled(
            &format!(
                "A schedule already exists for another macro with the same file name \
                 (ignoring letter case):\n\n{}\n\n\
                 Only one schedule can exist per file name, so scheduling\n{}\n\
                 will replace that schedule.\n\nReplace it?",
                bounded_display_line(&other.file.to_string_lossy()),
                bounded_display_line(&entry.file.to_string_lossy())
            ),
            "Schedule",
        );
        if !replace {
            return false;
        }
    }
    let store_path = crate::file_drop::path_notice_line(store.store_path());
    let outcome = store.register(&entry, &SchedulerEnv::platform_default());
    match &outcome.apply {
        ApplyOutcome::SkippedMissingFile => {
            openrecorder_engine::err_line!(
                "openrecorder: cannot schedule {}: file not found",
                bounded_display_line(&entry.file.to_string_lossy())
            );
        }
        ApplyOutcome::UnsupportedPlatform => {
            openrecorder_engine::err_line!(
                "openrecorder: scheduled tasks unsupported on this platform"
            );
        }
        ApplyOutcome::Failed(e) | ApplyOutcome::UnrepresentablePath(e) => {
            openrecorder_engine::err_line!(
                "openrecorder: cannot schedule {}: {}",
                bounded_display_line(&entry.file.to_string_lossy()),
                bounded_error_line(e)
            );
        }
        ApplyOutcome::Applied => {}
    }
    // Every non-clean outcome — including an applied task whose
    // store save or applied-spec record failed — shows its detail
    // instead of closing exactly like success.
    if let Some((level, title, body)) = schedule_register_notice(&outcome, &entry.file, &store_path)
    {
        message_dialog()
            .set_level(level)
            .set_title(title)
            .set_description(body)
            .show();
    }
    true
}

// ===========================================================================
// Playback-finished tail (moved from main.rs)
// ===========================================================================

/// `OnPlaybackBarClosed` tail for EVERY playback (not just autoplay):
/// feeds `AppState::playback_finished` (selection restore + X-times
/// restore + deferred PlayThenRecord) and reports whether the shell
/// should re-show/hide the main window for the autoplay+autoclose case.
pub fn on_playback_finished(
    ctx: &ShellCtx,
    autoplay: bool,
    autoclose: bool,
    last_cmd_played: isize,
    start_index: usize,
    mode: PlayMode,
    window: &MainWindow,
) {
    let is_current = matches!(mode, PlayMode::Current);
    let done = ctx
        .state
        .borrow_mut()
        .playback_finished(last_cmd_played, start_index, is_current);
    // `frmPlay_PlaybackFinished` restores `Settings.NumberOfPlaybacks`
    // in the single global store; the recorder keeps its own copy, so
    // push the restored value back or the next PLAY hotkey inherits
    // the stale X-times count. `finish_playback` already cycled the
    // hotkeys — push without re-arming.
    ctx.recorder
        .push_settings_no_hotkeys(ctx.state.borrow().settings().clone());
    // Playback mutates shared `SharedCommand`s in place (e.g. REPEAT
    // resolves its count during `process`) — same `Arc`s, so the row
    // fingerprint can't see it; force the rebuild (zau fast path).
    ctx.rows_stale.set(true);
    ctx.refresh.set(true);
    // `frmPlay_PlaybackFinished` selects the last-played row and calls
    // `listCommands.EnsureVisible` (:627). PlayThenRecord never reaches
    // here — `PlayMode::PlayAllThenRecord` chains into recording inside
    // `finish_playback` and returns before latching a result.
    if let Some(idx) = done.selected {
        ctx.state.borrow_mut().request_ensure_visible(idx);
    }

    // `frmPlay_PlaybackFinished` tail. `autoplay`
    // is the one-shot `_bAutoPlayAlreadyLaunched` (consumed by the caller
    // on the first finish), `autoclose` is `_bAutoClose`.
    if autoplay && autoclose {
        // `PostMessage(WM_CLOSE)` — runs `FormClosing`: the dirty
        // prompt, geometry save and exit all apply. A cancelled close
        // leaves the window hidden (`Show()` is gated on `!_bAutoClose`).
        if !close_app(ctx, window.window(), autoclose) {
            ctx.recorder.set_main_window_visible(false);
        }
        return;
    }
    if autoclose {
        // `if (!_bAutoClose) Show()` skipped — a manual play under `/c`
        // leaves the main window hidden (C# quirk).
        ctx.recorder.set_main_window_visible(false);
        return;
    }
    // `Show()` then `if (!HidePlayWnd) BringToFront + SetForegroundWindow`.
    // Skip the OS-level show while a capture picker has the main window
    // hidden (`HideMacroRecorder`) — C#'s form is only transparent there,
    // never `Hide()`n, so its `Show()` is a no-op; ours would flash the
    // window until the next tick's hide phase re-hides it.
    if ctx.recorder.main_window_visible() {
        let _ = window.show();
        if !ctx.state.borrow().settings().hide_play_wnd {
            crate::strips::foreground_window(window.window());
        }
    }
}

// ===========================================================================
// Panic -> ExceptionForm plumbing (shared by both binaries)
// ===========================================================================

thread_local! {
    /// `file:line` of the most recent panic on this thread, captured by
    /// [`install_panic_hook`] — `catch_unwind`'s payload carries no
    /// location of its own.
    static PANIC_LOCATION: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

/// Install a panic hook recording `file:line` for [`panic_text`],
/// chaining to the previously-installed hook for the stderr message.
/// Call once in `main` before the UI loop starts.
pub fn install_panic_hook() {
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        PANIC_LOCATION.with(|c| {
            *c.borrow_mut() = info
                .location()
                .map(|l| format!("{}:{}", l.file(), l.line()));
        });
        prev_hook(info);
    }));
}

/// `ex.ToString()` analogue: panic payload + location, matching the
/// multi-line detail the specified ExceptionForm displays. The location comes
/// from the hook installed by [`install_panic_hook`] (the unwind
/// payload itself has none).
pub fn panic_text(payload: &(dyn std::any::Any + Send)) -> String {
    let msg = if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "<non-string payload>".to_string()
    };
    let location = PANIC_LOCATION.with(|c| c.borrow().clone());
    match location {
        Some(loc) => format!("panic: {msg}\nat {loc}"),
        None => format!("panic: {msg}"),
    }
}

// ---------- tests ----------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_initial_path_ignores_relative_home() {
        use std::ffi::OsStr;
        // Absolute HOME seeds as before.
        assert_eq!(
            fallback_initial_path(None, Some(OsStr::new("/home/tester")), Some("a.mcr"), true),
            PathBuf::from("/home/tester/a.mcr")
        );
        assert_eq!(
            fallback_initial_path(None, Some(OsStr::new("/home/tester")), None, true),
            PathBuf::from("/home/tester/")
        );
        // Relative/empty HOME counts as missing: no cwd-relative
        // seed is pre-filled.
        for rel in ["home/tester", ".", ""] {
            assert_eq!(
                fallback_initial_path(None, Some(OsStr::new(rel)), Some("a.mcr"), true),
                PathBuf::from("a.mcr"),
                "{rel:?}"
            );
            assert_eq!(
                fallback_initial_path(None, Some(OsStr::new(rel)), None, false),
                PathBuf::new(),
                "{rel:?}"
            );
        }
        // The caller's own directory wins over HOME either way.
        assert_eq!(
            fallback_initial_path(
                Some(Path::new("/docs")),
                Some(OsStr::new("home/tester")),
                None,
                false
            ),
            PathBuf::from("/docs")
        );
    }

    #[test]
    fn schedule_dialog_entry_keeps_macro_path_verbatim() {
        // The schedule dialog has no path field: the path is seeded
        // verbatim from the open macro file and only the frequency /
        // first-run controls are editable, so OK must register that
        // exact file. Healing it like a typed path field turned a
        // CR/LF in the name into a different (space-joined or
        // CR-less) file, and stripped padding/quotes off a name
        // whose literal file had been deleted after the dialog
        // opened — scheduling a namesake instead of reporting the
        // open file missing.
        let spec = dialogs_misc::ScheduleSpec {
            frequency: dialogs_misc::ScheduleFrequency::Daily,
            hours: 0,
            minutes: 1,
            first_run: dialogs_misc::FirstRunDateTime {
                year: 2027,
                month: 1,
                day: 2,
                hour: 9,
                minute: 30,
            },
        };
        for path in [
            "/tmp/a\nb.mcr",
            "/tmp/a\rb.mcr",
            "/tmp/a\r\nb.mcr",
            "/tmp/ padded .mcr ",
            "\"/tmp/quoted.mcr\"",
        ] {
            assert_eq!(
                scheduled_macro_entry(&spec, Path::new(path)).file,
                Path::new(path),
                "path {path:?} must register verbatim"
            );
        }
    }

    #[test]
    fn schedule_register_notice_surfaces_marker_error() {
        use app::scheduler::{ApplyOutcome, RegisterOutcome};

        let outcome = |apply, save_error, marker_error| RegisterOutcome {
            apply,
            save_error,
            marker_error,
        };
        let notice = |o: &RegisterOutcome| {
            schedule_register_notice(o, Path::new("/tmp/job.mcr"), "/cfg/scheduled.json")
        };

        // Clean success stays silent.
        assert!(notice(&outcome(ApplyOutcome::Applied, None, None)).is_none());

        // Marker failure alone: the task exists and the entry was
        // saved, but the dialog used to close exactly like clean
        // success — the detail and the next-startup retry must show.
        let (level, _title, body) = notice(&outcome(
            ApplyOutcome::Applied,
            None,
            Some("sidecar is a directory".into()),
        ))
        .expect("marker failure must not close silently");
        assert!(matches!(level, rfd::MessageLevel::Warning), "{level:?}");
        assert!(body.contains("sidecar is a directory"), "{body}");
        assert!(body.contains("applied-spec record"), "{body}");
        assert!(
            body.contains("registered again at the next startup"),
            "{body}"
        );
        assert!(!body.contains("entry could NOT be saved"), "{body}");

        // Marker + save failure: neither detail may swallow the
        // other, and the orphan-task save failure keeps Error level.
        let (level, _title, body) = notice(&outcome(
            ApplyOutcome::Applied,
            Some("disk full".into()),
            Some("sidecar is a directory".into()),
        ))
        .expect("save+marker failure must show");
        assert!(matches!(level, rfd::MessageLevel::Error), "{level:?}");
        assert!(body.contains("disk full"), "{body}");
        assert!(body.contains("sidecar is a directory"), "{body}");

        // Defensive: a marker error riding a non-Applied outcome
        // (not produced today) is still appended, never dropped.
        for apply in [
            ApplyOutcome::SkippedMissingFile,
            ApplyOutcome::UnsupportedPlatform,
            ApplyOutcome::Failed("backend refused".into()),
        ] {
            let (_level, _title, body) =
                notice(&outcome(apply, None, Some("sidecar is a directory".into())))
                    .expect("non-Applied outcome must show");
            assert!(body.contains("sidecar is a directory"), "{body}");
        }
    }

    /// Residual #4: insert dialogs never suspend the main hotkeys
    /// (parity), so the RECORD hotkey can start a Replace session
    /// while one is open. The recorder collection is cleared at
    /// start, but the document still holds the pre-record macro —
    /// the dialog's OK/Cancel close sync used to copy that stale
    /// document back over the cleared collection, turning Replace
    /// into append (old macro resurrected under the new recording).
    #[test]
    fn edit_dialog_sync_during_replace_recording_keeps_cleared_collection() {
        use openrecorder_engine::backends::MockHost;
        use openrecorder_engine::commands::input::DelayCommand;
        use openrecorder_engine::host::PlatformHost;
        use openrecorder_engine::KeyboardEventType;
        use std::sync::Mutex;

        fn delay(ms: i32) -> SharedCommand {
            Arc::new(Mutex::new(DelayCommand {
                pause_in_milliseconds: ms,
                randomize: false,
                randomize_milliseconds: 0,
            }))
        }
        fn recorder() -> RecorderApp {
            let mut host = MockHost::new();
            host.hotkey_registration_ok = true;
            host.watch_supported = true;
            let host: Arc<dyn PlatformHost> = Arc::new(host);
            RecorderApp::with_host(host, eng::Settings::default())
        }

        // Document + recorder both hold the old macro; an insert
        // dialog is open over it.
        let state = Rc::new(RefCell::new(AppState::new()));
        state.borrow_mut().collection_mut().add(delay(1));
        state.borrow_mut().collection_mut().add(delay(2));
        let app = recorder();
        sync_recorder_collection(&state, &app);
        assert_eq!(app.command_count(), 2);

        // RECORD hotkey (Replace) + overwrite confirm: collection
        // cleared, document untouched (still showing the old macro
        // behind the insert dialog).
        assert_eq!(
            app.record_start_replace(),
            crate::record_play::RecordStartOutcome::AwaitingConfirmation
        );
        assert_eq!(
            app.confirm_record_start(),
            crate::record_play::RecordStartOutcome::Started
        );
        assert_eq!(app.command_count(), 0);

        // Dialog OK/Cancel close: must NOT resurrect the old macro
        // into the live Replace session.
        sync_recorder_collection(&state, &app);
        assert_eq!(app.command_count(), 0, "stale document overwrote Replace");

        app.record_key_event(0x41, KeyboardEventType::KeyDown);
        app.record_key_event(0x41, KeyboardEventType::KeyUp);
        app.record_stop_from_strip();
        // Only the recorded commands — Replace stayed Replace.
        assert_eq!(app.command_count(), 2);

        // Control: Append session — the collection mirrors the
        // document, so the dialog sync still lands (the inserted
        // row joins the merge base, like C# `Items`).
        let app = recorder();
        sync_recorder_collection(&state, &app);
        assert_eq!(
            app.record_append(),
            crate::record_play::RecordStartOutcome::Started
        );
        state.borrow_mut().collection_mut().add(delay(3));
        sync_recorder_collection(&state, &app);
        assert_eq!(app.command_count(), 3);
        app.record_stop_from_strip();
        assert_eq!(app.command_count(), 3);

        // Control: idle — plain sync, unchanged dialog flow.
        let app = recorder();
        sync_recorder_collection(&state, &app);
        assert_eq!(app.command_count(), 3);
    }

    /// Same resurrection class via the bulk-timeouts prompt: it does
    /// not suspend the main hotkeys either, so RECORD (Replace) can
    /// start while it is open, and its OK path applied the bulk edit
    /// then ran the plain `post_dialog` sync — copying the stale
    /// pre-record document back over the cleared recorder collection
    /// (Replace silently became append). The main-window callbacks
    /// sync unconditionally after even a refused action, so the
    /// guard belongs in the shared sync itself; only `LoadFile`
    /// paths may repopulate the merge base mid-recording.
    #[test]
    fn bulk_ok_sync_during_replace_recording_keeps_cleared_collection() {
        use crate::edit_flow::DelayResetMode;
        use openrecorder_engine::backends::MockHost;
        use openrecorder_engine::commands::input::DelayCommand;
        use openrecorder_engine::host::PlatformHost;
        use openrecorder_engine::KeyboardEventType;
        use std::sync::Mutex;

        fn delay(ms: i32) -> SharedCommand {
            Arc::new(Mutex::new(DelayCommand {
                pause_in_milliseconds: ms,
                randomize: false,
                randomize_milliseconds: 0,
            }))
        }
        let mut host = MockHost::new();
        host.hotkey_registration_ok = true;
        host.watch_supported = true;
        let host: Arc<dyn PlatformHost> = Arc::new(host);
        let app = RecorderApp::with_host(host, eng::Settings::default());

        // Document + recorder hold the old macro; bulk prompt open
        // over a full selection.
        let state = Rc::new(RefCell::new(AppState::new()));
        state.borrow_mut().collection_mut().add(delay(1));
        state.borrow_mut().collection_mut().add(delay(2));
        state.borrow_mut().set_selection(&[0, 1]);
        sync_recorder_collection(&state, &app);
        assert_eq!(app.command_count(), 2);

        // RECORD hotkey (Replace) + overwrite confirm.
        assert_eq!(
            app.record_start_replace(),
            crate::record_play::RecordStartOutcome::AwaitingConfirmation
        );
        assert_eq!(
            app.confirm_record_start(),
            crate::record_play::RecordStartOutcome::Started
        );
        assert_eq!(app.command_count(), 0);

        // Bulk prompt OK: apply + the shared post-dialog sync.
        state
            .borrow_mut()
            .bulk_set_delays(DelayResetMode::All, 50);
        sync_recorder_collection(&state, &app);
        assert_eq!(app.command_count(), 0, "stale document overwrote Replace");

        app.record_key_event(0x41, KeyboardEventType::KeyDown);
        app.record_key_event(0x41, KeyboardEventType::KeyUp);
        app.record_stop_from_strip();
        // Only the recorded commands — Replace stayed Replace.
        assert_eq!(app.command_count(), 2);
    }

    /// Import picker during a Replace recording: the picker does not
    /// suspend the main hotkeys, so RECORD (Replace) can start while
    /// it is open. An import inserts into the document, which still
    /// holds the pre-record macro — the plain after-load sync copied
    /// old macro + imported rows into the merge base, resurrecting
    /// the old macro under the new recording. Only the imported rows
    /// may join the merge base.
    #[test]
    fn import_sync_during_replace_recording_keeps_only_imported_rows() {
        use openrecorder_engine::backends::MockHost;
        use openrecorder_engine::commands::input::DelayCommand;
        use openrecorder_engine::host::PlatformHost;
        use openrecorder_engine::KeyboardEventType;
        use std::sync::Mutex;

        fn delay(ms: i32) -> SharedCommand {
            Arc::new(Mutex::new(DelayCommand {
                pause_in_milliseconds: ms,
                randomize: false,
                randomize_milliseconds: 0,
            }))
        }
        let mut host = MockHost::new();
        host.hotkey_registration_ok = true;
        host.watch_supported = true;
        let host: Arc<dyn PlatformHost> = Arc::new(host);
        let app = RecorderApp::with_host(host, eng::Settings::default());

        // Document + recorder hold the old macro; import picker open.
        let state = Rc::new(RefCell::new(AppState::new()));
        state.borrow_mut().collection_mut().add(delay(1));
        state.borrow_mut().collection_mut().add(delay(2));
        sync_recorder_collection(&state, &app);
        assert_eq!(app.command_count(), 2);

        // RECORD hotkey (Replace) + overwrite confirm while the
        // picker is up: recorder collection cleared, document stale.
        assert_eq!(
            app.record_start_replace(),
            crate::record_play::RecordStartOutcome::AwaitingConfirmation
        );
        assert_eq!(
            app.confirm_record_start(),
            crate::record_play::RecordStartOutcome::Started
        );
        assert_eq!(app.command_count(), 0);

        // Picker returns: import inserts one row into the document
        // (old macro + imported row), then the import sync runs.
        let before = document_command_ptrs(&state);
        state.borrow_mut().collection_mut().add(delay(9));
        sync_recorder_collection_after_import(&state, &app, &before);
        assert_eq!(app.command_count(), 1, "old macro resurrected by import");

        app.record_key_event(0x41, KeyboardEventType::KeyDown);
        app.record_key_event(0x41, KeyboardEventType::KeyUp);
        app.record_stop_from_strip();
        // Imported row + recorded commands — no old macro.
        assert_eq!(app.command_count(), 3);

        // Control: idle import — plain after-load sync, whole
        // document lands in the recorder collection.
        let before = document_command_ptrs(&state);
        state.borrow_mut().collection_mut().add(delay(10));
        sync_recorder_collection_after_import(&state, &app, &before);
        assert_eq!(app.command_count(), 4);
    }

    /// Help/About/license audit: external links (Help contents,
    /// Online support, purchase, upgrade, pricing) used unchecked
    /// `open_url`, so a missing browser/handler made the click
    /// silently do nothing. Failure must report (naming the URL);
    /// success must not.
    #[test]
    fn open_url_failure_is_reported_not_silent() {
        use openrecorder_engine::backends::MockHost;
        let mut host = MockHost::new();
        host.open_url_checked_result = Some(Err("no handler".into()));
        let mut reported = Vec::new();
        assert!(!open_url_or_report(
            &host,
            "https://example.com/help",
            |msg| reported.push(msg),
        ));
        assert_eq!(reported.len(), 1);
        assert!(
            reported[0].contains("https://example.com/help"),
            "{reported:?}"
        );
        assert!(reported[0].contains("no handler"), "{reported:?}");

        let host = MockHost::new();
        let mut reported = Vec::new();
        assert!(open_url_or_report(&host, "https://example.com", |msg| {
            reported.push(msg)
        }));
        assert!(reported.is_empty());
    }

    /// Print/export audit: there is no print/export feature, and
    /// the one text-out flow, `edit.in-notepad`, opened the file
    /// through the shell association — which this app registers to
    /// itself on every start, so the menu just refocused the
    /// recorder instead of opening an editor. It must spawn a real
    /// text editor (never `xdg-open`/association), try candidates
    /// in order, and report (naming the path) only if none spawns.
    #[test]
    fn edit_in_notepad_spawns_text_editor_not_association() {
        let candidates =
            text_editor_candidates(Path::new("/tmp/macro.mcr"), Some("code --wait"), None);
        assert!(!candidates.is_empty());
        for (program, args) in &candidates {
            assert_ne!(program, "xdg-open", "association points at this app");
            assert!(
                args.iter().any(|a| a == "/tmp/macro.mcr"),
                "{program} {args:?} must carry the macro path"
            );
        }
        #[cfg(windows)]
        assert_eq!(candidates[0].0, "notepad.exe");
        #[cfg(target_os = "macos")]
        assert_eq!(
            candidates[0],
            (
                "open".to_string(),
                vec!["-a".into(), "TextEdit".into(), "/tmp/macro.mcr".into()]
            )
        );
        #[cfg(not(any(windows, target_os = "macos")))]
        assert_eq!(
            candidates[0],
            (
                "code".to_string(),
                vec!["--wait".into(), "/tmp/macro.mcr".into()]
            ),
            "$VISUAL wins and splits on whitespace"
        );

        // First candidate missing, a later one spawns: success, no
        // report. (Windows/macOS have a single candidate, so there
        // the first spawn succeeds.)
        let fail_first = candidates.len() > 1;
        let mut attempts = 0;
        let mut reported = Vec::new();
        assert!(edit_in_text_editor_or_report(
            Path::new("/tmp/macro.mcr"),
            |_, _| {
                attempts += 1;
                if fail_first && attempts == 1 {
                    Err(std::io::Error::from(std::io::ErrorKind::NotFound))
                } else {
                    Ok(())
                }
            },
            |msg| reported.push(msg),
        ));
        assert_eq!(attempts, if fail_first { 2 } else { 1 });
        assert!(reported.is_empty());

        // Nothing spawns: one report naming the path.
        let mut reported = Vec::new();
        assert!(!edit_in_text_editor_or_report(
            Path::new("/tmp/macro.mcr"),
            |_, _| Err(std::io::Error::from(std::io::ErrorKind::NotFound)),
            |msg| reported.push(msg),
        ));
        assert_eq!(reported.len(), 1);
        assert!(reported[0].contains("/tmp/macro.mcr"), "{reported:?}");
    }

    /// U8: UpdateFail OK is single-shot — the second claim (repeat
    /// OK during the CheckPricing 4s window) is refused.
    #[test]
    fn claim_once_only_first_wins() {
        let flag = Cell::new(false);
        assert!(claim_once(&flag));
        assert!(!claim_once(&flag));
        assert!(!claim_once(&flag));
    }

    /// Every modeless dialog opener in this file single-shots its
    /// close paths: a queued second OK/Cancel/X after the first
    /// close must not re-run the action or double-decrement the
    /// modal count. Source pin (the callbacks need a live window):
    /// each opener declares the shared `close_claimed` cell, the
    /// prompt guards `on_result` itself (not just the modal
    /// count), and the modality/centering retries stop once the
    /// dialog is hidden/closed.
    #[test]
    fn dialog_close_paths_are_single_shot() {
        let shell = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/dialog_shell.rs"),
        )
        .unwrap();
        // Settings, Schedule, HotkeyBind, About, Register, Trial
        // gate, Welcome, BulkTimeouts, batch-2 edit chrome.
        assert!(
            shell.matches("let close_claimed = Rc::new(Cell::new(false));").count() >= 9,
            "every misc/edit dialog opener must declare a close once-guard"
        );
        assert!(
            shell.matches("if modal_once.replace(true)").count() >= 3,
            "prompt OK/X/dismiss must all claim before on_result"
        );
        assert!(
            shell.contains("if !welcome_dialog_open() {"),
            "welcome modality retry must stop after the dialog closes"
        );
        assert!(
            shell.matches("if !child.is_visible()").count() >= 2,
            "centering retries must stop once the dialog is hidden"
        );
    }

    /// Welcome gating audit: Welcome is a `ShowDialog(owner)` sheet,
    /// but it used to sit outside the counted modal set and the main
    /// hotkeys armed before it showed — so on surfaces where the OS
    /// owner-disable does not bite (Wayland-native, X11 modal hint)
    /// menu/toolbar/palette/list actions ran behind it, and the
    /// global RECORD/PLAY/STEP chords fired on every platform.
    /// Inserting/opening/recording behind Welcome then choosing its
    /// Record/recent entry overwrote that work, and Settings/edit
    /// dialogs stacked under its sheet. Source pin (the callbacks
    /// need a live window; the counted-modal dispatch freeze itself
    /// is covered functionally in edit_flow): showing Welcome must
    /// suspend the main hotkeys and join the counted modal set, and
    /// every close path (Record, recent pick, Close/Esc/X via
    /// `finish_welcome`) must release both through one helper.
    #[test]
    fn welcome_dialog_counts_as_modal_and_suspends_hotkeys() {
        let shell = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/dialog_shell.rs"),
        )
        .unwrap();
        let welcome = shell
            .split("pub fn maybe_show_welcome")
            .nth(1)
            .unwrap()
            .split("// WelcomeForm modality")
            .next()
            .unwrap();
        assert!(
            welcome.contains(concat!("suspend_main_hotkeys", "(ctx);")),
            "Welcome must suspend the main hotkeys while it is up"
        );
        assert!(
            welcome.contains(concat!("modal_dialog_open", "(ctx);")),
            "Welcome must join the counted modal set while it is up"
        );
        // Record, recent pick and finish_welcome all release through
        // the shared helper — a path that only cleared the open flag
        // would latch the modal count / hotkey suspend forever.
        assert_eq!(
            shell
                .matches(concat!("release_welcome_gate", "("))
                .count(),
            4,
            "helper definition + Record + recent + finish_welcome"
        );
        let release = shell
            .split(concat!("fn release_welcome_gate", "("))
            .nth(1)
            .unwrap()
            .split("fn finish_welcome")
            .next()
            .unwrap();
        assert!(
            release.contains(concat!("modal_dialog_close", "(ctx);"))
                && release.contains(concat!("resume_main_hotkeys", "(ctx);")),
            "Welcome close must release the modal count and hotkey suspend"
        );
    }

    /// IF-dialog chrome audit: `attach_if_chrome` (Test/Help on the
    /// four IF edit dialogs) must share the SAME close once-guard
    /// cell as `attach_ok_cancel`, or a queued Help after Cancel/X
    /// shows a zombie popup and a queued Test re-commits the draft
    /// and surfaces a zombie error popup. Source pin (the callbacks
    /// need a live window): every IF site passes one shared cell to
    /// both attach helpers, Test checks it before running AND again
    /// before its popup, Help checks it before notifying, and
    /// neither aux callback claims it (Test/Help leave the dialog
    /// live for OK/Cancel).
    #[test]
    fn if_chrome_aux_callbacks_share_close_guard() {
        let shell = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/dialog_shell.rs"),
        )
        .unwrap();
        assert_eq!(
            shell
                .matches(concat!(
                    "attach_if_chrome(&form, &hooks4, &close",
                    "_claimed,"
                ))
                .count(),
            4,
            "all four IF dialogs must pass the shared cell to attach_if_chrome"
        );
        assert_eq!(
            shell
                .matches(concat!(
                    "close_claimed.clone(),\n",
                    "                        &closed,"
                ))
                .count(),
            4,
            "the same cell must go to attach_ok_cancel at those sites"
        );
        let chrome = shell
            .split("fn attach_if_chrome")
            .nth(1)
            .unwrap()
            .split("\nfn open_edit_dialog")
            .next()
            .unwrap();
        assert_eq!(
            chrome.matches("if claimed_test.get() {").count(),
            2,
            "Test must check the guard before running and before its popup"
        );
        assert_eq!(
            chrome.matches("if claimed_help.get() {").count(),
            1,
            "Help must check the guard before its popup"
        );
        assert!(
            !chrome.contains(".set(true)") && !chrome.contains("claim_once"),
            "aux callbacks check the guard, never claim it"
        );
    }

    /// Load/import error audit: every "Cannot load/import {path}"
    /// surface in this file (Welcome recent pick, Open picker,
    /// recent-menu failure, Import picker) renders the untrusted
    /// path through the bounded escaped-line helper — verbatim, a
    /// newline/bidi/escape in a recorded or picked name could forge
    /// extra lines in the error box and the log. Ordinary paths
    /// render exactly as before (pinned in file_drop's tests).
    #[test]
    fn load_import_errors_render_bounded_escaped_path() {
        let shell = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/dialog_shell.rs"),
        )
        .unwrap();
        // Built with concat! so this test's own source does not
        // contain (and trip on) the verbatim needles.
        for verbatim in [
            concat!("Cannot load {", "path}:"),
            concat!("Cannot load {", "name}:"),
            concat!("Cannot import {", "name}:"),
            concat!("cannot load {", "path}:"),
            concat!("cannot load {", "name}:"),
            concat!("cannot import {", "name}:"),
        ] {
            assert!(
                !shell.contains(verbatim),
                "verbatim untrusted path in error text: {verbatim}"
            );
        }
        // Welcome + recent-menu (shown_path), Open + Import pickers
        // (shown_name): four helper renders feeding the surfaces.
        assert_eq!(
            shell
                .matches(concat!(
                    "let shown_path = crate::file_drop::",
                    "path_notice_line("
                ))
                .count(),
            2,
            "Welcome and recent-menu errors must render via path_notice_line"
        );
        assert_eq!(
            shell
                .matches(concat!(
                    "let shown_name = crate::file_drop::",
                    "path_notice_line("
                ))
                .count(),
            2,
            "Open and Import picker errors must render via path_notice_line"
        );
    }

    /// Save/schedule error audit: the save paths (Save As picker,
    /// close-time named save, close-time Save As picker) and the
    /// scheduler surfaces used to splice the picked/recorded/stored
    /// path — and error strings embedding it — verbatim into the
    /// log and dialog, unlike the load/import errors above. A
    /// newline/control/bidi char could forge extra lines and an
    /// extreme-length path could flood either surface. Ordinary
    /// text must render exactly as before.
    #[test]
    fn save_schedule_errors_render_bounded_escaped_lines() {
        // Helper: ordinary text untouched, controls/bidi escaped
        // onto one line, over-long text elided with head+tail kept.
        assert_eq!(
            bounded_display_line("/tmp/macro.mcr is read-only"),
            "/tmp/macro.mcr is read-only"
        );
        let forged = bounded_display_line("/tmp/a\nopenrecorder: fake\u{202e}b.mcr");
        assert!(!forged.contains('\n'), "{forged:?}");
        assert!(forged.contains("\\n"), "{forged:?}");
        assert!(!forged.contains('\u{202e}'), "{forged:?}");
        let long = format!("/tmp/{}/macro.mcr", "x".repeat(2000));
        let bounded = bounded_display_line(&long);
        assert!(bounded.chars().count() <= 384, "{}", bounded.len());
        assert!(bounded.starts_with("/tmp/"), "{bounded:?}");
        assert!(bounded.ends_with("/macro.mcr"), "{bounded:?}");
        let err = std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "/tmp/a\nb.mcr is read-only",
        );
        assert_eq!(
            bounded_error_line(&err),
            "/tmp/a\\nb.mcr is read-only"
        );

        // Source pin: no verbatim save/schedule splice remains.
        // Built with concat! so this test's own source does not
        // contain (and trip on) the verbatim needles.
        let shell = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/dialog_shell.rs"),
        )
        .unwrap();
        for verbatim in [
            concat!("cannot save {", "name}:"),
            concat!("cannot save {}", ": {e}"),
            concat!("cannot schedule {}", ": {e}"),
            concat!("cannot schedule {}", ": file not found\",\n                entry", ".file"),
            concat!("store_path().", "display()"),
            concat!("picked path {", "path:?}"),
        ] {
            assert!(
                !shell.contains(verbatim),
                "verbatim untrusted text in error surface: {verbatim}"
            );
        }
        // Save As picker + both close-time saves name the path
        // through the bounded helper.
        assert_eq!(
            shell
                .matches(concat!("cannot save {shown_save", "_name}: {error}"))
                .count(),
            1
        );
        assert_eq!(
            shell
                .matches(concat!("cannot save {}", ": {error}"))
                .count(),
            2
        );
    }

    /// Remaining error-text audit: the load/import paths bounded
    /// the named path but still spliced the error string itself
    /// verbatim (read errors embed the path, parse errors can
    /// embed file content), and the same verbatim splice remained
    /// on the dialog-failure, startup-gate, task-scheduler,
    /// licence-persist, exception-dialog-fallback, geometry,
    /// handoff and relaunch surfaces. The Save As picker error
    /// (the recorded residual) was already bounded; pin it here
    /// too so it cannot regress. Ordinary error text renders
    /// exactly as before (helper pinned above). The exception
    /// text and macro-authored message/prompt text stay verbatim
    /// by design: they are the multi-line diagnostic / authored
    /// content surface, not an error splice.
    #[test]
    fn remaining_error_surfaces_render_bounded_escaped_lines() {
        let shell = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/dialog_shell.rs"),
        )
        .unwrap();
        // Built with concat! so this test's own source does not
        // contain (and trip on) the verbatim needles.
        for verbatim in [
            concat!("cannot {what}", ": {e}"),
            concat!("Could not {what}", ": {e}"),
            concat!("startup trial dialog", ": {e}"),
            concat!("cannot schedule macro", ": {e:?}"),
            concat!("Could not open the task scheduler", ": {e}"),
            concat!("failed to persist credentials", ": {e}"),
            concat!("cannot load {shown_path}", ": {e}"),
            concat!("Cannot load {shown_path}:\\n", "{e}"),
            concat!("cannot load {shown_name}", ": {e}"),
            concat!("Cannot load {shown_name}:\\n", "{e}"),
            concat!("cannot import {shown_name}", ": {e}"),
            concat!("Cannot import {shown_name}:\\n", "{e}"),
            concat!("cannot create exception dialog", ": {e}"),
            concat!("cannot show exception dialog", ": {e}"),
            concat!("(Could not show the exception dialog", ": {e})"),
            concat!("cannot persist window geometry", ": {e}"),
            concat!("cannot start {what}", ": {e}"),
            concat!("cannot relaunch as admin", ": {e}"),
        ] {
            assert!(
                !shell.contains(verbatim),
                "verbatim untrusted error text in surface: {verbatim}"
            );
        }
        // Welcome recent pick + Open picker + Import picker bound
        // their read/parse error string; the recent-menu failure
        // bounds its carried error string.
        assert_eq!(
            shell
                .matches(concat!("let error = bounded_display", "_line(&e);"))
                .count(),
            3
        );
        assert_eq!(
            shell
                .matches(concat!("let error = bounded_display", "_line(&error);"))
                .count(),
            1
        );
        // Dialog-failure report bounds once for log + dialog; the
        // exception-dialog create/show fallbacks, Save As picker,
        // both close-time saves and the schedule-failure surface
        // each bind their bounded error line.
        assert_eq!(
            shell
                .matches(concat!("let error = bounded_error", "_line(e);"))
                .count(),
            1
        );
        assert_eq!(
            shell
                .matches(concat!("let error = bounded_error", "_line(&e);"))
                .count(),
            6
        );
        // Save As picker: bounded name + bounded error in the log,
        // bounded error as the dialog body.
        let pick_save = shell
            .split("MenuOutcome::PickSaveFile =>")
            .nth(1)
            .expect("PickSaveFile arm")
            .split("MenuOutcome::")
            .next()
            .unwrap();
        assert!(
            pick_save.contains(concat!("let error = bounded_error", "_line(&e);")),
            "PickSaveFile error must be bounded"
        );
        assert!(
            pick_save.contains(concat!("cannot save {shown_save", "_name}: {error}")),
            "PickSaveFile log must name the bounded path and error"
        );
    }

    /// Handoff audit: Tools > Restart as administrator and Tools >
    /// Bind macros to hotkeys used to exit this instance as soon as
    /// the helper SPAWNED — cancelling the UAC/pkexec/osascript auth
    /// prompt (helper exits nonzero) or a launcher dying instantly
    /// took the recorder down with nothing in its place. The verdict
    /// must come from the helper's exit status (relay helpers) or
    /// grace-window survival (the launcher itself).
    #[test]
    fn handoff_verdict_reads_helper_exit_status() {
        #[cfg(unix)]
        {
            let mut ok = std::process::Command::new("true").spawn().unwrap();
            assert!(handoff_verdict(&mut ok, None));
            // Auth-cancel shape: helper exits nonzero.
            let mut cancelled = std::process::Command::new("false").spawn().unwrap();
            assert!(!handoff_verdict(&mut cancelled, None));
            // Launcher died instantly inside the grace window.
            let mut crashed = std::process::Command::new("false").spawn().unwrap();
            assert!(!handoff_verdict(
                &mut crashed,
                Some(std::time::Duration::from_secs(5))
            ));
            // Launcher forwarded to an already-running instance.
            let mut forwarded = std::process::Command::new("true").spawn().unwrap();
            assert!(handoff_verdict(
                &mut forwarded,
                Some(std::time::Duration::from_secs(5))
            ));
            // Launcher still running after the grace window = up.
            let mut running = std::process::Command::new("sleep")
                .arg("5")
                .spawn()
                .unwrap();
            assert!(handoff_verdict(
                &mut running,
                Some(std::time::Duration::from_millis(50))
            ));
            let _ = running.kill();
            let _ = running.wait();
        }
        #[cfg(windows)]
        {
            let mut ok = std::process::Command::new("cmd")
                .args(["/C", "exit", "0"])
                .spawn()
                .unwrap();
            assert!(handoff_verdict(&mut ok, None));
            let mut cancelled = std::process::Command::new("cmd")
                .args(["/C", "exit", "1"])
                .spawn()
                .unwrap();
            assert!(!handoff_verdict(&mut cancelled, None));
        }
    }

    /// Handoff audit: a relay helper that wedges (auth agent hung,
    /// wrapper stuck) must not hold the verdict forever — the
    /// monitor thread never queued `HandoffFinished`, so
    /// `HANDOFF_IN_FLIGHT` never cleared and every later
    /// Restart-as-administrator / Bind-hotkeys click was silently
    /// ignored. Past the relay bound the verdict is failure (this
    /// instance stays open) and the helper is killed + reaped.
    #[test]
    fn handoff_verdict_bounds_wedged_relay_helper() {
        #[cfg(unix)]
        {
            let mut wedged = std::process::Command::new("sleep")
                .arg("30")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
            let started = std::time::Instant::now();
            assert!(!handoff_verdict_bounded(
                &mut wedged,
                None,
                std::time::Duration::from_millis(100),
            ));
            assert!(
                started.elapsed() < std::time::Duration::from_secs(5),
                "wedged relay verdict took {:?}",
                started.elapsed()
            );
            // Killed and reaped, not left running or as a zombie
            // the caller still has to wait on.
            assert!(matches!(wedged.try_wait(), Ok(Some(_))));
        }
    }

    /// File-lifecycle audit: Yes -> Save() -> write fails (read-only /
    /// deleted directory / full disk) must NOT exit — the error dialog
    /// would otherwise be the last thing seen before the unsaved
    /// changes are lost. A cancelled Untitled Save-As picker must
    /// not exit either: Yes meant "save", so cancelling the picker
    /// aborts the close instead of discarding the document.
    /// Dirty-exit audit: the shell tick can fire inside a native
    /// prompt's modal loop (Windows/macOS) and drain a forwarded
    /// open/drop/reload that stacks a second prompt or swaps the
    /// document under the first — its answer then applies to a
    /// document it was never prompted about. The blocking-dialog
    /// latch must refuse nested dialogs (safe cancel) and release
    /// on both normal return and panic, or every later forwarded
    /// open would defer forever.
    #[test]
    fn blocking_dialog_latch_refuses_nested_and_releases() {
        assert!(!blocking_dialog_open());
        let outer = with_blocking_dialog(|| {
            assert!(blocking_dialog_open());
            // Nested prompt/picker: refused without running.
            let ran = Cell::new(false);
            assert_eq!(
                with_blocking_dialog(|| {
                    ran.set(true);
                    1
                }),
                None
            );
            assert!(!ran.get());
            2
        });
        assert_eq!(outer, Some(2));
        assert!(!blocking_dialog_open(), "latch released after return");

        let panicked = std::panic::catch_unwind(|| {
            with_blocking_dialog(|| panic!("prompt fault"));
        });
        assert!(panicked.is_err());
        assert!(!blocking_dialog_open(), "latch released after panic");
        // And the next dialog can open again.
        assert_eq!(with_blocking_dialog(|| 3), Some(3));
    }

    #[test]
    fn close_after_yes_save_failure_stays_open() {
        assert!(close_may_proceed_after_yes(SaveForClose::Saved));
        assert!(!close_may_proceed_after_yes(SaveForClose::PickerCancelled));
        assert!(!close_may_proceed_after_yes(SaveForClose::Failed));
    }

    /// File-ops audit: a non-UTF-8 picked path used to be skipped
    /// silently (eprintln only) at the `String`-typed browse sites —
    /// the picker just vanished. The pick must report the rejection
    /// and re-show the picker; cancelling the re-shown picker is a
    /// plain cancel. (The document Open/Save As/Import pickers no
    /// longer reject at all: they pass the `PathBuf` verbatim.)
    #[cfg(unix)]
    #[test]
    fn non_utf8_pick_reports_and_repicks() {
        use std::os::unix::ffi::OsStringExt;
        let bad = PathBuf::from(std::ffi::OsString::from_vec(b"/tmp/bad-\xff.mcr".to_vec()));
        let mut picks = vec![Some(bad), Some(PathBuf::from("/tmp/good.mcr"))].into_iter();
        let reports = Cell::new(0);
        let picked = pick_utf8_path(
            || picks.next().flatten(),
            |_| reports.set(reports.get() + 1),
        );
        assert_eq!(picked.as_deref(), Some("/tmp/good.mcr"));
        assert_eq!(reports.get(), 1);

        let bad = PathBuf::from(std::ffi::OsString::from_vec(b"/tmp/bad-\xff.mcr".to_vec()));
        let mut picks = vec![Some(bad), None].into_iter();
        let reports = Cell::new(0);
        let picked = pick_utf8_path(
            || picks.next().flatten(),
            |_| reports.set(reports.get() + 1),
        );
        assert_eq!(picked, None);
        assert_eq!(reports.get(), 1);
    }

    /// Elevated-relaunch audit: the Windows/macOS relays embed the
    /// open macro's path in a `String` command, so a non-UTF-8
    /// name must refuse the relaunch instead of handing the
    /// elevated instance a U+FFFD-mangled namesake while this
    /// instance exits. The Linux argv relay and UTF-8 / absent
    /// files never refuse.
    #[cfg(unix)]
    #[test]
    fn elevated_relaunch_refuses_non_utf8_file_only_for_string_commands() {
        use std::os::unix::ffi::OsStringExt;
        let bad = PathBuf::from(std::ffi::OsString::from_vec(b"/tmp/bad-\xff.mcr".to_vec()));
        assert!(elevated_relaunch_refuses_file(Some(&bad), true));
        assert!(!elevated_relaunch_refuses_file(Some(&bad), false));
        assert!(!elevated_relaunch_refuses_file(
            Some(Path::new("/tmp/good.mcr")),
            true
        ));
        assert!(!elevated_relaunch_refuses_file(None, true));
        // A line break is valid UTF-8 but cannot appear inside the
        // AppleScript string literal the macOS relay builds (and a
        // Windows path cannot contain one at all), so it is just as
        // unrepresentable in the string command as a non-UTF-8 name.
        assert!(elevated_relaunch_refuses_file(
            Some(Path::new("/tmp/bad\nname.mcr")),
            true
        ));
        assert!(elevated_relaunch_refuses_file(
            Some(Path::new("/tmp/bad\rname.mcr")),
            true
        ));
        assert!(!elevated_relaunch_refuses_file(
            Some(Path::new("/tmp/bad\nname.mcr")),
            false
        ));
    }

    /// Elevated-relaunch audit: the executable path is interpolated
    /// into the same Windows/macOS string command as the macro
    /// path, so an unrepresentable install path must refuse up
    /// front instead of naming a U+FFFD-mangled namesake and
    /// failing only via the hand-off verdict. The Linux argv relay
    /// never refuses, and paths the relays quote exactly (spaces,
    /// apostrophes, `$`, backticks, double quotes, non-ASCII) do
    /// not refuse either.
    #[cfg(unix)]
    #[test]
    fn elevated_relaunch_refuses_unrepresentable_exe_only_for_string_commands() {
        use std::os::unix::ffi::OsStringExt;
        let bad = PathBuf::from(std::ffi::OsString::from_vec(
            b"/tmp/bad-\xff/openrecorder".to_vec(),
        ));
        assert!(elevated_relaunch_refuses_exe(&bad, true));
        assert!(!elevated_relaunch_refuses_exe(&bad, false));
        assert!(elevated_relaunch_refuses_exe(
            Path::new("/tmp/bad\nname/openrecorder"),
            true
        ));
        assert!(elevated_relaunch_refuses_exe(
            Path::new("/tmp/bad\rname/openrecorder"),
            true
        ));
        assert!(!elevated_relaunch_refuses_exe(
            Path::new("/tmp/bad\nname/openrecorder"),
            false
        ));
        assert!(!elevated_relaunch_refuses_exe(
            Path::new("/tmp/it's $(x) `y` \"z\" ü/openrecorder"),
            true
        ));
    }

    /// Edit-dialog browse audit: every browse button whose result
    /// lands in a `String` command field (OPEN FILE, COPY FILE
    /// from/to, DELETE FILE, IF FILE EXISTS, PLAY MACRO) must route
    /// through the non-UTF-8 guard — reject with a report and
    /// re-pick, never hand the field a U+FFFD-lossy spelling that
    /// would be stored in the `.mcr` and later run against a
    /// different file. `CopyFileTo` is the save-dialog target; the
    /// rest are open-dialog targets. Cancelling the re-shown picker
    /// yields `None`, which the call sites treat as "leave the
    /// field untouched".
    #[cfg(unix)]
    #[test]
    fn edit_browse_targets_reject_non_utf8_and_repick() {
        use std::os::unix::ffi::OsStringExt;
        let bad = || PathBuf::from(std::ffi::OsString::from_vec(b"/tmp/bad-\xff.bin".to_vec()));
        for target in [
            BrowseTarget::FileOpenPath,
            BrowseTarget::CopyFileFrom,
            BrowseTarget::CopyFileTo,
            BrowseTarget::DelFilePath,
            BrowseTarget::IfFileExistsPath,
        ] {
            let mut open_picks =
                vec![Some(bad()), Some(PathBuf::from("/tmp/good.bin"))].into_iter();
            let mut save_picks =
                vec![Some(bad()), Some(PathBuf::from("/tmp/good.bin"))].into_iter();
            let open_calls = Cell::new(0);
            let save_calls = Cell::new(0);
            let reports = Cell::new(0);
            let picked = pick_browse_file_with(
                target,
                "",
                "",
                "",
                |_| {
                    open_calls.set(open_calls.get() + 1);
                    open_picks.next().flatten()
                },
                |_| {
                    save_calls.set(save_calls.get() + 1);
                    save_picks.next().flatten()
                },
                |_, _| OverwriteAnswer::Proceed,
                |_| reports.set(reports.get() + 1),
            );
            assert_eq!(picked.as_deref(), Some("/tmp/good.bin"), "{target:?}");
            assert_eq!(reports.get(), 1, "{target:?}");
            let (want_open, want_save) = if target == BrowseTarget::CopyFileTo {
                (0, 2)
            } else {
                (2, 0)
            };
            assert_eq!(open_calls.get(), want_open, "{target:?}");
            assert_eq!(save_calls.get(), want_save, "{target:?}");

            // Reject, then cancel the re-shown picker: plain cancel.
            let mut open_picks = vec![Some(bad()), None].into_iter();
            let mut save_picks = vec![Some(bad()), None].into_iter();
            let reports = Cell::new(0);
            let picked = pick_browse_file_with(
                target,
                "",
                "",
                "",
                |_| open_picks.next().flatten(),
                |_| save_picks.next().flatten(),
                |_, _| OverwriteAnswer::Proceed,
                |_| reports.set(reports.get() + 1),
            );
            assert_eq!(picked, None, "{target:?}");
            assert_eq!(reports.get(), 1, "{target:?}");
        }

        // PLAY MACRO browse shares the guard.
        let mut picks = vec![Some(bad()), Some(PathBuf::from("/tmp/good.mcr"))].into_iter();
        let reports = Cell::new(0);
        let picked = pick_play_macro_file_with(
            "",
            "",
            "",
            |_| picks.next().flatten(),
            |_| reports.set(reports.get() + 1),
        );
        assert_eq!(picked.as_deref(), Some("/tmp/good.mcr"));
        assert_eq!(reports.get(), 1);
    }

    /// Edit-dialog browse CR/LF audit: a picked path whose name
    /// carries a CR or LF (legal on Unix) is valid UTF-8, so it
    /// passed the non-UTF-8 guard — but the single-line field turns
    /// LF into a space and commit normalisation drops CR, so OK
    /// silently stored a mangled spelling naming a different (or
    /// no) file. Such picks must be reported and re-picked exactly
    /// like non-UTF-8 ones, on every String-field target including
    /// PLAY MACRO, and cancelling the re-shown picker leaves the
    /// field untouched.
    #[test]
    fn edit_browse_targets_reject_cr_lf_picks_and_repick() {
        for target in [
            BrowseTarget::FileOpenPath,
            BrowseTarget::CopyFileFrom,
            BrowseTarget::CopyFileTo,
            BrowseTarget::DelFilePath,
            BrowseTarget::IfFileExistsPath,
        ] {
            for bad in ["/tmp/two\nlines/a.bin", "/tmp/carriage\rreturn/a.bin"] {
                let mut open_picks = vec![
                    Some(PathBuf::from(bad)),
                    Some(PathBuf::from("/tmp/good.bin")),
                ]
                .into_iter();
                let mut save_picks = vec![
                    Some(PathBuf::from(bad)),
                    Some(PathBuf::from("/tmp/good.bin")),
                ]
                .into_iter();
                let reports = Cell::new(0);
                let picked = pick_browse_file_with(
                    target,
                    "",
                    "",
                    "",
                    |_| open_picks.next().flatten(),
                    |_| save_picks.next().flatten(),
                    |_, _| OverwriteAnswer::Proceed,
                    |_| reports.set(reports.get() + 1),
                );
                assert_eq!(
                    picked.as_deref(),
                    Some("/tmp/good.bin"),
                    "{target:?} {bad:?}"
                );
                assert_eq!(reports.get(), 1, "{target:?} {bad:?}");
            }
        }
        // PLAY MACRO browse shares the guard; cancel after the
        // rejection is a plain cancel.
        let mut picks = vec![Some(PathBuf::from("/tmp/two\nlines/a.mcr")), None].into_iter();
        let reports = Cell::new(0);
        let picked = pick_play_macro_file_with(
            "",
            "",
            "",
            |_| picks.next().flatten(),
            |_| reports.set(reports.get() + 1),
        );
        assert_eq!(picked, None);
        assert_eq!(reports.get(), 1);
    }

    /// Edit-dialog browse seeding: the picker starts in the folder
    /// the field already names (so a second Browse after a pick
    /// starts where the pick landed), falls back to the nearest
    /// existing ancestor when that folder is gone, and to the
    /// picker default for an empty/bare field. PLAY MACRO likewise.
    #[test]
    fn edit_browse_seeds_picker_from_current_field_folder() {
        let dir =
            std::env::temp_dir().join(format!("omr-browse-seed-field-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let macros = dir.join("macros");
        std::fs::create_dir_all(&macros).unwrap();

        for target in [
            BrowseTarget::FileOpenPath,
            BrowseTarget::CopyFileFrom,
            BrowseTarget::CopyFileTo,
            BrowseTarget::DelFilePath,
            BrowseTarget::IfFileExistsPath,
        ] {
            let seeds: std::cell::RefCell<Vec<Option<PathBuf>>> = Default::default();
            let current = macros.join("a.bin").to_string_lossy().into_owned();
            let picked = pick_browse_file_with(
                target,
                &current,
                &current,
                &current,
                |seed| {
                    seeds.borrow_mut().push(seed.map(Path::to_path_buf));
                    Some(PathBuf::from("/tmp/good.bin"))
                },
                |seed| {
                    seeds.borrow_mut().push(seed.map(Path::to_path_buf));
                    Some(PathBuf::from("/tmp/good.bin"))
                },
                |_, _| OverwriteAnswer::Proceed,
                |_| panic!("usable pick must not be reported"),
            );
            assert_eq!(picked.as_deref(), Some("/tmp/good.bin"), "{target:?}");
            assert_eq!(seeds.into_inner(), vec![Some(macros.clone())], "{target:?}");
        }

        // Deleted folder: nearest existing ancestor, never the
        // nonexistent folder. Empty field: picker default.
        let gone = macros.join("gone").join("a.mcr");
        let seeds: std::cell::RefCell<Vec<Option<PathBuf>>> = Default::default();
        let picked = pick_play_macro_file_with(
            &gone.to_string_lossy(),
            &gone.to_string_lossy(),
            &gone.to_string_lossy(),
            |seed| {
                seeds.borrow_mut().push(seed.map(Path::to_path_buf));
                None
            },
            |_| panic!("cancel must not be reported"),
        );
        assert_eq!(picked, None);
        assert_eq!(seeds.into_inner(), vec![Some(macros.clone())]);

        let seeds: std::cell::RefCell<Vec<Option<PathBuf>>> = Default::default();
        let picked = pick_play_macro_file_with(
            "",
            "",
            "",
            |seed| {
                seeds.borrow_mut().push(seed.map(Path::to_path_buf));
                None
            },
            |_| panic!("cancel must not be reported"),
        );
        assert_eq!(picked, None);
        assert_eq!(seeds.into_inner(), vec![None]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Edit-dialog browse seed-from-mangled-text audit: a stored
    /// path whose directory component carries a CR/LF is shown by
    /// the single-line field mangled (LF as a space, CR dropped by
    /// normalisation), and seeding the picker from that shown text
    /// opened it in the mangled namesake folder — or, with no
    /// namesake, an ancestor — instead of the file's real folder,
    /// even though OK keeps the untouched stored value verbatim.
    /// While the field is untouched the seed must come from the
    /// stored spelling on every target (PLAY MACRO included);
    /// text edited to a different file seeds from the typed
    /// spelling, a padded/quoted stored spelling still seeds the
    /// healed folder, and cancel returns `None` so the field (and
    /// its verbatim commit) stays untouched.
    #[cfg(unix)]
    #[test]
    fn edit_browse_seeds_from_stored_verbatim_when_field_mangled() {
        let dir = std::env::temp_dir().join(format!(
            "omr-browse-seed-mangled-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let lf_dir = dir.join("two\nlines");
        let lf_namesake = dir.join("two lines");
        let cr_dir = dir.join("carriage\rreturn");
        let cr_namesake = dir.join("carriagereturn");
        let plain = dir.join("plain");
        for d in [&lf_dir, &lf_namesake, &cr_dir, &cr_namesake, &plain] {
            std::fs::create_dir_all(d).unwrap();
        }

        for target in [
            BrowseTarget::FileOpenPath,
            BrowseTarget::CopyFileFrom,
            BrowseTarget::CopyFileTo,
            BrowseTarget::DelFilePath,
            BrowseTarget::IfFileExistsPath,
        ] {
            // Untouched LF field: shown with a space, seeded from
            // the stored LF folder, never the space namesake.
            // Cancel leaves the field untouched (`None`).
            let stored = lf_dir.join("a.bin").to_string_lossy().into_owned();
            let shown = stored.replace('\n', " ");
            let seeds: std::cell::RefCell<Vec<Option<PathBuf>>> = Default::default();
            let picked = pick_browse_file_with(
                target,
                &shown,
                &stored,
                &shown,
                |seed| {
                    seeds.borrow_mut().push(seed.map(Path::to_path_buf));
                    None
                },
                |seed| {
                    seeds.borrow_mut().push(seed.map(Path::to_path_buf));
                    None
                },
                |_, _| OverwriteAnswer::Proceed,
                |_| panic!("cancel must not be reported"),
            );
            assert_eq!(picked, None, "{target:?}");
            assert_eq!(seeds.into_inner(), vec![Some(lf_dir.clone())], "{target:?}");
        }

        // PLAY MACRO, untouched CR field: the field keeps the CR
        // and normalisation drops it, so the shown text names the
        // CR-less namesake; the seed is the stored CR folder.
        let stored = cr_dir.join("a.mcr").to_string_lossy().into_owned();
        let seeds: std::cell::RefCell<Vec<Option<PathBuf>>> = Default::default();
        let picked = pick_play_macro_file_with(
            &stored,
            &stored,
            &stored,
            |seed| {
                seeds.borrow_mut().push(seed.map(Path::to_path_buf));
                None
            },
            |_| panic!("cancel must not be reported"),
        );
        assert_eq!(picked, None);
        assert_eq!(seeds.into_inner(), vec![Some(cr_dir.clone())]);

        // Edited to a different file: the typed spelling seeds,
        // the stored verbatim folder no longer applies.
        let stored = lf_dir.join("a.mcr").to_string_lossy().into_owned();
        let edited = plain.join("b.mcr").to_string_lossy().into_owned();
        let seeds: std::cell::RefCell<Vec<Option<PathBuf>>> = Default::default();
        let picked = pick_play_macro_file_with(
            &edited,
            &stored,
            &stored.replace('\n', " "),
            |seed| {
                seeds.borrow_mut().push(seed.map(Path::to_path_buf));
                None
            },
            |_| panic!("cancel must not be reported"),
        );
        assert_eq!(picked, None);
        assert_eq!(seeds.into_inner(), vec![Some(plain.clone())]);

        // Padded/quoted stored spelling, untouched: seed the
        // healed real folder, not a quoted namesake or ancestor.
        let stored = format!(" \"{}\" ", plain.join("b.mcr").display());
        let seeds: std::cell::RefCell<Vec<Option<PathBuf>>> = Default::default();
        let picked = pick_play_macro_file_with(
            &stored,
            &stored,
            &stored,
            |seed| {
                seeds.borrow_mut().push(seed.map(Path::to_path_buf));
                None
            },
            |_| panic!("cancel must not be reported"),
        );
        assert_eq!(picked, None);
        assert_eq!(seeds.into_inner(), vec![Some(plain.clone())]);
        let _ = std::fs::remove_dir_all(&dir);

        // The real PLAY MACRO picker must receive the seed too:
        // `pick_open_file_in` once took the directory and handed
        // the native dialog `None`, so the computed seed never
        // reached the picker (the injected-picker tests above
        // cannot see that wiring).
        let src = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/dialog_shell.rs"),
        )
        .unwrap();
        let body = src
            .split("fn pick_open_file_in")
            .nth(1)
            .expect("picker present")
            .split("\n}\n")
            .next()
            .unwrap();
        let call = body.split("pick_file_dialog(").nth(1).expect("dialog call");
        assert!(
            call.contains("directory,"),
            "PLAY MACRO picker drops its seed directory"
        );
    }

    /// Edit-dialog browse seed-after-edit audit: the verbatim seed
    /// captured when the dialog opened must not win over a field
    /// the user has since edited to a different, valid folder.
    /// The plain different-folder edit already seeded from the
    /// typed spelling; the CR namesake edit did not — a stored
    /// CR directory edited to its CR-less namesake (or the
    /// reverse paste) normalises to the same text as the stored
    /// value, so the untouched check mistook the edit for the
    /// mangled display and seeded the folder captured at open
    /// instead of the one now in the field.
    #[cfg(unix)]
    #[test]
    fn edit_browse_seeds_from_edited_field_over_stored_verbatim() {
        let dir =
            std::env::temp_dir().join(format!("omr-browse-seed-edited-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cr_dir = dir.join("carriage\rreturn");
        let cr_namesake = dir.join("carriagereturn");
        let plain = dir.join("plain");
        for d in [&cr_dir, &cr_namesake, &plain] {
            std::fs::create_dir_all(d).unwrap();
        }

        for target in [
            BrowseTarget::FileOpenPath,
            BrowseTarget::CopyFileFrom,
            BrowseTarget::CopyFileTo,
            BrowseTarget::DelFilePath,
            BrowseTarget::IfFileExistsPath,
        ] {
            // Edited to a different valid folder: seed the typed
            // folder, never the one captured at dialog open.
            let stored = cr_dir.join("a.bin").to_string_lossy().into_owned();
            let edited = plain.join("b.bin").to_string_lossy().into_owned();
            let seeds: std::cell::RefCell<Vec<Option<PathBuf>>> = Default::default();
            let picked = pick_browse_file_with(
                target,
                &edited,
                &stored,
                &stored,
                |seed| {
                    seeds.borrow_mut().push(seed.map(Path::to_path_buf));
                    None
                },
                |seed| {
                    seeds.borrow_mut().push(seed.map(Path::to_path_buf));
                    None
                },
                |_, _| OverwriteAnswer::Proceed,
                |_| panic!("cancel must not be reported"),
            );
            assert_eq!(picked, None, "{target:?}");
            assert_eq!(seeds.into_inner(), vec![Some(plain.clone())], "{target:?}");

            // Edited from the stored CR folder to its CR-less
            // namesake: the field text changed, so the namesake
            // seeds even though both spellings normalise alike.
            let edited = cr_namesake.join("a.bin").to_string_lossy().into_owned();
            let seeds: std::cell::RefCell<Vec<Option<PathBuf>>> = Default::default();
            let picked = pick_browse_file_with(
                target,
                &edited,
                &stored,
                &stored,
                |seed| {
                    seeds.borrow_mut().push(seed.map(Path::to_path_buf));
                    None
                },
                |seed| {
                    seeds.borrow_mut().push(seed.map(Path::to_path_buf));
                    None
                },
                |_, _| OverwriteAnswer::Proceed,
                |_| panic!("cancel must not be reported"),
            );
            assert_eq!(picked, None, "{target:?}");
            assert_eq!(
                seeds.into_inner(),
                vec![Some(cr_namesake.clone())],
                "{target:?}"
            );
        }

        // PLAY MACRO, same CR-namesake edit.
        let stored = cr_dir.join("a.mcr").to_string_lossy().into_owned();
        let edited = cr_namesake.join("a.mcr").to_string_lossy().into_owned();
        let seeds: std::cell::RefCell<Vec<Option<PathBuf>>> = Default::default();
        let picked = pick_play_macro_file_with(
            &edited,
            &stored,
            &stored,
            |seed| {
                seeds.borrow_mut().push(seed.map(Path::to_path_buf));
                None
            },
            |_| panic!("cancel must not be reported"),
        );
        assert_eq!(picked, None);
        assert_eq!(seeds.into_inner(), vec![Some(cr_namesake.clone())]);

        // Reverse paste: stored CR-less, field edited to the CR
        // folder — the typed CR folder seeds.
        let seeds: std::cell::RefCell<Vec<Option<PathBuf>>> = Default::default();
        let picked = pick_play_macro_file_with(
            &stored,
            &edited,
            &edited,
            |seed| {
                seeds.borrow_mut().push(seed.map(Path::to_path_buf));
                None
            },
            |_| panic!("cancel must not be reported"),
        );
        assert_eq!(picked, None);
        assert_eq!(seeds.into_inner(), vec![Some(cr_dir.clone())]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// COPY FILE browse "To" ordering audit: the save-dialog target
    /// ran the overwrite confirm inside `pick_save_path` and only
    /// afterwards rejected a non-UTF-8 pick in `pick_utf8_path`, so
    /// picking an existing non-UTF-8 file asked "replace it?" first
    /// and told the user the path was unusable only after they said
    /// yes. The certain rejection must run before the confirm: the
    /// confirm never sees the non-UTF-8 pick, while a UTF-8 pick
    /// still goes through the overwrite confirm as before.
    #[cfg(unix)]
    #[test]
    fn copy_file_to_rejects_non_utf8_before_overwrite_confirm() {
        use std::os::unix::ffi::OsStringExt;
        let bad = PathBuf::from(std::ffi::OsString::from_vec(b"/tmp/bad-\xff.bin".to_vec()));
        let good = PathBuf::from("/tmp/good.bin");
        let mut save_picks = vec![Some(bad.clone()), Some(good.clone())].into_iter();
        let confirmed: std::cell::RefCell<Vec<PathBuf>> = std::cell::RefCell::new(Vec::new());
        let reports = Cell::new(0);
        let picked = pick_browse_file_with(
            BrowseTarget::CopyFileTo,
            "",
            "",
            "",
            |_| panic!("CopyFileTo must not use the open picker"),
            |_| save_picks.next().flatten(),
            |path, _| {
                confirmed.borrow_mut().push(path.to_path_buf());
                OverwriteAnswer::Proceed
            },
            |_| reports.set(reports.get() + 1),
        );
        assert_eq!(picked.as_deref(), Some("/tmp/good.bin"));
        assert_eq!(reports.get(), 1);
        // The overwrite confirm only ever sees the usable pick.
        assert_eq!(confirmed.into_inner(), vec![good]);

        // A UTF-8 pick still goes through the overwrite confirm: a
        // "No" there re-shows the picker exactly as before.
        let mut save_picks = vec![
            Some(PathBuf::from("/tmp/existing.bin")),
            Some(PathBuf::from("/tmp/other.bin")),
        ]
        .into_iter();
        let confirmed: std::cell::RefCell<Vec<PathBuf>> = std::cell::RefCell::new(Vec::new());
        let picked = pick_browse_file_with(
            BrowseTarget::CopyFileTo,
            "",
            "",
            "",
            |_| panic!("CopyFileTo must not use the open picker"),
            |_| save_picks.next().flatten(),
            |path, _| {
                let mut seen = confirmed.borrow_mut();
                seen.push(path.to_path_buf());
                if seen.len() == 1 {
                    OverwriteAnswer::Repick
                } else {
                    OverwriteAnswer::Proceed
                }
            },
            |_| panic!("UTF-8 picks must not be reported"),
        );
        assert_eq!(picked.as_deref(), Some("/tmp/other.bin"));
        assert_eq!(
            confirmed.into_inner(),
            vec![
                PathBuf::from("/tmp/existing.bin"),
                PathBuf::from("/tmp/other.bin")
            ]
        );
    }

    /// File-ops audit: the fallback (typed-path) save prompt checked
    /// existence of the TYPED name, but `DefaultExt` appends `.mcr`/
    /// `.exe` afterwards — typing `foo` could silently overwrite an
    /// existing `foo.mcr` with no prompt, or prompt about `foo` while
    /// writing `foo.mcr`. The overwrite confirm must see the FINAL
    /// path, and No must re-show the picker. It must also learn
    /// whether the extension was appended: a native picker that
    /// returned the extensionless typed name confirmed (if anything)
    /// that name, not the appended final path, so the appended case
    /// prompts in `confirm_save_overwrite` on every platform while
    /// the un-appended case keeps relying on the native prompt off
    /// Windows (no double-ask).
    #[test]
    fn save_pick_confirms_final_default_ext_path() {
        let mut picks = vec![
            Some(PathBuf::from("/tmp/foo")),
            Some(PathBuf::from("/tmp/bar.mcr")),
        ]
        .into_iter();
        let mut confirmed: Vec<(PathBuf, bool)> = Vec::new();
        let picked = pick_save_path(
            || picks.next().flatten(),
            Some("mcr"),
            |_| OverwriteAnswer::Proceed,
            |path, appended| {
                confirmed.push((path.to_path_buf(), appended));
                if confirmed.len() == 1 {
                    OverwriteAnswer::Repick
                } else {
                    OverwriteAnswer::Proceed
                }
            },
        );
        assert_eq!(picked, Some(PathBuf::from("/tmp/bar.mcr")));
        assert_eq!(
            confirmed,
            vec![
                (PathBuf::from("/tmp/foo.mcr"), true),
                (PathBuf::from("/tmp/bar.mcr"), false)
            ]
        );

        // Prompt policy: an existing appended final path prompts
        // even where the native dialog prompts (Linux/macOS, no
        // fallback); an existing un-appended path there was already
        // confirmed natively; Windows and the typed-path fallback
        // always prompt; a plain missing final path never does.
        assert!(overwrite_prompt_needed(true, false, false, true, false));
        assert!(!overwrite_prompt_needed(true, false, false, false, false));
        assert!(overwrite_prompt_needed(true, false, true, false, false));
        assert!(overwrite_prompt_needed(true, true, false, false, false));
        assert!(!overwrite_prompt_needed(false, true, true, true, false));
        // A symlink to an existing target prompts even where the
        // native dialog already confirmed: it named only the
        // link, not the target the write replaces.
        assert!(overwrite_prompt_needed(true, false, false, false, true));
        // A dangling symlink (`exists` follows the link, so it
        // reads as missing) prompts on every platform too: the
        // write creates its differently-named target, which no
        // native prompt named.
        assert!(overwrite_prompt_needed(false, false, false, false, true));

        // Abort (prompt helper unavailable) cancels the whole pick
        // instead of looping the picker forever.
        let picked = pick_save_path(
            || Some(PathBuf::from("/tmp/foo")),
            Some("exe"),
            |_| OverwriteAnswer::Proceed,
            |_, _| OverwriteAnswer::Abort,
        );
        assert_eq!(picked, None);

        // A certain rejection (`validate`) runs before the overwrite
        // confirm: neither a Repick nor an Abort verdict may let the
        // confirm see the rejected final path. This is the ordering
        // the COPY FILE non-UTF-8 target and the compile-output
        // source check rely on.
        let mut picks = vec![
            Some(PathBuf::from("/tmp/rejected")),
            Some(PathBuf::from("/tmp/accepted")),
        ]
        .into_iter();
        let mut confirmed: Vec<PathBuf> = Vec::new();
        let picked = pick_save_path(
            || picks.next().flatten(),
            Some("exe"),
            |path| {
                if path == Path::new("/tmp/rejected.exe") {
                    OverwriteAnswer::Repick
                } else {
                    OverwriteAnswer::Proceed
                }
            },
            |path, _| {
                confirmed.push(path.to_path_buf());
                OverwriteAnswer::Proceed
            },
        );
        assert_eq!(picked, Some(PathBuf::from("/tmp/accepted.exe")));
        assert_eq!(confirmed, vec![PathBuf::from("/tmp/accepted.exe")]);

        let picked = pick_save_path(
            || Some(PathBuf::from("/tmp/rejected")),
            Some("exe"),
            |_| OverwriteAnswer::Abort,
            |_, _| panic!("confirm must not run for a rejected pick"),
        );
        assert_eq!(picked, None);
    }

    /// The native save picker confirms overwriting a symlink by
    /// naming only the link, while the write keeps the link and
    /// replaces its differently-named target. The app-level
    /// confirm must therefore run for a symlink pick on every
    /// platform and name that target. A dangling link is the
    /// same surprise one step earlier: nothing exists to
    /// replace, but the write silently creates the target —
    /// possibly in another directory — so the confirm must name
    /// the file it will create instead of claiming an overwrite.
    /// A plain path keeps the plain message.
    #[cfg(unix)]
    #[test]
    fn overwrite_confirm_names_symlink_target() {
        let dir = std::env::temp_dir().join(format!("or_overwrite_link_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("real-output.exe");
        std::fs::write(&target, b"old").unwrap();
        let link = dir.join("out.exe");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        assert_eq!(overwrite_symlink_target(&link), Some(target.clone()));
        let message = overwrite_confirm_message(&link, Some(&target));
        assert!(
            message.contains(&format!("symlink to \"{}\"", target.display())),
            "confirm must name the target it replaces: {message}"
        );
        assert!(message.contains(&link.display().to_string()), "{message}");

        // Plain existing file: no target note, message unchanged.
        assert_eq!(overwrite_symlink_target(&target), None);
        let message = overwrite_confirm_message(&target, None);
        assert!(!message.contains("symlink"), "{message}");

        // Plain missing path: no target, no prompt (see the
        // prompt-policy asserts above).
        assert_eq!(overwrite_symlink_target(&dir.join("plain-missing.exe")), None);

        // Dangling link into another directory: the confirm
        // names the target the write will create there, and
        // does not claim anything already exists to replace.
        let sub = dir.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(dir.join("elsewhere")).unwrap();
        let dangling = sub.join("dangling.exe");
        std::os::unix::fs::symlink("../elsewhere/missing.exe", &dangling).unwrap();
        let created = sub.join("../elsewhere/missing.exe");
        assert_eq!(overwrite_symlink_target(&dangling), Some(created.clone()));
        let message = overwrite_confirm_message(&dangling, Some(&created));
        assert!(
            message.contains(&format!("symlink to \"{}\"", created.display())),
            "confirm must name the target it creates: {message}"
        );
        assert!(message.contains(&dangling.display().to_string()), "{message}");
        assert!(message.contains("does not exist yet"), "{message}");
        assert!(message.contains("create it"), "{message}");
        assert!(!message.contains("already exists"), "{message}");
        assert!(!message.contains("replace it"), "{message}");
        // The `..` target spelling still hides where the file
        // lands; the body names the resolved landing path too.
        let landing = dir
            .join("elsewhere")
            .canonicalize()
            .unwrap()
            .join("missing.exe");
        assert!(
            message.contains(&format!("resolves to \"{}\"", landing.display())),
            "confirm must name the landing path: {message}"
        );

        // A symlinked parent directory hides the landing file
        // the same way: `linkdir/out.exe` replaces
        // `realdir/out.exe`, so a confirm that runs names both.
        let realdir = dir.join("realdir");
        std::fs::create_dir_all(&realdir).unwrap();
        let realdir = realdir.canonicalize().unwrap();
        std::fs::write(realdir.join("out.exe"), b"old").unwrap();
        let linkdir = dir.join("linkdir");
        std::os::unix::fs::symlink(&realdir, &linkdir).unwrap();
        let via_parent = linkdir.join("out.exe");
        assert_eq!(overwrite_symlink_target(&via_parent), None);
        let message = overwrite_confirm_message(&via_parent, None);
        assert!(
            message.contains(&format!(
                "resolves to \"{}\"",
                realdir.join("out.exe").display()
            )),
            "confirm must name the landing file: {message}"
        );
        assert!(message.contains(&via_parent.display().to_string()), "{message}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Compile-dialog audit: the typed-path fallback picker pre-fills
    /// the home directory WITH a trailing separator (`~/`), so
    /// pressing OK without typing a file name returned a directory
    /// path — and `pick_save_path` then appended the `DefaultExt`
    /// to the raw string, compiling to a hidden `~/.exe` (likewise
    /// `/` -> `/.exe`, `.` -> `..exe`, `foo/..` -> `foo/...exe`)
    /// while reporting "Build successful" for a file the user never
    /// named and cannot find. The compile CLI already rejects
    /// `-o` values with no file name; the save pick must re-show
    /// the picker for directory-like picks instead, including an
    /// existing directory whose name already carries the extension
    /// (which previously got an overwrite prompt for a directory).
    #[test]
    fn save_pick_reprompts_for_directory_like_paths() {
        let dir = std::env::temp_dir().join(format!("or_save_pick_dir_{}", std::process::id()));
        let exe_dir = dir.join("already.exe");
        std::fs::create_dir_all(&exe_dir).unwrap();
        let mut picks = vec![
            Some(PathBuf::from("/home/user/")),
            Some(PathBuf::from("/tmp")),
            Some(PathBuf::from(".")),
            Some(PathBuf::from("..")),
            Some(PathBuf::from("/")),
            Some(PathBuf::from("foo/..")),
            Some(PathBuf::from("foo/.")),
            Some(exe_dir.clone()),
            Some(PathBuf::from("/tmp/real")),
        ]
        .into_iter();
        let mut confirmed: Vec<PathBuf> = Vec::new();
        let picked = pick_save_path(
            || picks.next().flatten(),
            Some("exe"),
            |_| OverwriteAnswer::Proceed,
            |path, _| {
                confirmed.push(path.to_path_buf());
                OverwriteAnswer::Proceed
            },
        );
        assert_eq!(picked, Some(PathBuf::from("/tmp/real.exe")));
        // The overwrite confirm only ever sees the real final path.
        assert_eq!(confirmed, vec![PathBuf::from("/tmp/real.exe")]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Scheduler/compile-dialog audit: the compile CLI and the
    /// file-level `compile_macro` API both refuse `-o` naming the
    /// input `.mcr` (it would overwrite the source with exe bytes),
    /// but the UI `file.compile-exe` path compiled the live document
    /// through `compile_commands` with no source check — typing the
    /// open macro's own `foo.mcr` name in the save picker (typed
    /// extension overrides the `*.exe` filter) destroyed the source
    /// file on disk. The dialog must reject that pick, including
    /// `./`/`..` spellings, while a different output (or an unsaved
    /// document with no source path) compiles as before.
    #[test]
    fn compile_dialog_rejects_output_naming_open_macro() {
        let tmp = std::env::temp_dir().join(format!("or_compile_reject_{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let runner = compile_pick_test_runner(&tmp);
        let source_path = tmp.join("foo.mcr");
        std::fs::write(&source_path, "DELAY : 1\n").unwrap();
        let source = Some(source_path.as_path());
        assert!(compile_output_rejection(&source_path, source, &runner).is_some());
        assert!(compile_output_rejection(&tmp.join("./foo.mcr"), source, &runner).is_some());
        assert!(compile_output_rejection(&tmp.join("other/../foo.mcr"), source, &runner).is_some());
        assert!(compile_output_rejection(&tmp.join("foo.exe"), source, &runner).is_none());
        assert!(compile_output_rejection(&source_path, None, &runner).is_none());

        // The other certainly-doomed picks the compile CLI
        // refuses before its overwrite prompt must also refuse
        // at the picker's validate step, instead of asking the
        // user to confirm replacing the file (and showing the
        // trial reminder) for a compile that then fails in
        // `compile_commands`: the runner template itself, a
        // hard-linked output, and a missing output directory.
        let msg = compile_output_rejection(&runner, source, &runner)
            .expect("runner template pick must be rejected");
        assert!(msg.contains("runner template"), "{msg}");
        let linked = tmp.join("linked.exe");
        std::fs::write(&linked, b"LINKED").unwrap();
        std::fs::hard_link(&linked, tmp.join("linked-other.exe")).unwrap();
        let msg = compile_output_rejection(&linked, source, &runner)
            .expect("hard-linked pick must be rejected");
        assert!(msg.contains("hard-linked"), "{msg}");
        let msg = compile_output_rejection(&tmp.join("no-dir/out.exe"), source, &runner)
            .expect("missing-directory pick must be rejected");
        assert!(msg.contains("does not exist"), "{msg}");
        std::fs::remove_dir_all(&tmp).ok();
    }

    fn compile_pick_test_runner(dir: &Path) -> PathBuf {
        let runner = dir.join("runner-fake");
        let mut template = b"\x7fELF\x02\x01\x01\x00FAKE-ELF".to_vec();
        template.extend_from_slice(app::RUNNER_TEMPLATE_MARKER);
        std::fs::write(&runner, &template).unwrap();
        runner
    }

    /// Compile-dialog snapshot audit: the GUI path used to snapshot
    /// the output only at compile entry — after the save dialog's
    /// overwrite confirm and after the trial-cap reminder — so a
    /// file appearing after a no-existing-output pick, or swapped
    /// in for the confirmed file, while those dialogs were open
    /// was snapshotted as the confirmed file and clobbered
    /// unasked. The snapshot must be taken at the confirm (before
    /// the prompt, like the compile CLI) and threaded to the
    /// compile: either divergence refuses with the current file
    /// untouched, while the unchanged confirmed file and a still
    /// absent output compile as before.
    /// Save-As snapshot audit: like the compile export, the
    /// document save pick must capture the target's before-state
    /// before the overwrite confirm runs — a file created while
    /// that prompt is open differs from the returned snapshot
    /// (so `save_as_file_expecting` refuses it), and a "No"
    /// re-pick returns the second path's snapshot, not the
    /// rejected one's.
    #[test]
    fn save_pick_snapshots_at_overwrite_confirm() {
        let tmp =
            std::env::temp_dir().join(format!("or_save_pick_snapshot_{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();

        // Absent at the pick, created during the confirm: the
        // snapshot still describes the absent file.
        let appeared = tmp.join("appeared.mcr");
        let _ = std::fs::remove_file(&appeared);
        let (output, snapshot) = pick_save_path_capturing(
            || Some(appeared.clone()),
            Some("mcr"),
            |_| OverwriteAnswer::Proceed,
            |path, _| {
                std::fs::write(path, b"CREATED-DURING-CONFIRM").unwrap();
                OverwriteAnswer::Proceed
            },
            crate::file_watch::capture_disk_snapshot,
        )
        .unwrap();
        assert_eq!(output, appeared);
        assert!(
            !snapshot.matches_current(&appeared),
            "snapshot must predate the confirm-time creation"
        );

        // Re-pick: the returned snapshot describes the accepted
        // path's confirm-time state.
        let rejected = tmp.join("rejected.mcr");
        let accepted = tmp.join("accepted.mcr");
        std::fs::write(&rejected, b"REJECTED").unwrap();
        let _ = std::fs::remove_file(&accepted);
        let mut picks = vec![Some(rejected.clone()), Some(accepted.clone())].into_iter();
        let confirms = Cell::new(0);
        let (output, snapshot) = pick_save_path_capturing(
            || picks.next().flatten(),
            Some("mcr"),
            |_| OverwriteAnswer::Proceed,
            |_, _| {
                confirms.set(confirms.get() + 1);
                if confirms.get() == 1 {
                    OverwriteAnswer::Repick
                } else {
                    OverwriteAnswer::Proceed
                }
            },
            crate::file_watch::capture_disk_snapshot,
        )
        .unwrap();
        assert_eq!(output, accepted);
        assert!(snapshot.matches_current(&accepted));
        std::fs::remove_dir_all(&tmp).ok();
    }

    /// Save-As gate ordering: a pick the guarded writer certainly
    /// refuses — an existing read-only file, a non-regular node, a
    /// target whose directory does not exist (including a dangling
    /// link into one) — must be reported and re-picked at the
    /// picker's validate step, BEFORE the overwrite confirm. Asking
    /// "replace it?" first and only then failing the write reads as
    /// a confirmed overwrite that never happened, and the failed
    /// Save-As tail has already re-pointed the document at the
    /// unwritable target. Writable existing and fresh picks still
    /// reach the confirm unchanged.
    #[test]
    fn save_pick_rejects_unwritable_targets_before_overwrite_confirm() {
        let tmp = std::env::temp_dir().join(format!("or_save_pick_reject_{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();

        let read_only = tmp.join("read-only.mcr");
        std::fs::write(&read_only, b"LOCKED").unwrap();
        let mut perms = std::fs::metadata(&read_only).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&read_only, perms).unwrap();
        let missing_dir = tmp.join("no-such-dir").join("out.mcr");
        let good = tmp.join("good.mcr");
        std::fs::write(&good, b"GOOD").unwrap();

        let mut picks = vec![
            Some(read_only.clone()),
            Some(missing_dir.clone()),
            Some(good.clone()),
        ]
        .into_iter();
        let mut confirmed: Vec<PathBuf> = Vec::new();
        let mut reports: Vec<String> = Vec::new();
        let picked = pick_save_file_with(
            || picks.next().flatten(),
            |path, _| {
                confirmed.push(path.to_path_buf());
                OverwriteAnswer::Proceed
            },
            |msg| reports.push(msg.to_string()),
        );
        assert_eq!(picked.map(|(path, _)| path), Some(good.clone()));
        // The overwrite confirm only ever sees the writable pick.
        assert_eq!(confirmed, vec![good]);
        assert_eq!(reports.len(), 2, "{reports:?}");
        assert!(reports[0].contains("read-only"), "{}", reports[0]);
        assert!(reports[1].contains("does not exist"), "{}", reports[1]);
        // The refused file is untouched.
        assert_eq!(std::fs::read(&read_only).unwrap(), b"LOCKED");

        #[cfg(unix)]
        {
            // A dangling link into a missing directory prompts
            // "create it?" at the overwrite confirm (symlink picks
            // always confirm) — the create can never land, so it
            // is refused before that question, like a FIFO node
            // the writer will not replace.
            let dangling = tmp.join("dangling.mcr");
            std::os::unix::fs::symlink(&missing_dir, &dangling).unwrap();
            let fifo = tmp.join("fifo.mcr");
            assert!(
                std::process::Command::new("mkfifo")
                    .arg(&fifo)
                    .status()
                    .unwrap()
                    .success()
            );
            let fresh = tmp.join("fresh.mcr");
            let mut picks = vec![Some(dangling), Some(fifo), Some(fresh.clone())].into_iter();
            let mut confirmed: Vec<PathBuf> = Vec::new();
            let mut reports: Vec<String> = Vec::new();
            let picked = pick_save_file_with(
                || picks.next().flatten(),
                |path, _| {
                    confirmed.push(path.to_path_buf());
                    OverwriteAnswer::Proceed
                },
                |msg| reports.push(msg.to_string()),
            );
            assert_eq!(picked.map(|(path, _)| path), Some(fresh.clone()));
            assert_eq!(confirmed, vec![fresh]);
            assert_eq!(reports.len(), 2, "{reports:?}");
            assert!(reports[0].contains("does not exist"), "{}", reports[0]);
            assert!(reports[1].contains("not a regular file"), "{}", reports[1]);
        }

        let mut perms = std::fs::metadata(&read_only).unwrap().permissions();
        perms.set_readonly(false);
        std::fs::set_permissions(&read_only, perms).unwrap();
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn compile_pick_snapshots_at_overwrite_confirm() {
        let tmp =
            std::env::temp_dir().join(format!("or_compile_pick_snapshot_{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let runner = compile_pick_test_runner(&tmp);
        let commands = eng::mcr::parse_commands("DELAY : 1\n").unwrap();
        let settings = eng::CompiledExeSettings::default();
        let compile = |output: &Path, expectation: &app::CompileOutputExpectation| {
            app::compile_commands_with_expectation(
                &commands,
                output,
                &runner,
                &settings,
                true,
                expectation,
            )
        };

        // Absent at the pick, created while the confirm dialog is
        // open: the confirm-time snapshot is "missing", so the
        // compile refuses instead of clobbering the new file.
        let appeared = tmp.join("appeared.exe");
        let (output, expectation) = pick_compile_output_path(
            || Some(appeared.clone()),
            |_| OverwriteAnswer::Proceed,
            |path, _| {
                std::fs::write(path, b"CREATED-DURING-CONFIRM").unwrap();
                OverwriteAnswer::Proceed
            },
        )
        .unwrap();
        assert_eq!(output, appeared);
        let err = compile(&output, &expectation).unwrap_err();
        assert!(
            format!("{err:#}").contains("already exists"),
            "unexpected error: {err:#}"
        );
        assert_eq!(
            std::fs::read(&appeared).unwrap(),
            b"CREATED-DURING-CONFIRM"
        );

        // Confirmed existing file swapped after the pick returns
        // (the trial-reminder window): refuse, swapped file kept.
        let swapped = tmp.join("swapped.exe");
        std::fs::write(&swapped, b"CONFIRMED").unwrap();
        let (output, expectation) = pick_compile_output_path(
            || Some(swapped.clone()),
            |_| OverwriteAnswer::Proceed,
            |_, _| OverwriteAnswer::Proceed,
        )
        .unwrap();
        std::fs::remove_file(&swapped).unwrap();
        std::fs::write(&swapped, b"SWAPPED-AFTER-CONFIRM").unwrap();
        let err = compile(&output, &expectation).unwrap_err();
        assert!(
            format!("{err:#}").contains("changed"),
            "unexpected error: {err:#}"
        );
        assert_eq!(std::fs::read(&swapped).unwrap(), b"SWAPPED-AFTER-CONFIRM");

        // Unchanged confirmed file: overwrite proceeds.
        let (output, expectation) = pick_compile_output_path(
            || Some(swapped.clone()),
            |_| OverwriteAnswer::Proceed,
            |_, _| OverwriteAnswer::Proceed,
        )
        .unwrap();
        compile(&output, &expectation).unwrap();
        assert_ne!(std::fs::read(&swapped).unwrap(), b"SWAPPED-AFTER-CONFIRM");

        // Still-absent output: created as before.
        let fresh = tmp.join("fresh.exe");
        let (output, expectation) = pick_compile_output_path(
            || Some(fresh.clone()),
            |_| OverwriteAnswer::Proceed,
            |_, _| OverwriteAnswer::Proceed,
        )
        .unwrap();
        compile(&output, &expectation).unwrap();
        assert!(fresh.exists());
        std::fs::remove_dir_all(&tmp).ok();
    }

    /// The snapshot follows the final pick: a "No" at the
    /// overwrite confirm discards the first path's snapshot, so
    /// compiling the re-picked output is judged against the
    /// re-picked path's confirm-time state, not the rejected one.
    /// Cancel/abort yield no pick at all.
    #[test]
    fn compile_pick_snapshot_follows_repick() {
        let tmp =
            std::env::temp_dir().join(format!("or_compile_pick_repick_{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let runner = compile_pick_test_runner(&tmp);
        let rejected = tmp.join("rejected.exe");
        std::fs::write(&rejected, b"REJECTED").unwrap();
        let accepted = tmp.join("accepted.exe");
        let mut picks = vec![Some(rejected.clone()), Some(accepted.clone())].into_iter();
        let confirms = Cell::new(0);
        let (output, expectation) = pick_compile_output_path(
            || picks.next().flatten(),
            |_| OverwriteAnswer::Proceed,
            |_, _| {
                confirms.set(confirms.get() + 1);
                if confirms.get() == 1 {
                    OverwriteAnswer::Repick
                } else {
                    OverwriteAnswer::Proceed
                }
            },
        )
        .unwrap();
        assert_eq!(output, accepted);
        let commands = eng::mcr::parse_commands("DELAY : 1\n").unwrap();
        app::compile_commands_with_expectation(
            &commands,
            &output,
            &runner,
            &eng::CompiledExeSettings::default(),
            true,
            &expectation,
        )
        .unwrap();
        assert!(accepted.exists());
        assert_eq!(std::fs::read(&rejected).unwrap(), b"REJECTED");

        // Cancelled picker and aborted confirm: no pick, and the
        // confirm never runs for a cancel.
        assert!(pick_compile_output_path(
            || None,
            |_| OverwriteAnswer::Proceed,
            |_, _| panic!("confirm must not run for a cancelled pick"),
        )
        .is_none());
        assert!(pick_compile_output_path(
            || Some(tmp.join("aborted.exe")),
            |_| OverwriteAnswer::Proceed,
            |_, _| OverwriteAnswer::Abort,
        )
        .is_none());
        std::fs::remove_dir_all(&tmp).ok();
    }

    /// Compile-dialog size audit: the reader-cap size guard ran
    /// only inside the compile — after the save picker and its
    /// overwrite confirm — so an oversize compile asked the user
    /// to pick (and possibly confirm replacing) a destination and
    /// only then failed on size. Nothing was clobbered, but the
    /// question was asked for a compile that could not proceed.
    /// The preflight must reject before the pick runs, with the
    /// size error naming no unchosen file; a missing runner keeps
    /// its exact message, also before the pick; and a compile
    /// that fits still picks, with Cancel staying silent.
    #[test]
    fn compile_preflight_rejects_oversize_before_pick() {
        let tmp =
            std::env::temp_dir().join(format!("or_compile_preflight_{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let runner = compile_pick_test_runner(&tmp);
        let commands = eng::mcr::parse_commands("DELAY : 1\n").unwrap();
        let settings = eng::CompiledExeSettings::default();

        // Oversize (tiny cap stands in for the real bound): the
        // pick — save dialog plus overwrite confirm — never runs.
        let picked = Cell::new(false);
        let err = preflight_then_pick(
            || compile_preflight(&commands, &settings, true, Some(runner.clone()), 1),
            |_| {
                picked.set(true);
                Some(())
            },
        )
        .unwrap_err();
        assert!(!picked.get(), "picker ran for an oversize compile");
        assert!(err.contains("too large"), "unexpected error: {err}");
        assert!(
            err.contains("the compiled macro"),
            "size error must not name an unchosen file: {err}"
        );

        // Missing runner: exact message, still before the pick.
        let err = preflight_then_pick(
            || compile_preflight(&commands, &settings, true, None, u64::MAX),
            |_| -> Option<()> { panic!("picker must not run without a runner template") },
        )
        .unwrap_err();
        assert_eq!(err, "Template file extp.etl is missing.");

        // Invalid runner template: rejected before the pick too,
        // instead of after the overwrite confirm.
        let bogus = tmp.join("bogus-runner");
        std::fs::write(&bogus, b"not an executable").unwrap();
        let err = preflight_then_pick(
            || compile_preflight(&commands, &settings, true, Some(bogus), u64::MAX),
            |_| -> Option<()> { panic!("picker must not run for an invalid template") },
        )
        .unwrap_err();
        assert!(err.contains("runner template"), "unexpected error: {err}");

        // Fits: the pick runs; Cancel stays a silent `None`, and
        // an accepted pick carries the exact validated template
        // bytes the compile will embed.
        let cancelled = preflight_then_pick(
            || compile_preflight(&commands, &settings, true, Some(runner.clone()), u64::MAX),
            |_| None::<()>,
        )
        .unwrap();
        assert!(cancelled.is_none());
        let (preflight, ()) = preflight_then_pick(
            || compile_preflight(&commands, &settings, true, Some(runner.clone()), u64::MAX),
            |_| Some(()),
        )
        .unwrap()
        .unwrap();
        assert_eq!(preflight.runner, runner);
        assert_eq!(preflight.template, std::fs::read(&runner).unwrap());
        std::fs::remove_dir_all(&tmp).ok();
    }

    /// Compile-options audit: abort and pause on the same chord
    /// can never compile (`compile_commands` rejects the pair,
    /// because the runner arms abort first and pause would
    /// silently never fire), and the live Settings can carry
    /// that pair — a hand-edited or older store loads it
    /// unchanged, and the Settings dialog lets an unchanged
    /// conflicting pair ride along on an unrelated save. The
    /// compile CLI rejects the pair before its overwrite
    /// prompt, but the UI preflight did not: the user picked a
    /// destination, possibly confirmed replacing it, and only
    /// then learned the compile could not proceed. The
    /// preflight must reject before the pick runs; distinct
    /// chords (the defaults) still reach it.
    #[test]
    fn compile_preflight_rejects_duplicate_hotkeys_before_pick() {
        let tmp = std::env::temp_dir().join(format!(
            "or_compile_preflight_hotkeys_{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let runner = compile_pick_test_runner(&tmp);
        let commands = eng::mcr::parse_commands("DELAY : 1\n").unwrap();
        // Pause moved onto the default abort chord (Ctrl+Q).
        let mut settings = eng::CompiledExeSettings::default();
        settings.pause_play_key = settings.abort_play_key;
        settings.pause_play_key_mod = settings.abort_play_key_mod;

        let picked = Cell::new(false);
        let err = preflight_then_pick(
            || compile_preflight(&commands, &settings, true, Some(runner.clone()), u64::MAX),
            |_| {
                picked.set(true);
                Some(())
            },
        )
        .unwrap_err();
        assert!(
            !picked.get(),
            "picker ran for a duplicate-hotkey compile"
        );
        assert!(
            err.contains("same hotkey"),
            "unexpected error: {err}"
        );

        // Distinct chords still reach the pick.
        let settings = eng::CompiledExeSettings::default();
        let ok = preflight_then_pick(
            || compile_preflight(&commands, &settings, true, Some(runner.clone()), u64::MAX),
            |_| Some(()),
        )
        .unwrap();
        assert!(ok.is_some());
        std::fs::remove_dir_all(&tmp).ok();
    }

    /// The preflight sizes the payload the compile actually
    /// embeds: an unlicensed build truncates to the trial cap
    /// first, so commands past it cannot make the check refuse a
    /// compile that would have fit — while the same list licensed
    /// is sized whole and rejected before the pick at that cap.
    #[test]
    fn compile_preflight_sizes_trial_truncated_payload() {
        let tmp = std::env::temp_dir()
            .join(format!("or_compile_preflight_trial_{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let runner = compile_pick_test_runner(&tmp);
        let text = "DELAY : 1\n".repeat(app::TRIAL_COMMAND_LIMIT + 5);
        let commands = eng::mcr::parse_commands(&text).unwrap();
        let settings = eng::CompiledExeSettings::default();
        let fits = |cap: u64, licensed: bool| {
            compile_preflight(&commands, &settings, licensed, Some(runner.clone()), cap).is_ok()
        };

        // Smallest cap the unlicensed (truncated) compile fits.
        let (mut lo, mut hi) = (0u64, 1_000_000u64);
        assert!(!fits(lo, false) && fits(hi, false));
        while hi - lo > 1 {
            let mid = lo + (hi - lo) / 2;
            if fits(mid, false) {
                hi = mid;
            } else {
                lo = mid;
            }
        }
        assert!(fits(hi, false) && !fits(hi - 1, false));

        // At that cap the unlicensed compile reaches the pick,
        // but the licensed compile of the same list is oversize
        // and is rejected before it.
        let picked = Cell::new(false);
        let ok = preflight_then_pick(
            || compile_preflight(&commands, &settings, false, Some(runner.clone()), hi),
            |_| {
                picked.set(true);
                Some(())
            },
        )
        .unwrap();
        assert!(ok.is_some() && picked.get());
        let picked = Cell::new(false);
        let err = preflight_then_pick(
            || compile_preflight(&commands, &settings, true, Some(runner.clone()), hi),
            |_| {
                picked.set(true);
                Some(())
            },
        )
        .unwrap_err();
        assert!(!picked.get(), "picker ran for an oversize licensed compile");
        assert!(err.contains("too large"), "unexpected error: {err}");
        std::fs::remove_dir_all(&tmp).ok();
    }

    /// DOC-10 / internal notes W9 residual: a real window position of
    /// exactly -1 must clamp to 0 like the specified getter (not be dropped as
    /// the unset sentinel); every other value passes through raw.
    #[test]
    fn clamp_saved_window_origin_minus_one_is_zero() {
        assert_eq!(clamp_saved_window_origin(-1), 0);
        assert_eq!(clamp_saved_window_origin(-5), -5);
        assert_eq!(clamp_saved_window_origin(0), 0);
        assert_eq!(clamp_saved_window_origin(640), 640);
    }

    /// Closing while minimized (taskbar/tray exit) must not overwrite
    /// the stored restore rect with the minimized frame — on Windows
    /// that frame sits at (-32000, -32000) with a caption-sized rect,
    /// so the next launch would open a tiny window clamped to (0, 0)
    /// instead of where the user left it. The previously stored
    /// geometry (and maximized flag) survives a minimized close.
    #[test]
    fn geometry_writeback_minimized_close_keeps_stored_rect() {
        let mut settings = eng::Settings {
            window_left: 120,
            window_top: 80,
            window_width: 900,
            window_height: 700,
            ..eng::Settings::default()
        };
        apply_window_geometry_writeback(
            &mut settings,
            false,
            true,
            Some((-32000, -32000, 160, 28)),
        );
        assert_eq!(settings.window_left, 120);
        assert_eq!(settings.window_top, 80);
        assert_eq!(settings.window_width, 900);
        assert_eq!(settings.window_height, 700);
        assert!(!settings.start_maximized);
    }

    #[test]
    fn geometry_writeback_normal_and_maximized_close() {
        let mut settings = eng::Settings::default();
        apply_window_geometry_writeback(&mut settings, false, false, Some((10, 20, 800, 600)));
        assert_eq!(
            (
                settings.window_left,
                settings.window_top,
                settings.window_width,
                settings.window_height,
                settings.start_maximized
            ),
            (10, 20, 800, 600, false)
        );
        // Maximized: flag only, restore rect untouched.
        apply_window_geometry_writeback(&mut settings, true, false, None);
        assert_eq!(
            (
                settings.window_left,
                settings.window_top,
                settings.window_width,
                settings.window_height,
                settings.start_maximized
            ),
            (10, 20, 800, 600, true)
        );
    }

    /// U4: a successful Register-`Ok` exit releases the TrialForm's
    /// modal count exactly once and never restores it.
    #[test]
    fn release_modal_for_exit_success_keeps_count_released() {
        let closes = Cell::new(0);
        let opens = Cell::new(0);
        let exited = release_modal_for_exit(
            || closes.set(closes.get() + 1),
            || opens.set(opens.get() + 1),
            || true,
        );
        assert!(exited);
        assert_eq!(closes.get(), 1);
        assert_eq!(opens.get(), 0);
    }

    /// U4: a refused exit (dirty-prompt Cancel) restores the modal
    /// count — the TrialForm is still up, so its later Evaluate/X
    /// close must decrement its OWN count, not another dialog's.
    #[test]
    fn release_modal_for_exit_refused_restores_count() {
        let closes = Cell::new(0);
        let opens = Cell::new(0);
        let exited = release_modal_for_exit(
            || closes.set(closes.get() + 1),
            || opens.set(opens.get() + 1),
            || false,
        );
        assert!(!exited);
        assert_eq!(closes.get(), 1);
        assert_eq!(opens.get(), 1);
    }

    /// U4: a panic mid-exit also restores the count before the panic
    /// propagates to `guard_dialog_action`'s reporting.
    #[test]
    fn release_modal_for_exit_panic_restores_count() {
        let opens = Rc::new(Cell::new(0));
        let opens2 = opens.clone();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            release_modal_for_exit(
                || {},
                move || opens2.set(opens2.get() + 1),
                || panic!("exit blew up"),
            )
        }));
        assert!(result.is_err());
        assert_eq!(opens.get(), 1);
    }

    /// A successful Register whose exit is refused (dirty-prompt
    /// Cancel) leaves the app running with the credentials already
    /// persisted — the startup licensed snapshot must follow, or the
    /// Register menu stays visible and the title keeps
    /// "(UNLICENSED)" until restart. `apply_register_result` syncs
    /// the snapshot in its `Ok` arm before attempting the exit; pin
    /// both the transition and that wiring.
    #[test]
    fn register_ok_syncs_licensed_snapshot_before_exit_attempt() {
        let mut state = AppState::new();
        assert!(!state.menu_state().is_licensed);
        assert_eq!(state.menu_state().title_suffix, " (UNLICENSED)");
        sync_licensed_snapshot(&mut state, true, " (licensed to Jane)".to_string());
        assert!(state.menu_state().is_licensed);
        assert_eq!(state.menu_state().title_suffix, " (licensed to Jane)");
        // The sync is a plain overwrite from the fresh read, never a
        // latch: a later unlicensed read restores the unlicensed UI.
        sync_licensed_snapshot(&mut state, false, " (UNLICENSED)".to_string());
        assert!(!state.menu_state().is_licensed);
        assert_eq!(state.menu_state().title_suffix, " (UNLICENSED)");

        let src = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/dialog_shell.rs"),
        )
        .unwrap();
        let arm = src
            .split("fn apply_register_result")
            .nth(1)
            .unwrap()
            .split("dialogs_misc::LicenseVerify::Invalid")
            .next()
            .unwrap();
        let sync_at = arm.find("sync_licensed_snapshot(").unwrap();
        let exit_at = arm.find("exit_app(ctx)").unwrap();
        assert!(
            sync_at < exit_at,
            "licensed snapshot must sync before the (refusable) exit attempt"
        );
    }

    /// The wedge guard's happy path: `show()`'s answer is forwarded on the
    /// reply channel unchanged (the playback worker's `rx.recv()`).
    #[test]
    fn guarded_reply_rfd_delivers_show_result() {
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        guarded_reply_rfd(tx, "fallback".to_string(), || "real answer".to_string());
        assert_eq!(rx.recv().unwrap(), "real answer");
    }

    /// A panicking `show()` must still deliver `fallback` — otherwise the
    /// dropped `Sender` leaves `rx.recv()` blocked forever and `playing`
    /// wedges with the hotkeys never re-armed. `recv_timeout` fails the
    /// test instead of hanging if the fallback send is ever dropped;
    /// the second recv proves exactly one reply arrived.
    #[test]
    fn guarded_reply_rfd_panic_delivers_unit_fallback() {
        // The panic path reports through a real exception
        // dialog, which initializes the Slint platform:
        // run on the shared UI thread (see ui_test_harness).
        crate::ui_test_harness::run_on_ui_thread(guarded_reply_rfd_panic_delivers_unit_fallback_body);
    }

    fn guarded_reply_rfd_panic_delivers_unit_fallback_body() {
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        guarded_reply_rfd(tx, (), || panic!("dialog construction blew up"));
        assert_eq!(
            rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap(),
            ()
        );
        assert!(rx
            .recv_timeout(std::time::Duration::from_millis(50))
            .is_err());
    }

    /// Same wedge guard for a value-typed reply (the Yes/No `bool` case):
    /// panic -> the dismissed-dialog answer (`false`), not a lost reply.
    #[test]
    fn guarded_reply_rfd_panic_delivers_bool_fallback() {
        // The panic path reports through a real exception
        // dialog, which initializes the Slint platform:
        // run on the shared UI thread (see ui_test_harness).
        crate::ui_test_harness::run_on_ui_thread(guarded_reply_rfd_panic_delivers_bool_fallback_body);
    }

    fn guarded_reply_rfd_panic_delivers_bool_fallback_body() {
        let (tx, rx) = std::sync::mpsc::channel::<bool>();
        guarded_reply_rfd(tx, false, || -> bool { panic!("rfd show panicked") });
        assert!(!rx.recv().unwrap());
    }

    /// The fallback is a distinct value from any real answer, proving the
    /// panic path (not a lucky `Ok`) produced it.
    #[test]
    fn guarded_reply_rfd_fallback_is_not_the_show_answer() {
        // The panic path reports through a real exception
        // dialog, which initializes the Slint platform:
        // run on the shared UI thread (see ui_test_harness).
        crate::ui_test_harness::run_on_ui_thread(guarded_reply_rfd_fallback_is_not_the_show_answer_body);
    }

    fn guarded_reply_rfd_fallback_is_not_the_show_answer_body() {
        let (tx, rx) = std::sync::mpsc::channel::<i32>();
        guarded_reply_rfd(tx, -1, || -> i32 { panic!("boom") });
        assert_eq!(rx.recv().unwrap(), -1);
    }

    /// `dotnet_has_extension` mirrors `Path.HasExtension`: any '.' in the
    /// last component that is NOT the final character counts — including a
    /// leading dot (`.mcr` HAS an extension; the desktop UI does not append
    /// `.mcr` -> no `.mcr.mcr`).
    #[test]
    fn dotnet_has_extension_leading_dot_counts() {
        assert!(dotnet_has_extension(Path::new(".mcr")));
        assert!(dotnet_has_extension(Path::new("dir/.mcr")));
        assert!(dotnet_has_extension(Path::new("foo.mcr")));
        assert!(dotnet_has_extension(Path::new("foo.tar.mcr")));
    }

    /// A trailing-dot name has NO extension per .NET (the scan hits the
    /// final '.' first and bails) — the desktop UI appends, producing the
    /// documented `foo..mcr` double-extension.
    #[test]
    fn dotnet_has_extension_trailing_dot_does_not() {
        assert!(!dotnet_has_extension(Path::new("foo.")));
        assert!(!dotnet_has_extension(Path::new("foo.bar.")));
        assert!(!dotnet_has_extension(Path::new(".")));
        assert!(!dotnet_has_extension(Path::new("..")));
    }

    /// UI-1 owner-disable depth: only the outermost acquire disables
    /// the owner and only the last release re-enables it, so a misc
    /// dialog stacked over an edit dialog (or vice versa) can't
    /// re-enable the main window early; a stray release at depth 0
    /// saturates instead of underflowing into a phantom hold.
    #[test]
    fn owner_disable_depth_transitions() {
        assert_eq!(owner_disable_acquire_depth(0), (1, true));
        assert_eq!(owner_disable_acquire_depth(1), (2, false));
        assert_eq!(owner_disable_release_depth(2), (1, false));
        assert_eq!(owner_disable_release_depth(1), (0, true));
        assert_eq!(owner_disable_release_depth(0), (0, false));
        assert_eq!(owner_disable_acquire_depth(u32::MAX), (u32::MAX, false));
    }

    /// UI-10: the Win32 style bits must stay the exact `MB_*` values
    /// for every routed icon/button pair — Question (0x20) and the
    /// icon-less single-arg overload (0) are the two rfd cannot
    /// express; `MB_DEFBUTTON1` is 0 so Yes stays the default unless
    /// `Second` asks for `MB_DEFBUTTON2` (0x100, No).
    #[test]
    fn windows_message_box_style_bits() {
        use NativeMessageButtons::*;
        use NativeMessageDefault::*;
        use NativeMessageIcon::*;
        assert_eq!(windows_message_box_style(None, Ok, First), 0);
        assert_eq!(windows_message_box_style(Question, YesNo, First), 0x24);
        assert_eq!(
            windows_message_box_style(Question, YesNoCancel, First),
            0x23
        );
        assert_eq!(windows_message_box_style(Warning, YesNo, First), 0x34);
        assert_eq!(windows_message_box_style(Information, Ok, First), 0x40);
        assert_eq!(windows_message_box_style(Error, Ok, First), 0x10);
        assert_eq!(windows_message_box_style(None, YesNo, First), 0x04);
        assert_eq!(windows_message_box_style(None, YesNo, Second), 0x104);
        assert_eq!(
            windows_message_box_style(Question, YesNoCancel, Second),
            0x123
        );
    }

    /// UI-10: `MessageBoxW` IDs map to the safe result — a failed
    /// call (0) or an unexpected ID is never read as Yes/OK.
    #[test]
    fn native_message_result_from_id_mapping() {
        assert_eq!(native_message_result_from_id(1), NativeMessageResult::Ok);
        assert_eq!(native_message_result_from_id(6), NativeMessageResult::Yes);
        assert_eq!(native_message_result_from_id(7), NativeMessageResult::No);
        assert_eq!(
            native_message_result_from_id(2),
            NativeMessageResult::Cancel
        );
        assert_eq!(
            native_message_result_from_id(0),
            NativeMessageResult::Cancel
        );
    }

    /// macOS `default_second` (the dirty file-watch reload prompt):
    /// No must be listed first — both rfd macOS backends make the
    /// first button the Enter/default button — and the clicked
    /// custom title must map back to the same Yes/No answer, with
    /// anything unexpected resolving as the safe Cancel, never Yes.
    /// Button sets without a No are left unchanged (`None`).
    #[test]
    fn macos_swapped_default_buttons_and_result() {
        use rfd::MessageButtons;
        use rfd::MessageDialogResult;
        match macos_swapped_default_buttons(&MessageButtons::YesNo) {
            Some(MessageButtons::OkCancelCustom(first, second)) => {
                assert_eq!(first, "No");
                assert_eq!(second, "Yes");
            }
            other => panic!("YesNo must swap to No/Yes, got {other:?}"),
        }
        match macos_swapped_default_buttons(&MessageButtons::YesNoCancel) {
            Some(MessageButtons::YesNoCancelCustom(first, second, third)) => {
                assert_eq!(first, "No");
                assert_eq!(second, "Yes");
                assert_eq!(third, "Cancel");
            }
            other => panic!("YesNoCancel must swap to No/Yes/Cancel, got {other:?}"),
        }
        assert!(macos_swapped_default_buttons(&MessageButtons::Ok).is_none());
        assert!(macos_swapped_default_buttons(&MessageButtons::OkCancel).is_none());

        assert_eq!(
            macos_swapped_default_result(MessageDialogResult::Custom("No".to_string())),
            MessageDialogResult::No
        );
        assert_eq!(
            macos_swapped_default_result(MessageDialogResult::Custom("Yes".to_string())),
            MessageDialogResult::Yes
        );
        assert_eq!(
            macos_swapped_default_result(MessageDialogResult::Custom("Cancel".to_string())),
            MessageDialogResult::Cancel
        );
        assert_eq!(
            macos_swapped_default_result(MessageDialogResult::Cancel),
            MessageDialogResult::Cancel
        );
        // A stray non-custom result is never read as an affirmative.
        assert_eq!(
            macos_swapped_default_result(MessageDialogResult::Yes),
            MessageDialogResult::Cancel
        );
    }

    /// No '.' in the last component -> no extension, regardless of dots
    /// in parent directories (`dir.name/foo`).
    #[test]
    fn dotnet_has_extension_scans_last_component_only() {
        assert!(!dotnet_has_extension(Path::new("foo")));
        assert!(!dotnet_has_extension(Path::new("dir.name/foo")));
    }

    /// Save-picker filename matrix: the `DefaultExt` append must
    /// never double an extension the user already typed (any case),
    /// must append to a bare name, and must leave leading-dot and
    /// other-extension names exactly as typed. The overwrite
    /// confirm always sees that final path, and a cancelled pick
    /// never reaches it.
    #[test]
    fn save_pick_default_ext_filename_matrix() {
        for (typed, expected) in [
            ("/tmp/file.mcr", "/tmp/file.mcr"),
            ("/tmp/file.MCR", "/tmp/file.MCR"),
            ("/tmp/file.McR", "/tmp/file.McR"),
            ("/tmp/file", "/tmp/file.mcr"),
            ("/tmp/.mcr", "/tmp/.mcr"),
            ("/tmp/.hidden", "/tmp/.hidden"),
            ("/tmp/file.txt", "/tmp/file.txt"),
            ("/tmp/file.", "/tmp/file..mcr"),
            ("/tmp/dir.name/file", "/tmp/dir.name/file.mcr"),
        ] {
            let mut confirmed: Vec<PathBuf> = Vec::new();
            let picked = pick_save_path(
                || Some(PathBuf::from(typed)),
                Some("mcr"),
                |_| OverwriteAnswer::Proceed,
                |path, _| {
                    confirmed.push(path.to_path_buf());
                    OverwriteAnswer::Proceed
                },
            );
            assert_eq!(picked, Some(PathBuf::from(expected)), "typed {typed}");
            assert_eq!(confirmed, vec![PathBuf::from(expected)], "typed {typed}");
        }
        // The compile export shares the loop with `exe`.
        let picked = pick_save_path(
            || Some(PathBuf::from("/tmp/out.EXE")),
            Some("exe"),
            |_| OverwriteAnswer::Proceed,
            |_, _| OverwriteAnswer::Proceed,
        );
        assert_eq!(picked, Some(PathBuf::from("/tmp/out.EXE")));

        // Cancel: no final path, no overwrite confirm.
        let picked = pick_save_path(
            || None,
            Some("mcr"),
            |_| panic!("validate must not run for a cancelled pick"),
            |_, _| panic!("confirm must not run for a cancelled pick"),
        );
        assert_eq!(picked, None);
    }

    /// Keyboard/focus audit: Slint `capture-key-pressed` runs
    /// outermost-first, so a dialog's `DialogKeyScope` sees Enter/Esc
    /// BEFORE the focused descendant. Every descendant that owns those
    /// keys — an open `EditableCombo` dropdown (Enter picks, Esc closes
    /// the dropdown), a focused `DlgButton`/`WinLink`/`QuestionLink`
    /// (Enter activates the focused control, not the AcceptButton) —
    /// must therefore gate the scope via `enter-commits`/`esc-cancels`,
    /// or Enter commits the dialog with the pre-dropdown value and Esc
    /// cancels the whole dialog. No headless Slint harness exists here,
    /// so this pins the `.slint` wiring the Xvfb probe exercised
    /// end-to-end (EditGotoForm combo: Down/Down/Enter committed the old
    /// label; Down/Esc cancelled the dialog).
    #[test]
    fn dialog_key_scope_gates_descendant_enter_esc_owners() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui/dialogs");
        let mut checked = 0;
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if !name.ends_with(".slint")
                || name == "misc_widgets.slint"
                || name == "win_datetime_picker.slint"
            {
                continue;
            }
            let slint = std::fs::read_to_string(&path).unwrap();
            for line in slint.lines() {
                let line = line.trim();
                for comp in ["EditableCombo", "DlgButton", "WinLink", "QuestionLink"] {
                    if !line.contains(&format!("{comp} {{")) {
                        continue;
                    }
                    let id = line
                        .split(":=")
                        .next()
                        .filter(|_| line.contains(":="))
                        .map(|s| s.trim())
                        .unwrap_or("");
                    assert!(
                        !id.is_empty() && !id.contains(' '),
                        "{name}: {comp} needs an id so DialogKeyScope can gate on it: {line}"
                    );
                    if comp == "EditableCombo" {
                        assert!(
                            slint.contains(&format!("{id}.open")),
                            "{name}: enter-commits/esc-cancels must gate on {id}.open"
                        );
                    } else {
                        assert!(
                            slint.contains(&format!("{id}.has-focus")),
                            "{name}: enter-commits must gate on {id}.has-focus"
                        );
                    }
                    checked += 1;
                }
            }
        }
        assert!(checked > 50, "scan found only {checked} gated controls");

        // The scope itself must honour the Esc gate, and the two
        // key-only windows must take focus on open (no focus item =
        // F2/Esc delivered to nobody).
        let base = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui/edit_dialog_base.slint"),
        )
        .unwrap();
        assert!(base.contains("esc-cancels"), "DialogKeyScope esc-cancels gate");
        for f in ["misc_color_picker.slint", "misc_image_overlay.slint"] {
            let slint = std::fs::read_to_string(dir.join(f)).unwrap();
            assert!(
                slint.contains("key-scope.focus()"),
                "{f}: key scope must grab focus on open"
            );
        }
    }

    /// Keyboard-parity residuals: combo selection keys + type-ahead,
    /// calendar day-grid navigation, known Alt+letter mnemonics and
    /// multiline caret-follow must stay wired in the primitives.
    /// (Behaviour itself is probe-verified under Xvfb; this scan
    /// guards against a primitive rewrite silently dropping it.)
    #[test]
    fn keyboard_parity_primitives_wired() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
        let base = std::fs::read_to_string(root.join("edit_dialog_base.slint")).unwrap();
        for needle in [
            "function type-ahead",
            "Key.PageDown",
            "mnemonic-enabled",
            "cursor-position-changed",
            "ensure-highlight-visible",
            "field-label",
        ] {
            assert!(base.contains(needle), "edit_dialog_base missing {needle}");
        }
        let picker =
            std::fs::read_to_string(root.join("dialogs/win_datetime_picker.slint")).unwrap();
        for needle in ["move-days", "move-months", "focus-day", "field-label"] {
            assert!(picker.contains(needle), "datetime picker missing {needle}");
        }
        // Only mnemonics documented in the dialog sources are wired.
        for f in ["edit4_goto.slint", "edit2_file_open.slint"] {
            let slint = std::fs::read_to_string(root.join("dialogs").join(f)).unwrap();
            assert!(
                slint.contains("mnemonic-enabled: true"),
                "{f}: known mnemonic must stay enabled"
            );
        }
    }

    /// Read-only combo type-ahead folds typed space separators
    /// (NBSP and friends) to the plain Space, like the menu /
    /// command-list type-ahead: two read-only lists contain a
    /// blank ("Log Off", "key by keycode...") and a separator
    /// delivered for Space must type through it instead of
    /// sticking the prefix. Both gates (dropdown open and
    /// closed) must admit the separator set, and the fold must
    /// cover the whole Zs set menu_nav folds. Other non-ASCII
    /// (invisible format chars, decomposed marks) stays rejected
    /// by the ASCII gate, so it cannot poison the buffer.
    #[test]
    fn combo_type_ahead_folds_space_separators() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
        let base = std::fs::read_to_string(root.join("edit_dialog_base.slint")).unwrap();
        for esc in [
            "\\u{00a0}", "\\u{1680}", "\\u{2000}", "\\u{2001}",
            "\\u{2002}", "\\u{2003}", "\\u{2004}", "\\u{2005}",
            "\\u{2006}", "\\u{2007}", "\\u{2008}", "\\u{2009}",
            "\\u{200a}", "\\u{202f}", "\\u{205f}", "\\u{3000}",
        ] {
            assert!(base.contains(esc), "combo separator set missing {esc}");
        }
        assert_eq!(
            base.matches("root.is-space-separator(event.text)").count(),
            2,
            "both combo type-ahead gates must admit space separators"
        );
        assert!(
            base.contains("root.is-space-separator(ch) ? \" \""),
            "combo type-ahead must fold separators to a plain Space"
        );
        // Navigation moves end a live search (move-by covers
        // arrows/Page keys/wheel; Home/End in both the open and
        // closed branches clear directly), plus the 1s timer:
        // six buffer clears in the combo primitive.
        assert_eq!(
            base.matches("root.type-buffer = \"\";").count(),
            6,
            "combo nav keys must reset the type-ahead buffer"
        );
    }

    /// Combo keyboard contract: with the dropdown open, only Esc
    /// cancels. Enter, Alt+Up/Alt+Down and F4 commit the highlight
    /// and close; Tab/Shift+Tab commit it and still traverse (the
    /// handler rejects after committing, so focus moves on instead
    /// of the focus-loss path discarding the highlight). The F4 /
    /// Alt+arrow chords are exact: Alt+F4 (close window), Ctrl+F4
    /// and Ctrl/Shift+Alt+arrow must fall through, open or closed.
    /// Closed-state selection keys (bare Up/Down for both styles,
    /// Home/End/PageUp/PageDown + type-ahead for DropDownList) and
    /// the dialog Enter/Esc gating are pinned by
    /// `keyboard_parity_primitives_wired` and
    /// `dialog_key_scope_gates_descendant_enter_esc_owners`.
    #[test]
    fn combo_keyboard_commit_and_modifier_guards() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
        let base = std::fs::read_to_string(root.join("edit_dialog_base.slint")).unwrap();
        let flat: String = base.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            flat.contains("function commit-highlight()"),
            "combo must share one highlight-commit path"
        );
        // Enter + Alt/F4 accept after committing; Tab rejects so
        // traversal proceeds.
        assert_eq!(
            flat.matches("root.commit-highlight(); root.open = false; return accept;")
                .count(),
            2,
            "Enter and Alt/F4 must commit the highlight and close"
        );
        assert_eq!(
            flat.matches("root.commit-highlight(); root.open = false; return reject;")
                .count(),
            1,
            "Tab/Shift+Tab must commit the highlight, close, and traverse"
        );
        for needle in ["event.text == Key.Tab", "event.text == Key.Backtab"] {
            assert!(flat.contains(needle), "combo Tab handling missing {needle}");
        }
        // Exact F4 chord in both the open and closed branches.
        assert_eq!(
            flat.matches(
                "event.text == Key.F4 && !event.modifiers.control \
                 && !event.modifiers.alt && !event.modifiers.shift"
            )
            .count(),
            2,
            "F4 must not swallow Alt+F4/Ctrl+F4/Shift+F4"
        );
        // Exact Alt+arrow chord in both branches.
        assert_eq!(
            flat.matches(
                "event.modifiers.alt && !event.modifiers.control && !event.modifiers.shift"
            )
            .count(),
            2,
            "Alt+arrow must not swallow Ctrl/Shift+Alt+arrow"
        );
        // Esc stays the bare-key cancel.
        assert!(
            flat.contains("if (bare && event.text == Key.Escape) { root.open = false;"),
            "bare Esc must close the dropdown without committing"
        );
    }

    /// Schedule Enter path: `DialogKeyScope` captures Enter before the
    /// picker's `accepted` can fire, and the OK handler validates the
    /// PENDING edit buffer verbatim (`resolve_first_run_text`) — a
    /// typed valid date is scheduled, typed garbage fails validation
    /// and keeps the dialog open. The scope's `ok` must therefore NOT
    /// commit the typed buffer first: committing before `root.ok()`
    /// must never let the old canonical value replace the garbage/
    /// cleared text the user just typed (the focus-loss commit
    /// likewise leaves invalid text in the buffer — see
    /// `schedule_focus_loss_commit_keeps_invalid_picker_text_for_ok`).
    #[test]
    fn schedule_enter_validates_pending_picker_text_uncommitted() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
        let schedule =
            std::fs::read_to_string(root.join("dialogs/misc_schedule.slint")).unwrap();
        assert!(
            !schedule.contains("commit-typed"),
            "misc_schedule ok handler must not commit-typed() before root.ok(): \
             invalid typed text would be reverted to the old date and scheduled"
        );
    }

    /// Schedule mouse-OK path: pressing OK first moves focus to the
    /// button (DlgButton focuses on mouse-down), so the picker's
    /// focus-loss `commit-edit` runs BEFORE the OK click. That commit
    /// must not restore the buffer to the old canonical value on a
    /// parse failure — the OK handler would then read the restored
    /// text, silently schedule the old date, and close, discarding
    /// the invalid date the user typed (31/2, cleared field, 24:00)
    /// with no warning. Leaving the typed text in the buffer makes
    /// the click path fail validation exactly like the Enter path.
    #[test]
    fn schedule_focus_loss_commit_keeps_invalid_picker_text_for_ok() {
        let shell = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/dialog_shell.rs"),
        )
        .unwrap();
        assert!(
            !shell.contains(concat!("set_first_run_edit_text(", "current.format()")),
            "focus-loss commit must not restore the old date into the \
             picker buffer: a following OK click would silently \
             schedule it instead of failing validation"
        );
    }

    /// Every dialog input field must carry an accessible name: each
    /// DlgEdit/EditableCombo/WinSpinInt/WinDateTimePicker/WinTrackBar/
    /// HotkeyControl usage in ui/dialogs wires `field-label` from its
    /// adjacent label text, so a screen reader never lands on an
    /// unnamed field. EditTypeTextForm's editor has no adjacent label
    /// in the original, so it is named from the dialog description
    /// ("text ... will type it during playback").
    #[test]
    fn dialog_fields_carry_accessible_labels() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
        let dir = root.join("dialogs");
        const FIELDS: [&str; 6] = [
            "DlgEdit",
            "EditableCombo",
            "WinSpinInt",
            "WinDateTimePicker",
            "WinTrackBar",
            "HotkeyControl",
        ];
        let (mut total, mut wired) = (0usize, 0usize);
        let mut entries: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|x| x == "slint"))
            .collect();
        entries.sort();
        for path in entries {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            let slint = std::fs::read_to_string(&path).unwrap();
            let lines: Vec<&str> = slint.lines().collect();
            for (i, line) in lines.iter().enumerate() {
                let trimmed = line.trim();
                let Some(comp) = FIELDS.iter().find(|c| {
                    trimmed.contains(&format!("{c} {{")) && !trimmed.contains("component")
                }) else {
                    continue;
                };
                // Brace-count (string-aware) to the end of this usage.
                let (mut depth, mut end) = (0i32, i);
                for (j, l) in lines.iter().enumerate().skip(i) {
                    let (mut in_str, mut esc) = (false, false);
                    for ch in l.chars() {
                        if in_str {
                            if esc {
                                esc = false;
                            } else if ch == '\\' {
                                esc = true;
                            } else if ch == '"' {
                                in_str = false;
                            }
                        } else if ch == '"' {
                            in_str = true;
                        } else if ch == '{' {
                            depth += 1;
                        } else if ch == '}' {
                            depth -= 1;
                        }
                    }
                    end = j;
                    if depth == 0 {
                        break;
                    }
                }
                total += 1;
                if lines[i..=end].iter().any(|l| l.contains("field-label:")) {
                    wired += 1;
                } else {
                    panic!("{name}: {comp} usage at line {} has no field-label", i + 1);
                }
            }
        }
        assert!(total >= 100, "scan found only {total} dialog fields");
        assert!(wired >= 100, "only {wired}/{total} dialog fields labelled");
        // The two primitives that gained `field-label` in this batch
        // must forward it to their accessible name.
        let widgets = std::fs::read_to_string(dir.join("misc_widgets.slint")).unwrap();
        assert!(
            widgets.matches("accessible-label: root.field-label").count() >= 2,
            "WinSpinInt/WinTrackBar must forward field-label"
        );
        let hotkey = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/hotkey_control.slint"),
        )
        .unwrap();
        assert!(
            hotkey.contains("accessible-label: root.field-label"),
            "HotkeyControl must forward field-label"
        );
    }

    /// The Mouse dialog's two "?" help links explain different things
    /// (offset-to-previous vs randomize), so they must not both
    /// announce a bare "Help": QuestionLink takes an `accessible-name`
    /// override (DlgButton pattern, empty keeps "Help") and each Mouse
    /// usage names its topic. The TYPE TEXT editor likewise carries
    /// its description-derived field-label.
    #[test]
    fn mouse_help_links_and_type_text_editor_carry_distinct_names() {
        let ui = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
        let base = std::fs::read_to_string(ui.join("edit_dialog_base.slint")).unwrap();
        assert!(
            base.contains(
                "accessible-label: root.accessible-name != \"\" ? root.accessible-name : \"Help\";"
            ),
            "QuestionLink must forward accessible-name, defaulting to Help"
        );
        let mouse =
            std::fs::read_to_string(ui.join("dialogs/edit1_mouse.slint")).unwrap();
        for name in [
            "accessible-name: \"Help: offset to previous mouse position\";",
            "accessible-name: \"Help: randomize coordinates\";",
        ] {
            assert!(mouse.contains(name), "mouse dialog missing {name}");
        }
        let type_text =
            std::fs::read_to_string(ui.join("dialogs/edit2_type_text.slint")).unwrap();
        assert!(
            type_text.contains("field-label: \"Text to type during playback\";"),
            "TYPE TEXT editor must be named for assistive tech"
        );
    }

    /// The wildcard-pattern NOTE in the window/process/file match
    /// dialogs explains `*`/`?` pattern semantics that no control's
    /// field-label carries ("Window title", "Process name", ...), so
    /// the note itself must be accessible text in every dialog that
    /// shows it, not plain Text a screen reader never hears.
    #[test]
    fn wildcard_pattern_notes_are_accessible_text() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui/dialogs");
        const NOTE: &str = "NOTE: You can use asterisks (*) and question marks (?) as wildcard\\ncharacters to specify a PATTERN rather than the exact match.";
        let mut found = 0usize;
        for entry in std::fs::read_dir(&dir).unwrap().filter_map(|e| e.ok()) {
            let path = entry.path();
            if path.extension().is_none_or(|x| x != "slint") {
                continue;
            }
            let slint = std::fs::read_to_string(&path).unwrap();
            if !slint.contains(&format!("text: \"{NOTE}\";")) {
                continue;
            }
            found += 1;
            let name = path.file_name().unwrap().to_string_lossy();
            assert!(
                slint.contains(&format!(
                    "accessible-role: text;\n        accessible-label: \"{NOTE}\";"
                )),
                "{name}: wildcard NOTE must be accessible text"
            );
        }
        assert_eq!(found, 9, "expected 9 dialogs with the wildcard NOTE");
    }

    /// Remaining plain notes in individual edit dialogs: the Mouse
    /// F2/F3 capture hint, the wait-timeout "(milliseconds, 0 -
    /// infinite)" rule (the spin's field-label is only "Wait
    /// timeout"), the large-image performance warning, and the
    /// RUN CSHARP Program/Main requirement. None is carried by a
    /// control's field-label, so each note itself must be accessible
    /// text, not plain Text a screen reader never hears.
    #[test]
    fn edit_dialog_plain_notes_are_accessible_text() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui/dialogs");
        const NOTES: [(&str, &str); 7] = [
            (
                "edit1_mouse.slint",
                "Press F2 to capture current position\\nPress F3 to hide main recorder window",
            ),
            ("edit1_wait_for_user.slint", "(milliseconds, 0 - infinite)"),
            ("edit1_wait_for_window.slint", "(milliseconds, 0 - infinite)"),
            ("edit1_wait_process.slint", "(milliseconds, 0 - infinite)"),
            (
                "edit3_find_image.slint",
                "Be careful, selecting large images affects performance.\\nRecommended size is 50x50 or less.",
            ),
            (
                "edit3_if_image.slint",
                "Be careful, selecting large images affects performance.\\nRecommended size is 50x50 or less.",
            ),
            (
                "edit4_csharp.slint",
                "IMPORTANT: This code MUST contan a class named \\\"Program\\\" with a static method \\\"Main\\\".",
            ),
        ];
        for (name, note) in NOTES {
            let slint = std::fs::read_to_string(dir.join(name)).unwrap();
            assert!(
                slint.contains(&format!("text: \"{note}\";")),
                "{name}: note text changed, update this pin"
            );
            assert!(
                slint.contains(&format!("accessible-label: \"{note}\";")),
                "{name}: plain note must be accessible text: {note}"
            );
        }
    }

    /// Misc-dialog plain instruction audit (Schedule, ColorPicker,
    /// image overlay, Welcome, Exception): only Schedule's intro
    /// line ("This will create a scheduled task...") has no owning
    /// control, so it must be accessible text itself. Every other
    /// plain Text in these dialogs is already carried by a control
    /// and must NOT gain its own accessible label, or it would
    /// double-announce: Schedule "hr"/"min"/"First run at:" ride
    /// on the spins'/picker's field-labels, ColorPicker "X:"/"Y:"
    /// values + "Color under mouse" + "Press F2 when done" ride
    /// on the swatch's accessible value/label/description, the
    /// overlay headline is the key scope's accessible label,
    /// Welcome "Record a new macro"/"Or open a recent macro:" are
    /// the Record button's label and the recent list's name, and
    /// Exception "Error!" is the error editor's field-label.
    #[test]
    fn misc_dialog_plain_instructions_are_accessible_without_double_announce() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui/dialogs");
        let read = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap();

        let schedule = read("misc_schedule.slint");
        let intro = "This will create a scheduled task in Windows' built-in task-scheduler.";
        assert!(
            schedule.contains(&format!("text: \"{intro}\";")),
            "schedule intro text changed, update this pin"
        );
        assert!(
            schedule.contains("accessible-role: text;")
                && schedule.contains(&format!("accessible-label: \"{intro}\";")),
            "schedule intro must be accessible text: {intro}"
        );
        for covered in ["Every hr", "Every min", "First run at"] {
            assert!(
                schedule.contains(&format!("field-label: \"{covered}\";")),
                "schedule field-label must keep covering its caption: {covered}"
            );
        }
        for dup in ["hr", "min", "First run at:"] {
            assert!(
                !schedule.contains(&format!("accessible-label: \"{dup}\";")),
                "schedule caption would double-announce: {dup}"
            );
        }

        let color = read("misc_color_picker.slint");
        assert!(
            color.contains("accessible-label: \"Color under mouse\";")
                && color.contains("accessible-description: \"Press F2 when done\";")
                && color.contains("\"X \" + root.cursor-x + \", Y \" + root.cursor-y"),
            "color picker swatch must keep carrying headline, F2 hint and X/Y"
        );
        for dup in ["X:", "Y:", "Press F2 when done"] {
            assert!(
                !color.contains(&format!("accessible-label: \"{dup}\";")),
                "color picker caption would double-announce: {dup}"
            );
        }

        let overlay = read("misc_image_overlay.slint");
        assert_eq!(
            overlay
                .matches("accessible-label: \"Select a region with your mouse\";")
                .count(),
            1,
            "overlay headline must be announced exactly once (key scope)"
        );

        let welcome = read("misc_welcome.slint");
        assert!(
            welcome.contains("accessible-label: \"Record a new macro\";")
                && welcome.contains("accessible-label: \"Recent macros\";"),
            "welcome button/list must keep carrying their captions"
        );
        assert!(
            !welcome.contains("accessible-label: \"Or open a recent macro:\";"),
            "welcome recent heading would double-announce the list name"
        );

        let exception = read("misc_exception.slint");
        assert!(
            exception.contains("field-label: \"Error!\";")
                && !exception.contains("accessible-label: \"Error!\";"),
            "exception headline must ride on the editor field-label only"
        );
    }

    /// Combo dropdown rows (internal EditableCombo list + external
    /// ComboPopup overlay) must expose list/list-item semantics: role,
    /// item text as label, position/count, selectable + selected state
    /// tracking the committed index, and a default action that picks
    /// the row like a click. Every ComboPopup usage forwards the owning
    /// combo's field-label as the list name.
    #[test]
    fn combo_dropdown_items_carry_accessible_list_semantics() {
        let ui = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
        let base = std::fs::read_to_string(ui.join("edit_dialog_base.slint")).unwrap();
        for needle in [
            "accessible-role: list;",
            "accessible-role: list-item;",
            "accessible-label: item + (i == root.highlighted-index ? \", highlighted\" : \"\");",
            "accessible-item-index: i;",
            "accessible-item-selectable: true;",
            "accessible-item-selected: i == root.current-index;",
        ] {
            assert_eq!(
                base.matches(needle).count(),
                2,
                "edit_dialog_base.slint must wire {needle} in both dropdowns"
            );
        }
        // item-count sits on both the list container and each row.
        assert_eq!(
            base.matches("accessible-item-count: root.values.length;").count(),
            4
        );
        assert_eq!(
            base.matches("accessible-action-default => {").count() >= 2,
            true,
            "dropdown rows need an accessible default action"
        );
        // ComboPopup usages forward the combo's field-label.
        let dir = ui.join("dialogs");
        let (mut total, mut wired) = (0usize, 0usize);
        for entry in std::fs::read_dir(&dir).unwrap().filter_map(|e| e.ok()) {
            let path = entry.path();
            if path.extension().is_none_or(|x| x != "slint") {
                continue;
            }
            let slint = std::fs::read_to_string(&path).unwrap();
            for chunk in slint.split("ComboPopup {").skip(1) {
                total += 1;
                let block = chunk.split("\n    }").next().unwrap_or("");
                if block.contains("field-label:") && block.contains(".field-label;") {
                    wired += 1;
                }
            }
        }
        assert!(total >= 15, "scan found only {total} ComboPopup usages");
        assert_eq!(wired, total, "every ComboPopup must forward field-label");
    }

    /// Clamped-edge navigation keys must still reveal the
    /// highlighted row after wheel scrolling. Wheel scrolling a
    /// combo dropdown / menu panel does not move the highlight, so
    /// it can sit far outside the viewport; a key that does not
    /// change the highlight because it is clamped at an edge (Up
    /// on the first row, Down on the last, Home/End/Page/type-
    /// ahead landing on the already-highlighted row) fired no
    /// `changed highlighted-index` / `changed is-key-sel`, so the
    /// reveal-on-change never ran and the keypress appeared to do
    /// nothing. Every navigation key now also bumps a reveal
    /// request the dropdown/panels honour with the same
    /// minimum-scroll reveal (a no-op when already visible).
    #[test]
    fn clamped_nav_keys_reveal_highlight_after_wheel_scroll() {
        let ui = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
        let base = std::fs::read_to_string(ui.join("edit_dialog_base.slint")).unwrap();
        // Combo: one reveal helper (internal viewport + request
        // bump for the external popup), called from every open-
        // dropdown navigation path: move-by (arrows/Page), Home,
        // End, and type-ahead apply.
        assert!(
            base.contains("function reveal-highlight()"),
            "EditableCombo needs a reveal helper for clamped keys"
        );
        assert!(
            base.contains("root.reveal-request += 1;"),
            "reveal helper must bump the external popup's request"
        );
        assert!(
            base.matches("root.reveal-highlight();").count() >= 4,
            "move-by/Home/End/type-ahead must all reveal, found {}",
            base.matches("root.reveal-highlight();").count()
        );
        assert!(
            base.contains("changed reveal-request =>"),
            "ComboPopup must reveal on request, not only on change"
        );
        // Every ComboPopup usage forwards the owning combo's
        // reveal request (all real combos use the external popup).
        let dir = ui.join("dialogs");
        let (mut total, mut wired) = (0usize, 0usize);
        for entry in std::fs::read_dir(&dir).unwrap().filter_map(|e| e.ok()) {
            let path = entry.path();
            if path.extension().is_none_or(|x| x != "slint") {
                continue;
            }
            let slint = std::fs::read_to_string(&path).unwrap();
            for chunk in slint.split("ComboPopup {").skip(1) {
                total += 1;
                let block = chunk.split("\n    }").next().unwrap_or("");
                if block.contains("reveal-request:") && block.contains(".reveal-request;") {
                    wired += 1;
                }
            }
        }
        assert!(total >= 15, "scan found only {total} ComboPopup usages");
        assert_eq!(wired, total, "every ComboPopup must forward reveal-request");
        // Menus: each scrollable panel (menu leaf/mid/drop,
        // context leaf/sub/top) reveals its highlighted row on
        // request as well as on selection change.
        for (file, panels) in [("menu_strip.slint", 3), ("context_menu.slint", 3)] {
            let slint = std::fs::read_to_string(ui.join(file)).unwrap();
            assert_eq!(
                slint.matches("changed reveal-req =>").count(),
                panels,
                "{file}: every scrollable panel must reveal on request"
            );
        }
        let main_window = std::fs::read_to_string(ui.join("main_window.slint")).unwrap();
        assert!(
            main_window.matches("nav-reveal-request").count() >= 3,
            "MainWindow must own and forward the nav reveal request"
        );
        // Rust nav handlers bump it on every menu/context
        // navigation key and type-ahead character (incl. the
        // Space-in-search branches), changed highlight or not.
        let main_rs = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/main.rs"),
        )
        .unwrap();
        assert!(
            main_rs.matches("bump_nav_reveal(&win)").count() >= 6,
            "menu/context key+char handlers must bump the reveal request, found {}",
            main_rs.matches("bump_nav_reveal(&win)").count()
        );
    }

    /// Startup/Trial/Register/Welcome audit: a TrialForm that fails
    /// to create/show at the startup gate must NOT fail open into the
    /// full app (that silently bypasses the trial/licence gate for
    /// an unlicensed launch); C# `TrialForm` ctor/`ShowDialog`
    /// throwing routes to `Program.Main`'s catch -> ExceptionForm +
    /// exit, which here is the panic boundary in `main`. Register /
    /// Welcome dialog create/show failures must surface an error box
    /// instead of a dead click / silent skip (eprintln is invisible
    /// in the GUI). A disabled DlgButton (trial-expired Evaluate)
    /// must not fire through its accessible default action either.
    #[test]
    fn startup_dialog_failures_surface_instead_of_failing_open() {
        let src = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/dialog_shell.rs"),
        )
        .unwrap();
        // Gate failure paths panic (ExceptionForm + exit), never
        // resolve the gate into the main window.
        let gate = src
            .split("fn open_startup_trial_gate")
            .nth(1)
            .unwrap()
            .split("fn exit_from_startup_gate")
            .next()
            .unwrap();
        assert!(
            gate.contains("startup_gate_form_failed"),
            "gate create/show failure must route to the fatal path"
        );
        assert_eq!(
            gate.matches("resolve_startup_gate").count(),
            1,
            "only the Evaluate path may resolve the startup gate"
        );
        // Register + Welcome failures report to the user.
        for (what, needle) in [
            (
                "register",
                "report_dialog_failure(\"create register dialog\"",
            ),
            ("register", "report_dialog_failure(\"show register dialog\""),
            ("welcome", "report_dialog_failure(\"create welcome dialog\""),
            ("welcome", "report_dialog_failure(\"show welcome dialog\""),
        ] {
            assert!(
                src.contains(needle),
                "{what} failure must surface: {needle}"
            );
        }
        // Disabled buttons stay disabled for accessibility actions.
        let base = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui/edit_dialog_base.slint"),
        )
        .unwrap();
        assert!(
            base.contains("accessible-action-default => { if (root.enabled) { root.clicked(); } }"),
            "DlgButton accessible action must respect enabled"
        );
    }


    /// A file the user explicitly picked in the Open/Import picker
    /// that turns out missing (typed path in the fallback picker, a
    /// directory, deleted between pick and load) must surface the
    /// same "Cannot load/import … File not found" error the recent
    /// list and file-drop paths already show — a silent refresh-only
    /// arm is a dead click: the dialog closes and nothing happens,
    /// with the document (and its dirty state) left unexplained.
    #[test]
    fn picked_open_and_import_not_found_surface_error() {
        let src = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/dialog_shell.rs"),
        )
        .unwrap();
        for (arm, verb) in [
            ("MenuOutcome::PickOpenFile =>", "Cannot load {shown_name}:"),
            (
                "MenuOutcome::PickImportFile =>",
                "Cannot import {shown_name}:",
            ),
        ] {
            let section = src
                .split(arm)
                .nth(1)
                .unwrap_or_else(|| panic!("{arm} arm missing"))
                .split("MenuOutcome::")
                .next()
                .unwrap();
            assert!(
                !section.contains("FileOutcome::NotFound => ctx.refresh.set(true)"),
                "{arm} NotFound must not be a silent refresh"
            );
            assert!(
                section.contains("File not found. It may have been moved or deleted."),
                "{arm} NotFound must surface the not-found error"
            );
            assert!(
                section.matches(verb).count() >= 2,
                "{arm} must report NotFound with the same {verb:?} surface as read/parse errors"
            );
        }
    }

    /// Dialog-failure audit (residual of the startup-gate batch):
    /// EVERY dialog create/show failure in the shell + edit3 pickers
    /// must surface an error box, not a dead click (eprintln is
    /// invisible in the GUI). State cleanup (Cancel path, hotkey
    /// resume, prompt reply) still runs — the report is in addition,
    /// ordered like the launcher paths. Checkbox/radio (both the
    /// edit-dialog and misc-widget variants) must expose an
    /// accessible default action with the same enabled guard as
    /// DlgButton, or screen-reader activation is a dead click too.
    #[test]
    fn dialog_failures_and_checkable_accessible_actions_surface() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let shell = std::fs::read_to_string(dir.join("src/dialog_shell.rs")).unwrap();
        let edit3 = std::fs::read_to_string(dir.join("src/dialogs_edit3.rs")).unwrap();
        for needle in [
            "report_dialog_failure(\"open edit dialog\"",
            "report_dialog_failure(\"create settings dialog\"",
            "report_dialog_failure(\"show settings dialog\"",
            "report_dialog_failure(\"create schedule dialog\"",
            "report_dialog_failure(\"show schedule dialog\"",
            "report_dialog_failure(\"create hotkey-bind dialog\"",
            "report_dialog_failure(\"show hotkey-bind dialog\"",
            "report_dialog_failure(\"create about dialog\"",
            "report_dialog_failure(\"show about dialog\"",
            "report_dialog_failure(\"create update progress\"",
            "report_dialog_failure(\"show update progress\"",
            "report_dialog_failure(\"create update dialog\"",
            "report_dialog_failure(\"show update dialog\"",
            "report_dialog_failure(\"create prompt dialog\"",
            "report_dialog_failure(\"show prompt dialog\"",
            "report_dialog_failure(\"create bulk-timeouts dialog\"",
            "report_dialog_failure(\"show bulk-timeouts dialog\"",
        ] {
            assert!(
                shell.contains(needle),
                "missing dialog-failure report: {needle}"
            );
        }
        for needle in [
            "report_dialog_failure(\"open color picker\"",
            "report_dialog_failure(\"open region capture\"",
        ] {
            assert!(
                edit3.contains(needle),
                "missing picker-failure report: {needle}"
            );
        }
        // No eprintln-only dialog create/show/open failure remains in
        // either file (the report helper itself keeps its eprintln).
        for (name, src) in [("dialog_shell", &shell), ("dialogs_edit3", &edit3)] {
            for line in src.lines() {
                let line = line.trim();
                assert!(
                    !(line.starts_with("eprintln!(\"openrecorder: cannot ")
                        && !line.contains("exception dialog")
                        && (line.contains("dialog")
                            || line.contains("picker")
                            || line.contains("capture")
                            || line.contains("progress"))),
                    "{name}: eprintln-only dialog failure remains: {line}"
                );
            }
        }
        // Main/launcher window creation failure must not be a silent
        // no-start: it routes to the ExceptionForm path (whose own
        // failure falls back to a native error box).
        let main = std::fs::read_to_string(dir.join("src/main.rs")).unwrap();
        assert!(
            main.contains("\"openrecorder: cannot create main window: {}\""),
            "main-window create failure must surface"
        );
        let launcher =
            std::fs::read_to_string(dir.join("src/bin/openrecorder-launcher.rs")).unwrap();
        assert!(
            launcher.contains("\"openrecorder-launcher: cannot create launcher window: {}\""),
            "launcher-window create failure must surface"
        );
        // Checkable accessible default actions, enabled-guarded, in
        // both widget families; link/slider/spin actions likewise.
        let base = std::fs::read_to_string(dir.join("ui/edit_dialog_base.slint")).unwrap();
        let misc = std::fs::read_to_string(dir.join("ui/dialogs/misc_widgets.slint")).unwrap();
        for (name, src) in [("edit_dialog_base", &base), ("misc_widgets", &misc)] {
            assert!(
                src.contains(
                    "accessible-action-default => { if (root.enabled) { root.checked = !root.checked; root.toggled(); } }"
                ),
                "{name}: checkbox accessible action must toggle when enabled"
            );
            assert!(
                src.contains(
                    "accessible-action-default => { if (root.enabled) { root.clicked(); } }"
                ),
                "{name}: radio accessible action must select when enabled"
            );
        }
        assert!(
            misc.contains(
                "accessible-action-default => { if (root.enabled) { root.clicked-link(); } }"
            ),
            "WinLink accessible action must respect enabled"
        );
        assert!(
            misc.contains("accessible-action-increment => { if (root.enabled)"),
            "slider/spin accessible increment must respect enabled"
        );
    }

    /// Combo accessible-expand audit (residual of the checkable
    /// batch): both combobox-role widgets declared
    /// expandable/expanded but had no expand action, so a screen
    /// reader could see the dropdown state yet never open it.
    /// Expand must mirror the caret/F4 semantics (enabled-guarded,
    /// open-only — Slint has no collapse action), dropdown items
    /// must respect enabled, disabling a combo/picker must close
    /// its popup, and the calendar popup's nav/day cells need
    /// accessible actions like their click handlers. A dead
    /// fallback-prompt helper must leave a structured log record:
    /// it is the last error channel, so stderr alone (invisible in
    /// the GUI) is a silent failure.
    #[test]
    fn combo_expand_and_fallback_helper_failure_surface() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let base = std::fs::read_to_string(dir.join("ui/edit_dialog_base.slint")).unwrap();
        assert!(
            base.contains(
                "accessible-action-expand => { if (root.enabled && root.values.length > 0) { root.open = true; ti.focus(); } }"
            ),
            "EditableCombo accessible expand must open like F4/caret when enabled"
        );
        assert!(
            base.contains("changed enabled => { if (!root.enabled) { root.open = false; } }"),
            "disabling EditableCombo must close its dropdown"
        );
        assert!(
            base.contains("accessible-action-default => {\n                    if (root.enabled) {"),
            "dropdown item accessible action must respect enabled"
        );
        let picker =
            std::fs::read_to_string(dir.join("ui/dialogs/win_datetime_picker.slint")).unwrap();
        assert!(
            picker.contains(
                "accessible-action-expand => { if (root.enabled) { root.popup-open = true; edit-input.focus(); } }"
            ),
            "WinDateTimePicker accessible expand must open the calendar when enabled"
        );
        assert!(
            picker
                .contains("changed enabled => { if (!root.enabled) { root.popup-open = false; } }"),
            "disabling WinDateTimePicker must close its calendar"
        );
        for label in [
            "Previous year",
            "Previous month",
            "Next month",
            "Next year",
        ] {
            assert!(
                picker.contains(&format!("accessible-label: \"{label}\"")),
                "calendar nav accessible label missing: {label}"
            );
        }
        assert!(
            picker.contains("accessible-action-default => { if (root.enabled) { root.pick-day(day-cell.cy, day-cell.cm, day-cell.cd); } }"),
            "calendar day accessible action must commit like click when enabled"
        );
        let fallback = std::fs::read_to_string(dir.join("src/fallback_prompt.rs")).unwrap();
        assert!(
            fallback.contains("fallback-prompt.log") && fallback.contains("log_helper_failure"),
            "dead fallback helper must leave a structured log record"
        );
    }

    /// Calendar day cells: the selected day (light-blue fill),
    /// today (amber fill) and the keyboard focus day (solid-blue
    /// fill, moved by arrows and committed by Enter) are marked
    /// by colour alone, but every cell's accessible name was just
    /// its ISO date — a screen reader user browsing the 42 day
    /// buttons heard 42 identical-shaped dates with no sign which
    /// one is the current value, which is today, or which day
    /// Enter would commit, unlike the combo dropdown rows whose
    /// highlighted state is announced. Slint buttons have no
    /// selected-item property, so the state rides in the name
    /// (same idiom as command-list nesting level); plain days keep
    /// the bare date.
    #[test]
    fn calendar_day_accessible_name_carries_selected_today_and_focused() {
        let picker = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("ui/dialogs/win_datetime_picker.slint"),
        )
        .unwrap();
        assert!(
            picker.contains(
                "accessible-label: day-cell.cy.to-string-unlocalized() \
                 + \"-\" + root.pad2(day-cell.cm) + \"-\" + root.pad2(day-cell.cd) \
                 + (day-cell.sel ? \", selected\" : \"\") \
                 + (day-cell.today-mark ? \", today\" : \"\") \
                 + (day-cell.foc ? \", focused\" : \"\");"
            ),
            "calendar day accessible name must carry selected/today/focused state"
        );
    }

    /// Launcher rows: the currently-playing macro is marked only by
    /// a green hotkey-text tint (`row.playing ? #008000`), but the
    /// row's accessible name was just the hotkey and its description
    /// just the macro path — a screen reader user browsing the list
    /// could not tell which macro is playing. Slint list-items have
    /// no playing/status property, so the state rides in the name
    /// (same idiom as calendar selected/today); idle rows keep the
    /// bare hotkey and visuals are unchanged.
    #[test]
    fn launcher_row_accessible_name_carries_playing_state() {
        let launcher = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("ui/launcher_window.slint"),
        )
        .unwrap();
        assert!(
            launcher.contains(
                "accessible-label: row.hotkey + (row.playing ? \", playing\" : \"\");"
            ),
            "launcher row accessible name must carry playing state"
        );
    }

    /// Launcher row enable checkbox: its accessible name was just
    /// `"Enable " + row.hotkey`, so every unbound entry announced
    /// the identical "Enable None" (and disabled duplicates of one
    /// chord likewise) with no sign which macro the toggle arms —
    /// the row's macro-path description does not ride on the
    /// checkbox. The macro path must ride in the checkbox name,
    /// like the row description carries it for the list item.
    #[test]
    fn launcher_row_checkbox_accessible_name_carries_macro_path() {
        let launcher = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("ui/launcher_window.slint"),
        )
        .unwrap();
        assert!(
            launcher.contains(
                "accessible-label: \"Enable \" + row.hotkey + \" for \" + row.macro-path;"
            ),
            "launcher row checkbox accessible name must carry the macro path"
        );
    }

    /// Color picker: the sampled colour is conveyed only by the
    /// swatch background, but its accessible value was just the
    /// cursor coordinates — a screen reader user pressing F2 could
    /// not tell which RGB value would land in the macro. The hex
    /// text (same `format_color_hex` spelling the RGB field gets)
    /// must ride in the accessible value ahead of the coordinates,
    /// and stay absent before the first sample.
    #[test]
    fn color_picker_accessible_value_carries_sampled_rgb() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let picker =
            std::fs::read_to_string(dir.join("ui/dialogs/misc_color_picker.slint")).unwrap();
        assert!(
            picker.contains("in-out property <string> sampled-rgb: \"\";")
                && picker.contains(
                    "accessible-value: (root.sampled-rgb != \"\" \
                     ? \"RGB \" + root.sampled-rgb + \", \" : \"\") \
                     + \"X \" + root.cursor-x + \", Y \" + root.cursor-y;"
                ),
            "color picker accessible value must carry the sampled RGB hex"
        );
        // Both the 100ms poll and the F2 confirm refresh the readout,
        // so both must push the hex text alongside the swatch colour.
        let edit3 = std::fs::read_to_string(dir.join("src/dialogs_edit3.rs")).unwrap();
        assert_eq!(
            edit3
                .matches("form.set_sampled_rgb(format_color_hex(p.color).into());")
                .count(),
            2,
            "poll and confirm must both update sampled-rgb"
        );
    }

    /// Combo dropdown rows: the keyboard-highlighted row (the one
    /// Enter/Tab commits) is marked only by the blue fill, while
    /// `accessible-item-selected` reports the committed
    /// `current-index` — once arrows move the highlight away from
    /// the committed value, a screen reader user browsing the open
    /// list hears the old value as selected and no sign which row
    /// Enter will pick. The highlight must ride in the row name
    /// (same idiom as calendar selected/today) in BOTH dropdown
    /// implementations (in-window list and external ComboPopup);
    /// unhighlighted rows keep the bare item text.
    #[test]
    fn combo_dropdown_row_accessible_name_carries_highlight() {
        let base = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui/edit_dialog_base.slint"),
        )
        .unwrap();
        assert_eq!(
            base.matches(
                "accessible-label: item + (i == root.highlighted-index \
                 ? \", highlighted\" : \"\");"
            )
            .count(),
            2,
            "both combo dropdowns must carry the highlight in the row name"
        );
        // The committed value stays announced via item-selected.
        assert_eq!(
            base.matches("accessible-item-selected: i == root.current-index;")
                .count(),
            2,
            "committed selection must stay in accessible-item-selected"
        );
    }

    /// Menu/palette popup rows: the keyboard-highlighted row (the
    /// one Enter/Space activates, moved by arrows/type-ahead and
    /// written by hover) is marked only by the blue fill, while
    /// every row's accessible name was its bare label — a screen
    /// reader user browsing an open menu heard no sign which row
    /// Enter would fire. The highlight must ride in the row name
    /// (same idiom as the combo dropdown) on every popup surface:
    /// menu strip (leaf/mid/drop panels, Recent files + Clear,
    /// menu-bar titles in keyboard mode), command-list context
    /// menu (all three levels), toolbar caret dropdown, palette
    /// child/overflow popups and the text-field context menu.
    /// A submenu owner lit only because its popup is open is NOT
    /// "highlighted" — that state is already announced via
    /// accessible-expanded — so the suffix keys off the keyboard
    /// selection (`key-sel`/`highlight`/`sel-top`), not `lit`;
    /// unhighlighted rows keep the bare label.
    #[test]
    fn menu_palette_popup_row_accessible_name_carries_highlight() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let read = |rel: &str| std::fs::read_to_string(dir.join(rel)).unwrap();
        let item_highlighted = "accessible-label: item.label \
            + (item.enabled && root.key-sel == i ? \", highlighted\" : \"\");";

        let strip = read("ui/menu_strip.slint");
        assert_eq!(
            strip.matches(item_highlighted).count(),
            3,
            "menu strip leaf/mid/drop panels must carry the highlight"
        );
        for expr in [
            "accessible-label: root.labels[i] \
             + (root.key-sel == i ? \", highlighted\" : \"\");",
            "accessible-label: \"Clear recent items\" \
             + (root.key-sel == root.files.length + 1 \
             ? \", highlighted\" : \"\");",
            "accessible-label: t \
             + (root.menu-kb && root.sel-top == i ? \", highlighted\" : \"\");",
        ] {
            assert!(
                strip.contains(expr),
                "menu strip Recent/Clear/title rows must carry the highlight: {expr}"
            );
        }

        let ctx = read("ui/context_menu.slint");
        assert_eq!(
            ctx.matches(item_highlighted).count(),
            3,
            "context menu levels must carry the highlight"
        );

        let menus = read("ui/menus.slint");
        assert!(
            menus.contains(
                "accessible-label: row.label \
                 + (row.enabled && i == root.highlight ? \", highlighted\" : \"\");"
            ),
            "toolbar caret dropdown rows must carry the highlight"
        );

        let palette = read("ui/palette_rail.slint");
        for expr in [
            "accessible-label: child.label \
             + (i == root.highlight ? \", highlighted\" : \"\");",
            "accessible-label: e.label \
             + (i == root.highlight ? \", highlighted\" : \"\");",
        ] {
            assert!(
                palette.contains(expr),
                "palette popup rows must carry the highlight: {expr}"
            );
        }

        let base = read("ui/edit_dialog_base.slint");
        assert!(
            base.contains(
                "accessible-label: label \
                 + (root.highlighted == i && root.row-enabled(i) \
                 ? \", highlighted\" : \"\");"
            ),
            "text-field context menu rows must carry the highlight"
        );
    }

    /// Playback strip pause/play button: paused and finished both
    /// swap the icon to the play glyph and both announced the bare
    /// name "Play", yet activating it does different things —
    /// resume the paused macro mid-run vs restart a finished one
    /// from the beginning. The state distinguishing those outcomes
    /// was only in the icon/status text, not in the button's own
    /// accessible name at the point of action. Append the state
    /// (same ", <state>" idiom as the launcher playing row);
    /// the running state keeps the bare "Pause", whose action
    /// already implies playback is under way.
    #[test]
    fn playback_strip_play_button_accessible_name_carries_state() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let play = std::fs::read_to_string(dir.join("ui/playback_strip.slint")).unwrap();
        assert!(
            play.contains(
                "accessible-label: root.finished ? \"Play, finished\" \
                 : root.paused ? \"Play, paused\" : \"Pause\";"
            ),
            "playback strip play button must announce paused vs finished"
        );
        assert!(
            !play.contains("root.paused || root.finished ? \"Play\""),
            "paused and finished must not share the bare \"Play\" name"
        );
    }

    /// Playback strip status/count: the strip's buttons and
    /// progress bar carry accessible names, but the status label
    /// ("Playing...", "Waiting for user...", "Stopped.", ...) and
    /// the play count ("-" / "N of M") were plain `Text` with no
    /// accessible role/label, unlike the prompt/trial/about body
    /// text. A screen reader user could operate the strip yet
    /// never hear what playback is doing or which iteration it is
    /// on. Each label must carry its own text as its accessible
    /// name; the progress value stays on the progress indicator,
    /// so nothing is double-announced.
    #[test]
    fn playback_strip_status_and_count_carry_accessible_names() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let play = std::fs::read_to_string(dir.join("ui/playback_strip.slint")).unwrap();
        assert_eq!(
            play.matches("accessible-role: text;").count(),
            2,
            "status and count labels need a text role"
        );
        for label in [
            "accessible-label: root.status-text;",
            "accessible-label: root.play-count;",
        ] {
            assert!(
                play.contains(label),
                "playback strip accessible label missing: {label}"
            );
        }
    }

    /// Strip state changes must be announced, not just named: the
    /// playback status/count labels and the record strip's pause
    /// caption all flip while keyboard focus sits in the macro's
    /// target/recorded app (both strips are no-activate), and
    /// `accessible-live-region` was used nowhere in the UI, so a
    /// screen reader heard none of Playing/Paused/Stopped, the
    /// iteration count, or Pause/Resume recording. Polite, not
    /// assertive (state, not an interruption); the playback pause
    /// button and the continuously-ticking progress bar stay
    /// non-live to avoid double-announce/AT flooding — pinned by
    /// the exact counts.
    #[test]
    fn strip_state_changes_are_polite_live_regions() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let read = |rel: &str| std::fs::read_to_string(dir.join(rel)).unwrap();
        let play = read("ui/playback_strip.slint");
        assert_eq!(
            play.matches("accessible-live-region: polite;").count(),
            2,
            "playback status and count must be polite live regions"
        );
        assert!(
            play.contains(
                "accessible-label: root.status-text;\n        // Status flips"
            ) && play.contains("accessible-label: root.play-count;"),
            "live regions must sit on the status/count labels"
        );
        let record = read("ui/record_strip.slint");
        assert_eq!(
            record.matches("accessible-live-region: polite;").count(),
            1,
            "record pause caption must be a polite live region"
        );
        assert!(
            record.contains("accessible-label: root.pause-text;"),
            "record live region must sit on the pause button"
        );
        for (name, slint) in [("playback", &play), ("record", &record)] {
            assert!(
                !slint.contains("accessible-live-region: assertive;"),
                "{name} strip state must not interrupt AT"
            );
        }
    }

    /// Launcher playback start must be announced, not just named
    /// on the row: a global hotkey starts a macro while focus sits
    /// in another app, and `refresh_rows` rebuilds the rows model
    /// wholesale on the playing change, so a live region on the
    /// row itself would be inserted already-changed and missed.
    /// A single persistent 1x1 live region whose label flips
    /// "" -> "<hotkey>, playing" -> "" announces which hotkey
    /// started (the strip only says "Playing...", and says
    /// nothing when hide-play-window is set); clearing stays
    /// silent so finish is not double-announced with the strip's
    /// Stopped. Audit pins: main-window caption flips are
    /// user-initiated (open/save/register, mirrored in the OS
    /// window title), the update-progress status is set before
    /// the form shows and never flips, and trial text is static —
    /// none of those may gain a live region.
    #[test]
    fn launcher_playing_start_is_polite_live_region() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let read = |rel: &str| std::fs::read_to_string(dir.join(rel)).unwrap();
        let launcher = read("ui/launcher_window.slint");
        assert_eq!(
            launcher.matches("accessible-live-region: polite;").count(),
            1,
            "exactly one persistent launcher live region"
        );
        assert!(
            !launcher.contains("accessible-live-region: assertive;"),
            "launcher playing state must not interrupt AT"
        );
        assert!(
            launcher.contains("in property <string> playing-announcement:")
                && launcher.contains("accessible-label: root.playing-announcement;"),
            "live region must sit on the playing-announcement label"
        );
        let bin = read("src/bin/openrecorder-launcher.rs");
        assert!(
            bin.contains("window.set_playing_announcement(announcement.into());")
                && bin.contains(r#"format!("{}, playing", e.hotkey_display())"#),
            "refresh_rows must feed the live region the playing hotkey"
        );
        for (name, rel) in [
            ("main window", "ui/main_window.slint"),
            ("update progress", "ui/dialogs/misc_update_progress.slint"),
            ("trial", "ui/dialogs/misc_trial.slint"),
        ] {
            assert!(
                !read(rel).contains("accessible-live-region"),
                "{name} text does not flip asynchronously; no live region"
            );
        }
    }

    /// Update-failure dialog headline/footer + bulk-timeouts
    /// headline: the reason the dialog opened (free-upgrades
    /// period over, what to do) and its footer lived only in plain
    /// `Text` with no accessible role/label, unlike the
    /// prompt/trial/about body text; the decorative ":(" stays
    /// unannounced. The bulk-timeouts explanatory headline had the
    /// same gap. The record strip, by contrast, has no status or
    /// count label at all (deliberately just pause/stop buttons,
    /// both already named buttons) — its inner caption `Text`s
    /// must NOT gain a text role or the captions would be
    /// double-announced alongside the button names.
    #[test]
    fn update_fail_and_bulk_timeouts_headlines_carry_accessible_names() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let read = |rel: &str| std::fs::read_to_string(dir.join(rel)).unwrap();

        let fail = read("ui/dialogs/misc_update_fail.slint");
        assert_eq!(
            fail.matches("accessible-role: text;").count(),
            2,
            "headline and footer need a text role (sad face stays decorative)"
        );
        for label in [
            r#"accessible-label: "A new, even more awesome version of Macro Recorder was detected.\nBut unfortunately your 1-year \"free-upgrades\" period is over.\n\nWhat would you like to do?";"#,
            r#"accessible-label: "PS. And remember, you can always open an issue on GitHub...\nTalk to us, we're friendly people!";"#,
        ] {
            assert!(
                fail.contains(label),
                "update-fail accessible label missing: {label}"
            );
        }

        let bulk = read("ui/dialogs/misc_bulk_timeouts.slint");
        assert_eq!(
            bulk.matches("accessible-role: text;").count(),
            1,
            "explanatory headline needs a text role"
        );
        assert!(
            bulk.contains(
                r#"accessible-label: "Use this form to set the timeouts for the delay\nevents in the selection to the specified value.";"#
            ),
            "bulk-timeouts headline accessible label missing"
        );

        let record = read("ui/record_strip.slint");
        assert_eq!(
            record.matches("accessible-role: button;").count(),
            2,
            "record strip is just its two named buttons"
        );
        for label in [
            "accessible-label: root.pause-text;",
            "accessible-label: \"Stop recording\";",
        ] {
            assert!(
                record.contains(label),
                "record strip button label missing: {label}"
            );
        }
        assert!(
            !record.contains("accessible-role: text;"),
            "button captions must not double-announce as text"
        );
    }

    /// Trial dialog headline: the trial state (days remaining in
    /// `trial-note`, trial expired, serial invalid for this version)
    /// lived only in plain headline `Text` elements with no
    /// accessible role/label, unlike the prompt/fallback body text
    /// which declares `accessible-role: text`. A screen reader
    /// user tabbing the dialog heard a disabled "Evaluate" with no
    /// reason and never heard how many trial days remain. Each
    /// headline variant must carry its own text as its accessible
    /// name; only the visible variant is in the tree.
    #[test]
    fn trial_headline_accessible_name_carries_trial_state() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let trial = std::fs::read_to_string(dir.join("ui/dialogs/misc_trial.slint")).unwrap();
        assert_eq!(
            trial.matches("accessible-role: text;").count(),
            3,
            "all three trial headline variants need a text role"
        );
        for label in [
            "accessible-label: \"Hi! Thanks for trying our product! We LOVE new users.\\nPress \\\"evaluate\\\" to continue.\" + root.trial-note;",
            "accessible-label: \"Gosh, sorry, your serial number is not valid for this version.\\nPlease use an older version, or upgrade.\";",
            "accessible-label: \"TRIAL EXPIRED.\\nWe hope we saved you some time with our tool.\\nPlease consider buying it.\";",
        ] {
            assert!(
                trial.contains(label),
                "trial headline accessible label missing: {label}"
            );
        }
    }

    /// About dialog: its whole payload (product name, version,
    /// copyright, and the registration line — "UNREGISTERED" or
    /// "Registered to: <user>") lived only in plain `Text`
    /// elements with no accessible role/label, unlike the
    /// prompt/fallback/trial body text. A screen reader user
    /// opening About heard only the window title and "OK", never
    /// the version or whether the copy is registered. Each label
    /// must carry its own text as its accessible name.
    #[test]
    fn about_dialog_text_carries_accessible_names() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let about = std::fs::read_to_string(dir.join("ui/dialogs/misc_about.slint")).unwrap();
        assert_eq!(
            about.matches("accessible-role: text;").count(),
            5,
            "all five About labels need a text role"
        );
        for label in [
            "accessible-label: \"Macro Recorder\";",
            "accessible-label: \"Version\";",
            "accessible-label: root.version-text;",
            "accessible-label: \"Copyright OpenMacroRecorder contributors\";",
            "accessible-label: root.description-text;",
        ] {
            assert!(
                about.contains(label),
                "About accessible label missing: {label}"
            );
        }
    }

    /// HotkeyBind grid: its column headers ("Macro file" /
    /// "Hotkey" / "Modifiers") and every row cell were plain
    /// `Text` with no accessible role/label anywhere in the file,
    /// so a screen reader user heard only the dialog title and
    /// "Close" — never which macro is bound to which hotkey.
    /// Headers carry their own text (About/Trial idiom); each row
    /// is a list item named by its macro file (command-list /
    /// launcher idiom) whose description names the hotkey and
    /// modifiers columns explicitly, joined with "; " and
    /// skipping empty cells so no stray separator is announced.
    /// The grid is display-only, so rows expose no default
    /// action; the current row the list keys / type-ahead move
    /// is real selectable state and is exposed as such.
    #[test]
    fn hotkey_bind_grid_carries_accessible_names() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let bind = std::fs::read_to_string(dir.join("ui/dialogs/misc_hotkey_bind.slint")).unwrap();
        assert_eq!(
            bind.matches("accessible-role: text;").count(),
            3,
            "all three column headers need a text role"
        );
        for label in [
            "accessible-label: \"Macro file\";",
            "accessible-label: \"Hotkey\";",
            "accessible-label: \"Modifiers\";",
        ] {
            assert!(
                bind.contains(label),
                "hotkey-bind header accessible label missing: {label}"
            );
        }
        // The rows form a named list so the item count is known
        // before browsing them.
        for needle in [
            "accessible-role: list;",
            "accessible-label: \"Macro hotkey bindings\";",
            "accessible-item-count: root.rows.length;",
            "accessible-role: list-item;",
            "accessible-label: row.file == \"\" ? \"Macro file (not set)\" : row.file;",
            "accessible-description: (row.hotkey != \"\" ? \"Hotkey: \" + row.hotkey : \"\") + (row.hotkey != \"\" && row.modifiers != \"\" ? \"; \" : \"\") + (row.modifiers != \"\" ? \"Modifiers: \" + row.modifiers : \"\");",
            "accessible-item-index: i;",
        ] {
            assert!(
                bind.contains(needle),
                "hotkey-bind grid accessible semantics missing: {needle}"
            );
        }
        assert_eq!(
            bind.matches("accessible-item-count: root.rows.length;").count(),
            2,
            "list and each row must both carry the row count"
        );
        // The current row is selectable state; still no fake
        // activation on display-only rows.
        assert!(
            bind.contains("accessible-item-selectable: true;")
                && bind.contains("accessible-item-selected: i == root.current-row;")
                && !bind.contains("accessible-action-default"),
            "bind rows must expose the current row without an action"
        );
    }

    /// Settings notes + launcher footer: the informational notes
    /// that own no control — interface scale applies on next
    /// launch, 0 means infinite replay, hotkeys are system-wide,
    /// and the launcher footer's how-to — were plain `Text` with
    /// no accessible role/label, unlike the prompt/trial/about
    /// body text. Field captions stay plain: each control already
    /// announces its caption via `field-label`, so caption text
    /// would double-announce. Each note must carry its own text
    /// as its accessible name.
    #[test]
    fn settings_notes_and_launcher_footer_carry_accessible_names() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let read = |rel: &str| std::fs::read_to_string(dir.join(rel)).unwrap();

        let settings = read("ui/dialogs/misc_settings.slint");
        assert_eq!(
            settings.matches("accessible-role: text;").count(),
            3,
            "all three Settings notes need a text role"
        );
        for label in [
            r#"accessible-label: "% (applies on next launch)";"#,
            r#"accessible-label: "(set to '0' for infinite playback, until aborted)";"#,
            r#"accessible-label: "These keyboard shortcuts are \"system-wide\". This means they are fired\neven if Macro Recorder is not the foreground window.";"#,
        ] {
            assert!(
                settings.contains(label),
                "Settings note accessible label missing: {label}"
            );
        }

        let launcher = read("ui/launcher_window.slint");
        assert_eq!(
            launcher.matches("accessible-role: text;").count(),
            1,
            "launcher footer needs a text role"
        );
        assert!(
            launcher.contains(
                r#"accessible-label: "This tool allows binding saved macros to hotkeys.\nClick \"New hotkey\", then select a macro and you're done.";"#
            ),
            "launcher footer accessible label missing"
        );
    }

    /// Edit-dialog instruction line: every edit dialog sets
    /// `title-text` (the explanation at the top, e.g. REPEAT's
    /// block instructions or TYPE TEXT's what-it-does line), but
    /// `lblTitle` in the shared base was plain `Text` with no
    /// accessible role/label, so a screen reader heard the fields
    /// and buttons yet never the instructions that own no control
    /// (unlike the Settings notes / prompt / trial body text).
    /// The base must announce the line itself, bound to
    /// `title-text` so each dialog's own text is read.
    #[test]
    fn edit_dialog_instruction_line_carries_accessible_name() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let base = std::fs::read_to_string(dir.join("ui/edit_dialog_base.slint")).unwrap();
        assert_eq!(
            base.matches("accessible-role: text;").count(),
            1,
            "lblTitle needs exactly one text role in the shared base"
        );
        assert!(
            base.contains("accessible-label: root.title-text;"),
            "lblTitle accessible label must be bound to title-text"
        );
    }

    /// Image-template dialogs (Find Image / IF Image Found): whether
    /// a template image has been captured was conveyed only by the
    /// picImage preview bitmap appearing in its frame — the preview
    /// `Rectangle`/`Image` carried no accessible role/label at all,
    /// so a screen reader user tabbing the dialog heard the two
    /// "Capture..." buttons and the similarity spin but never
    /// whether an image is set (the very state OK validation
    /// rejects when missing). The preview frame must carry the
    /// image role with a label naming the captured/none state, and
    /// the inner bitmap must not surface as a second, unnamed image.
    #[test]
    fn image_preview_accessible_name_carries_captured_state() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        for rel in [
            "ui/dialogs/edit3_find_image.slint",
            "ui/dialogs/edit3_if_image.slint",
        ] {
            let src = std::fs::read_to_string(dir.join(rel)).unwrap();
            for needle in [
                "accessible-role: image;",
                "accessible-label: root.has-preview ? \"Image to search for, captured\" : \"Image to search for, none captured\";",
                "accessible-role: none;",
            ] {
                assert!(
                    src.contains(needle),
                    "{rel}: image preview accessible semantics missing: {needle}"
                );
            }
            assert_eq!(
                src.matches("accessible-role: image;").count(),
                1,
                "{rel}: exactly one announced preview image"
            );
        }
    }

    /// Image-template dialogs (Find Image / IF Image Found) each carry
    /// two buttons whose visible text is identically "Capture...":
    /// btnCapture captures the template image to search for, while
    /// btnCaptureRect captures the specific search region. DlgButton
    /// derived its accessible label from the visible text alone, so a
    /// screen reader announced two indistinguishable "Capture..."
    /// buttons and the user could not tell which target a press
    /// would overwrite. DlgButton must accept an accessible-name
    /// override (defaulting to the visible text, so every other
    /// dialog is unchanged) and both image dialogs must name each
    /// Capture button by its target.
    #[test]
    fn image_capture_buttons_carry_distinct_accessible_names() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let read = |rel: &str| std::fs::read_to_string(dir.join(rel)).unwrap();

        let base = read("ui/edit_dialog_base.slint");
        for needle in [
            "in property <string> accessible-name: \"\";",
            "accessible-label: root.accessible-name != \"\" ? root.accessible-name : root.text;",
        ] {
            assert!(
                base.contains(needle),
                "DlgButton accessible-name override missing: {needle}"
            );
        }

        for rel in [
            "ui/dialogs/edit3_find_image.slint",
            "ui/dialogs/edit3_if_image.slint",
        ] {
            let src = read(rel);
            assert_eq!(
                src.matches("text: \"Capture...\";").count(),
                2,
                "{rel}: both visible Capture buttons remain"
            );
            for needle in [
                "accessible-name: \"Capture image to search for...\";",
                "accessible-name: \"Capture search region...\";",
            ] {
                assert_eq!(
                    src.matches(needle).count(),
                    1,
                    "{rel}: exactly one Capture button named by target: {needle}"
                );
            }
        }
    }

    /// Pixel dialogs (residual of the image Capture batch): IF Pixel
    /// Color's sole "Capture..." opens the color picker and returns
    /// X, Y and RGB, while Find Pixel / IF Pixel Found each pair a
    /// descriptive "Pick a color..." with a bare region "Capture..."
    /// inside the search-rectangle group. A screen reader announced
    /// only "Capture...", naming neither target, unlike the image
    /// dialogs fixed earlier. Each must carry a descriptive
    /// accessible name via the DlgButton override; visible text
    /// stays "Capture...".
    #[test]
    fn pixel_capture_buttons_carry_descriptive_accessible_names() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let read = |rel: &str| std::fs::read_to_string(dir.join(rel)).unwrap();

        let if_pixel = read("ui/dialogs/edit3_if_pixel.slint");
        assert_eq!(
            if_pixel.matches("text: \"Capture...\";").count(),
            1,
            "IF Pixel Color: visible Capture button remains"
        );
        assert_eq!(
            if_pixel
                .matches("accessible-name: \"Capture pixel color and coordinates...\";")
                .count(),
            1,
            "IF Pixel Color: Capture must name its color+coords target"
        );

        for rel in [
            "ui/dialogs/edit3_find_pixel.slint",
            "ui/dialogs/edit3_if_pixel_found.slint",
        ] {
            let src = read(rel);
            assert_eq!(
                src.matches("text: \"Capture...\";").count(),
                1,
                "{rel}: visible Capture button remains"
            );
            assert_eq!(
                src.matches("accessible-name: \"Capture search region...\";")
                    .count(),
                1,
                "{rel}: region Capture must name its target"
            );
        }
    }

    /// File-path dialogs (residual of the Capture batches): every
    /// browse button's visible text is identically "browse...", and
    /// COPY FILE carries two of them (From source vs To destination,
    /// the latter a save dialog), so a screen reader announced
    /// indistinguishable "browse..." buttons naming no target field.
    /// Each must carry a descriptive accessible name via the
    /// DlgButton override; visible text stays "browse...".
    #[test]
    fn browse_buttons_carry_descriptive_accessible_names() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let read = |rel: &str| std::fs::read_to_string(dir.join(rel)).unwrap();

        for (rel, names) in [
            (
                "ui/dialogs/edit2_copy_file.slint",
                &[
                    "accessible-name: \"Browse for source file...\";",
                    "accessible-name: \"Browse for destination file...\";",
                ][..],
            ),
            (
                "ui/dialogs/edit2_del_file.slint",
                &["accessible-name: \"Browse for file to delete...\";"][..],
            ),
            (
                "ui/dialogs/edit2_file_open.slint",
                &["accessible-name: \"Browse for file or program...\";"][..],
            ),
            (
                "ui/dialogs/edit2_if_file_exists.slint",
                &["accessible-name: \"Browse for file to check...\";"][..],
            ),
            (
                "ui/dialogs/edit4_play_macro.slint",
                &["accessible-name: \"Browse for macro file...\";"][..],
            ),
            (
                "ui/dialogs/launcher_edit_hotkey.slint",
                &["accessible-name: \"Browse for macro file...\";"][..],
            ),
        ] {
            let src = read(rel);
            assert_eq!(
                src.matches("text: \"browse...\";").count(),
                names.len(),
                "{rel}: visible browse buttons remain"
            );
            for needle in names {
                assert_eq!(
                    src.matches(needle).count(),
                    1,
                    "{rel}: exactly one browse button named by target: {needle}"
                );
            }
        }
    }

    /// Main-surface accessible audit (residual of the combo batch):
    /// caption/toolbar/menu/palette/strip/launcher/command-list
    /// interactive elements had no accessible role/label/action at
    /// all, so a screen reader could neither name nor operate them.
    /// Actions must mirror click semantics with the same enabled /
    /// modal guards (disabled menu rows, PLAY/carets on an empty
    /// list, strip pause/abort/exit, command rows while a menu owns
    /// the keyboard); submenu owners expose expandable/expanded.
    /// Slint 1.18 has no menu/menu-item role, so menu rows use
    /// button (+ checkable/expandable state) and list rows list-item.
    #[test]
    fn main_surfaces_carry_accessible_roles_and_guarded_actions() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let read = |rel: &str| std::fs::read_to_string(dir.join(rel)).unwrap();

        let caption = read("ui/caption_button.slint");
        assert!(
            caption.contains("accessible-role: button;")
                && caption.contains(
                    "accessible-label: kind == 0 ? \"Minimize\" : kind == 1 ? \"Maximize\" : kind == 2 ? \"Restore\" : \"Close\";"
                )
                && caption.contains("accessible-action-default => { root.clicked(); }"),
            "caption buttons need a named accessible action"
        );

        let play = read("ui/playback_strip.slint");
        for (guard, cb) in [
            ("root.pause-enabled", "root.pause-resume()"),
            ("root.abort-enabled", "root.stop()"),
            ("root.exit-enabled", "root.close-strip()"),
        ] {
            assert!(
                play.contains(&format!(
                    "accessible-action-default => {{ if ({guard}) {{ {cb}; }} }}"
                )),
                "playback strip accessible action must respect {guard}"
            );
        }
        assert!(
            play.contains("accessible-role: progress-indicator;"),
            "playback progress needs a progress-indicator role"
        );

        let rec = read("ui/record_strip.slint");
        assert!(
            rec.contains("accessible-label: root.pause-text;")
                && rec.contains("accessible-action-default => { root.toggle-pause(); }")
                && rec.contains("accessible-label: \"Stop recording\";")
                && rec.contains("accessible-action-default => { root.stop(); }"),
            "record strip buttons need named accessible actions"
        );

        let menus = read("ui/menus.slint");
        assert!(
            menus.contains(
                    "accessible-label: row.label \
                     + (row.enabled && i == root.highlight ? \", highlighted\" : \"\");"
                )
                && menus.contains("accessible-enabled: row.enabled;")
                && menus.contains("accessible-action-default => {")
                && menus.contains("if (row.enabled) {"),
            "caret dropdown rows need enabled-guarded accessible actions"
        );

        let strip = read("ui/menu_strip.slint");
        assert!(
            strip.matches("accessible-action-default => {").count() >= 6,
            "menu leaf/mid/recent/drop/title rows need accessible actions"
        );
        assert!(
            strip.matches("accessible-action-expand => {").count() >= 3,
            "menu submenu owners and titles need accessible expand"
        );
        assert!(
            strip
                    .matches(
                        "accessible-label: item.label \
                         + (item.enabled && root.key-sel == i ? \", highlighted\" : \"\");",
                    )
                    .count()
                    >= 3
                && strip.contains("accessible-enabled: item.enabled;")
                && strip.contains("accessible-checkable: item.checkable || item.checked;")
                && strip.contains("accessible-expanded: root.open-sub == i;")
                && strip.contains(
                        "accessible-label: t \
                         + (root.menu-kb && root.sel-top == i ? \", highlighted\" : \"\");"
                    ),
            "menu rows need label/enabled/checked/expanded state"
        );

        let ctx = read("ui/context_menu.slint");
        assert!(
            ctx.matches("accessible-action-default => {").count() >= 3
                && ctx.matches("accessible-action-expand => {").count() >= 2
                && ctx.contains("accessible-enabled: item.enabled;"),
            "context menu rows need guarded actions and expand"
        );

        let palette = read("ui/palette_rail.slint");
        assert!(
            palette.matches("accessible-action-default => {").count() >= 4
                && palette.matches("accessible-action-expand => {").count() >= 3
                && palette.contains("accessible-label: entry.tip != \"\" ? entry.tip : entry.label;")
                && palette.contains(
                        "accessible-label: child.label \
                         + (i == root.highlight ? \", highlighted\" : \"\");"
                    )
                && palette.contains(
                        "accessible-label: e.label \
                         + (i == root.highlight ? \", highlighted\" : \"\");"
                    ),
            "palette rail/popup/overflow entries need named actions"
        );

        let main = read("ui/main_window.slint");
        for label in [
            "RECORD",
            "Record special...",
            "PLAY",
            "Play special...",
            "Settings",
        ] {
            assert!(
                main.contains(&format!("accessible-label: \"{label}\";")),
                "toolbar accessible label missing: {label}"
            );
        }
        assert!(
            main.matches("accessible-enabled: root.has-commands;").count() >= 3,
            "PLAY and both carets must report disabled on an empty list"
        );

        let list = read("ui/command_list.slint");
        assert!(
            list.contains("accessible-role: list;")
                && list.contains("accessible-role: list-item;")
                && list.contains("accessible-item-selected: row.selected;")
                && list.contains("if (!root.menu-modal) {"),
            "command rows need list-item semantics guarded by menu-modal"
        );

        let launcher = read("ui/launcher_window.slint");
        assert!(
            launcher.contains(
                "accessible-action-default => { if (root.enabled) { root.clicked(); } }"
            ) && launcher.contains("accessible-label: \"Sort by Hotkey\" + (root.sort-column == 0")
                && launcher.contains("accessible-label: \"Sort by Macro\" + (root.sort-column == 1")
                && launcher.contains("accessible-role: checkbox;")
                && launcher.contains("accessible-checked: row.enabled;")
                && launcher.contains("root.row-toggled(i, !row.enabled);")
                && launcher.contains("accessible-role: list-item;"),
            "launcher toolbar/header/checkbox/rows need accessible actions"
        );
    }

    /// Launcher keyboard-only audit (residual of the main-surface
    /// batch): the launcher has no menu bar, so its toolbar
    /// (New/Delete/Play/Settings/Minimize), the click-to-sort
    /// column headers and the double-click EditHotkeyForm were
    /// mouse/accessible-action only — a keyboard-only user could
    /// navigate and Space-toggle rows but never create, delete,
    /// play, edit or sort. Toolbar buttons and sort headers must
    /// be Tab stops (WinKeyScope, like DlgButton: Space/Enter
    /// activate, focus rectangle, enabled guard), and the list
    /// must bind Enter to edit and Delete to delete-request
    /// (both already selection-based and empty-guarded in Rust).
    #[test]
    fn launcher_toolbar_and_list_are_keyboard_operable() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let launcher = std::fs::read_to_string(dir.join("ui/launcher_window.slint")).unwrap();
        assert!(
            launcher.contains("import { WinFocusRect, WinKeyScope }"),
            "launcher must reuse the dialog keyboard-focus primitives"
        );
        // Toolbar button: Tab stop with Space/Enter activation.
        assert!(
            launcher.contains("kb-scope := WinKeyScope {")
                && launcher.contains("enter-activates: true;")
                && launcher.contains("space-pressed => { if (root.enabled) { root.clicked(); } }"),
            "LauncherToolButton must be a keyboard Tab stop"
        );
        // Both sort headers: Tab stops activating their sort.
        for col in [0, 1] {
            assert!(
                launcher.contains(&format!(
                    "space-pressed => {{ root.sort-requested({col}); }}"
                )),
                "sort header {col} must be keyboard-activatable"
            );
        }
        // List Enter/Delete mirror double-click / Delete button.
        assert!(
            launcher.contains(
                "KeyBinding { keys: @keys(Return); activated => { root.edit-requested(-1); } }"
            ) && launcher.contains(
                "KeyBinding { keys: @keys(Delete); activated => { root.delete-request(); } }"
            ),
            "launcher list needs Enter=edit and Delete=delete bindings"
        );
    }

    /// Launcher sort-header announcement audit: the sort state
    /// (`sort_col`/`sort_asc`) lived only in the launcher binary,
    /// so both column headers announced a static "Sort by …"
    /// whether unsorted, sorted ascending or sorted descending —
    /// a screen-reader user activating a header got no feedback
    /// which column now orders the list or in which direction
    /// (there is no visual sort arrow either). The window now
    /// carries the sort state as properties the binary pushes on
    /// every sort, and the sorted column's header label gains a
    /// ", sorted ascending/descending" suffix; the unsorted
    /// column keeps the plain label.
    #[test]
    fn launcher_sort_headers_announce_sort_state() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let read = |rel: &str| std::fs::read_to_string(dir.join(rel)).unwrap();
        let launcher = read("ui/launcher_window.slint");
        // Sort state exposed to Slint, defaulting to the binary's
        // initial unsorted state (sort_col -1, sort_asc true).
        assert!(
            launcher.contains("in-out property <int> sort-column: -1;")
                && launcher.contains("in-out property <bool> sort-ascending: true;"),
            "launcher window must carry the sort state for its headers"
        );
        // Each header announces the state only when it is the
        // sorted column, with the direction spelled out.
        for (col, name) in [(0, "Hotkey"), (1, "Macro")] {
            assert!(
                launcher.contains(&format!(
                    "accessible-label: \"Sort by {name}\" + (root.sort-column == {col}"
                )),
                "sort header {col} label must key off its own sort state"
            );
        }
        assert_eq!(
            launcher.matches("\", sorted ascending\"").count(),
            2,
            "both sort headers must announce ascending"
        );
        assert_eq!(
            launcher.matches("\", sorted descending\"").count(),
            2,
            "both sort headers must announce descending"
        );
        // The binary pushes the new state after every sort so the
        // announcement tracks the actual view order.
        let bin = read("src/bin/openrecorder-launcher.rs");
        assert!(
            bin.contains("win.set_sort_column(st.sort_col);")
                && bin.contains("win.set_sort_ascending(st.sort_asc);"),
            "launcher binary must push sort state to the window on sort"
        );
    }

    /// Welcome/Settings/misc accessible audit (residual of the
    /// main-surface batch): the Welcome Record button and recent
    /// list are custom Rectangle/TouchArea controls (not
    /// DlgButton/ListBox widgets), the Settings tab strip had no
    /// tab semantics, GroupBoxPanel exposed no group name, and the
    /// color-picker / update-progress / region-overlay readouts
    /// were unnamed. A screen reader could neither name nor
    /// operate any of them; actions mirror click semantics with
    /// the same enabled guards.
    #[test]
    fn welcome_settings_and_misc_surfaces_carry_accessible_semantics() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let read = |rel: &str| std::fs::read_to_string(dir.join(rel)).unwrap();

        let welcome = read("ui/dialogs/misc_welcome.slint");
        assert!(
            welcome.contains("accessible-role: button;")
                && welcome.contains("accessible-label: \"Record a new macro\";")
                && welcome.contains("accessible-action-default => { root.record(); }"),
            "Welcome Record button needs a named accessible action"
        );
        assert!(
            welcome.contains("accessible-role: list;")
                && welcome.contains("accessible-label: \"Recent macros\";")
                && welcome.contains("accessible-role: list-item;")
                && welcome.contains("accessible-item-selected: i == root.sel-index;")
                && welcome.contains("accessible-enabled: root.has-recent;")
                && welcome
                    .contains("if (root.has-recent) { root.recent-picked(i); }"),
            "Welcome recent list needs list/list-item semantics guarded by has-recent"
        );

        let settings = read("ui/dialogs/misc_settings.slint");
        assert!(
            settings.contains("accessible-role: tab-list;")
                && settings.contains("accessible-role: tab;")
                && settings.contains("accessible-label: root.title;")
                && settings.contains("accessible-item-selected: root.selected;")
                && settings.contains("accessible-action-default => { root.activate(); }")
                && settings.matches("tab-index:").count() == 5,
            "Settings tab strip needs tab-list/tab semantics with index + selected state"
        );

        let base = read("ui/edit_dialog_base.slint");
        assert!(
            base.contains("accessible-role: groupbox;")
                && base.contains("accessible-label: root.title;"),
            "GroupBoxPanel must expose its caption as the group name"
        );

        let color = read("ui/dialogs/misc_color_picker.slint");
        assert!(
            color.contains("accessible-label: \"Color under mouse\";")
                && color.contains("accessible-description: \"Press F2 when done\";"),
            "color picker readout needs a name and the F2 instruction"
        );

        let progress = read("ui/dialogs/misc_update_progress.slint");
        assert!(
            progress.contains("accessible-role: progress-indicator;")
                && progress.contains("accessible-label: root.status-text;"),
            "update status needs a progress-indicator role"
        );

        let overlay = read("ui/dialogs/misc_image_overlay.slint");
        assert!(
            overlay.contains(
                "accessible-description: \"Drag to select a region. Press Escape to cancel.\";"
            ),
            "region overlay must announce the Escape cancel path"
        );
    }

    /// Scrollbar accessible audit (residual of the a11y2 batch):
    /// the hand-rolled vertical scrollbars (command list, launcher
    /// hotkey list, Welcome recent list, multiline DlgEdit) were
    /// plain Rectangles — a screen reader got no scroll position
    /// and no way to scroll except moving the list selection.
    /// Slint 1.18 has no scrollbar AccessibleRole, so each bar
    /// exposes slider semantics (the WinTrackBar pattern): percent
    /// scrolled as the value, enabled only while content
    /// overflows, increment/decrement = one line scroll with the
    /// same guards as the arrow buttons. The combo dropdown bar
    /// has its own guard below.
    #[test]
    fn scrollbars_carry_accessible_slider_semantics() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let read = |rel: &str| std::fs::read_to_string(dir.join(rel)).unwrap();

        for (rel, label) in [
            ("ui/command_list.slint", "Commands scroll position"),
            ("ui/launcher_window.slint", "Hotkeys scroll position"),
            (
                "ui/dialogs/misc_welcome.slint",
                "Recent macros scroll position",
            ),
        ] {
            let src = read(rel);
            assert!(
                src.contains("accessible-role: slider;")
                    && src.contains(&format!("accessible-label: \"{label}\";"))
                    && src.contains("accessible-value-minimum: 0;")
                    && src.contains("accessible-value-maximum: 100;")
                    && src.contains("accessible-action-increment => {")
                    && src.contains("accessible-action-decrement => {"),
                "{rel} scrollbar needs slider semantics named {label}"
            );
        }

        // Command list / launcher: percent value + line-step actions
        // guarded by scroll-enabled, mirroring the arrow buttons.
        let list = read("ui/command_list.slint");
        assert!(
            list.contains("accessible-enabled: root.scroll-enabled;")
                && list.contains(
                    "Math.round(min(max(-flick.content-y, 0px), root.max-scroll)"
                )
                && list.contains("/ root.max-scroll * 100) : 0)")
                && list.contains(
                    "accessible-action-increment => { if (root.scroll-enabled) { \
                     flick.content-y = max(flick.content-y - root.row-h, -root.max-scroll); } }"
                )
                && list.contains(
                    "accessible-action-decrement => { if (root.scroll-enabled) { \
                     flick.content-y = min(flick.content-y + root.row-h, 0px); } }"
                ),
            "command list scrollbar value/actions must mirror arrow line-scroll"
        );
        let launcher = read("ui/launcher_window.slint");
        assert!(
            launcher.contains("accessible-enabled: listview.scroll-enabled;")
                && launcher.contains(
                    "Math.round(min(max(-flick.content-y, 0px),"
                )
                && launcher.contains(
                    "listview.max-scroll) / listview.max-scroll * 100)"
                )
                && launcher.contains(
                    "accessible-action-increment => { if (listview.scroll-enabled) { \
                     flick.content-y = max(flick.content-y - listview.row-h, \
                     -listview.max-scroll); } }"
                )
                && launcher.contains(
                    "accessible-action-decrement => { if (listview.scroll-enabled) { \
                     flick.content-y = min(flick.content-y + listview.row-h, 0px); } }"
                ),
            "launcher scrollbar value/actions must mirror arrow line-scroll"
        );

        // Welcome: row-based percent + one-row steps via scroll-by.
        let welcome = read("ui/dialogs/misc_welcome.slint");
        assert!(
            welcome.contains("root.eff-scroll-row * 100 / root.max-scroll-row")
                && welcome.contains("accessible-action-increment => { root.scroll-by(1); }")
                && welcome.contains("accessible-action-decrement => { root.scroll-by(-1); }"),
            "Welcome scrollbar must report row percent and step one row"
        );

        // Multiline DlgEdit scrollbar: percent + wheel-step actions,
        // named from the field label, enabled only on overflow.
        let base = read("ui/edit_dialog_base.slint");
        assert!(
            base.contains("accessible-role: slider;")
                && base.contains("accessible-label: root.field-label + \" scroll position\";")
                && base.contains("self.scroll-y / self.max-scroll * 100")
                && base.contains("accessible-enabled: root.enabled && self.max-scroll > 0px;")
                && base.contains("accessible-action-increment => {")
                && base.contains("accessible-action-decrement => {"),
            "DlgEdit scrollbar needs slider semantics from the field label"
        );
    }

    /// Scrollbar slider completeness audit (residual of the
    /// scrollbar-a11y batch): the bars above advertised
    /// minimum/maximum/step but no orientation and no
    /// `accessible-action-set-value`, so an AT client could step
    /// but not read the axis or set the scroll percent directly
    /// (UIA RangeValue.SetValue / AccessKit SetValue), unlike
    /// Slint 1.18's own fluent Slider which sets both. The
    /// command-list/launcher percent was also unclamped, so an
    /// overscrolled Flickable could report a value outside
    /// [0, 100]. Every hand-rolled vertical bar now reports
    /// Orientation.vertical, clamps its percent, and accepts a
    /// clamped percent set-value with the same enabled guard as
    /// increment/decrement; the horizontal WinTrackBar mirrors
    /// it with Orientation.horizontal. Residual: menu/context
    /// panels and the HotkeyBind grid scroll via Flickable with
    /// no visual scrollbar (menu scroll-arrow parity), so there
    /// is no bar element to annotate there.
    #[test]
    fn scrollbar_sliders_report_orientation_and_accept_set_value() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let read = |rel: &str| std::fs::read_to_string(dir.join(rel)).unwrap();

        // One vertical bar each: command list, launcher, Welcome.
        for rel in [
            "ui/command_list.slint",
            "ui/launcher_window.slint",
            "ui/dialogs/misc_welcome.slint",
        ] {
            let src = read(rel);
            assert_eq!(
                src.matches("accessible-orientation: Orientation.vertical;")
                    .count(),
                1,
                "{rel} scrollbar must report vertical orientation"
            );
            assert!(
                src.contains("accessible-action-set-value(v) => {")
                    && src.contains("v.is-float()")
                    && src.contains("min(max(v.to-float(), 0), 100)"),
                "{rel} scrollbar must accept a clamped percent set-value"
            );
        }
        // Percent values clamped to the advertised [0, 100] range.
        let list = read("ui/command_list.slint");
        assert!(
            list.contains("min(max(-flick.content-y, 0px), root.max-scroll)"),
            "command list scrollbar percent must be clamped"
        );
        let launcher = read("ui/launcher_window.slint");
        assert!(
            launcher.contains("min(max(-flick.content-y, 0px),"),
            "launcher scrollbar percent must be clamped"
        );

        // DlgEdit + ComboScrollBar share edit_dialog_base: two
        // vertical bars, both settable, DlgEdit scroll-y clamped
        // at both ends.
        let base = read("ui/edit_dialog_base.slint");
        assert_eq!(
            base.matches("accessible-orientation: Orientation.vertical;")
                .count(),
            2,
            "DlgEdit and ComboScrollBar must report vertical orientation"
        );
        assert_eq!(
            base.matches("accessible-action-set-value(v) => {").count(),
            2,
            "DlgEdit and ComboScrollBar must accept set-value"
        );
        assert!(
            base.contains("Math.max(0px,\n            Math.min(root.scroll-pos, max-scroll))"),
            "DlgEdit scrollbar position must clamp at both ends"
        );

        // Horizontal WinTrackBar: orientation + clamped set-value.
        let widgets = read("ui/dialogs/misc_widgets.slint");
        assert!(
            widgets.contains("accessible-orientation: Orientation.horizontal;")
                && widgets.contains("accessible-action-set-value(v) => {")
                && widgets.contains("Math.max(root.minimum, Math.round(v.to-float()))"),
            "WinTrackBar must report horizontal orientation and accept set-value"
        );
    }

    /// Spinbox a11y completeness audit (residual of the
    /// scrollbar-a11y batch): WinSpinInt — the only spinbox /
    /// up-down control; all 49 usages wire field-label and
    /// min/max — advertised role/value/minimum/maximum/step and
    /// increment/decrement but no `accessible-action-set-value`,
    /// so an AT client could step by 1 but not set the value
    /// directly (UIA RangeValue.SetValue / AccessKit SetValue),
    /// unlike WinTrackBar and Slint's own SpinBox. Its
    /// accessible-value was also the verbatim typed text, so
    /// garbage/empty input (kept verbatim, rejected on OK)
    /// reported a non-numeric RangeValue. Now set-value is
    /// enabled-guarded, float-checked and clamped to
    /// [min-value, max-value] before rounding into the int
    /// value (a huge AT number must not overflow the
    /// conversion), and the reported value falls back to the
    /// last valid clamped value while the text does not parse
    /// in range (typed text now stays verbatim until OK, so an
    /// out-of-range buffer must not report past the maximum).
    #[test]
    fn spinbox_accepts_set_value_and_reports_numeric_value() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let widgets =
            std::fs::read_to_string(dir.join("ui/dialogs/misc_widgets.slint")).unwrap();
        // WinSpinInt is the first component in the file; scope the
        // pins to it so WinTrackBar's set-value cannot satisfy them.
        let spin = widgets
            .split("export component WinCheckBox")
            .next()
            .unwrap();
        for needle in [
            "accessible-role: spinbox;",
            "accessible-value-minimum: root.min-value;",
            "accessible-value-maximum: root.max-value;",
            "accessible-value-step: 1;",
            "accessible-enabled: root.enabled;",
            "accessible-action-increment => { if (root.enabled)",
            "accessible-action-decrement => { if (root.enabled)",
            "accessible-action-set-value(v) => {",
            "if (root.enabled && v.is-float()) {",
            "root.value = Math.round(min(max(v.to-float(),",
            "root.min-value), root.max-value));",
            "accessible-value: root.parseable-text().is-float()",
            "&& root.parseable-text().to-float() >= root.min-value",
            "&& root.parseable-text().to-float() <= root.max-value",
            "? root.parseable-text()",
            ": root.value.to-string-unlocalized();",
        ] {
            assert!(spin.contains(needle), "WinSpinInt missing: {needle}");
        }
        assert!(
            !spin.contains("accessible-value: root.text;"),
            "WinSpinInt must not report verbatim (possibly garbage) text"
        );
    }

    /// Stepping from out-of-range typed text: `changed text`
    /// only syncs an in-range float into `value`, so every
    /// stepping path that used to do `value += 1` rewrote the
    /// buffer from the stale value (typed 999999 at maximum
    /// 300, spinner-down showed the old value minus one).
    /// All paths — spinner halves, hold-to-repeat timer,
    /// Up/Down arrows, wheel bands, accessible increment/
    /// decrement — must go through the shared `step-by`,
    /// which clamps finite typed text into range before
    /// stepping and falls back to the last valid value for
    /// text that is not a finite number. The behavioural
    /// cases live in dialogs_misc
    /// (`spin_step_clamps_typed_text_before_stepping`); this
    /// pin covers the paths that test cannot drive (timer,
    /// wheel, accessible actions).
    #[test]
    fn spin_stepping_shares_clamp_then_step_path() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let widgets =
            std::fs::read_to_string(dir.join("ui/dialogs/misc_widgets.slint")).unwrap();
        let spin = widgets
            .split("export component WinCheckBox")
            .next()
            .unwrap();
        for needle in [
            "function step-by(delta: int)",
            "let clamped = min(max(v, root.min-value), root.max-value);",
            "t.is-float() && v * 0 == 0",
            "function parseable-text() -> string",
            "root.step-by(root.spin-state);",
            "root.step-by(scroll-bands);",
            "accessible-action-increment => { if (root.enabled) { root.step-by(1); } }",
            "accessible-action-decrement => { if (root.enabled) { root.step-by(-1); } }",
        ] {
            assert!(spin.contains(needle), "WinSpinInt missing: {needle}");
        }
        // Spinner halves + arrow keys: four more ±1 call sites.
        assert_eq!(spin.matches("root.step-by(1);").count(), 3);
        assert_eq!(spin.matches("root.step-by(-1);").count(), 3);
        assert!(
            !spin.contains("root.value +=") && !spin.contains("root.value -="),
            "no stepping path may bypass step-by and rewrite from the stale value"
        );
    }

    /// Combo dropdown scrollbar audit: a long list (112-item key
    /// list, window-title/process lists) overflowed the 200px cap
    /// with no visual scrollbar at all — mouse users got no scroll
    /// position, no thumb drag, no page/arrow zones, only wheel and
    /// keyboard. Both dropdown forms (EditableCombo internal and
    /// the external ComboPopup overlay) now render the shared
    /// ComboScrollBar while content overflows, rows give up its
    /// 17px, and it carries the same slider semantics as the other
    /// hand-rolled bars. Keyboard/wheel behaviour is unchanged
    /// (Flickable stays full-width underneath the bar).
    #[test]
    fn combo_dropdowns_draw_scrollbar_when_overflowing() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let base = std::fs::read_to_string(dir.join("ui/edit_dialog_base.slint")).unwrap();

        // Shared bar: arrows/page/thumb/repeat + slider semantics.
        assert!(
            base.contains("component ComboScrollBar inherits Rectangle {")
                && base.contains("accessible-label: root.field-label + \" scroll position\";")
                && base.contains("accessible-enabled: root.enabled && root.max-scroll > 0px;")
                && base.contains("root.sb-arm(-1, self.mouse-y);")
                && base.contains("root.sb-arm(1, self.mouse-y);")
                && base.contains("root.sb-arm(-2, root.arrow-h + self.mouse-y);")
                && base.contains("drag-start-scroll = -root.viewport-y;"),
            "ComboScrollBar needs arrow/page/thumb handling + slider semantics"
        );
        // Both dropdown forms render it only on overflow, bound to
        // the same viewport the Flickable scrolls.
        assert_eq!(
            base.matches("if root.dd-overflow : ComboScrollBar {").count(),
            2,
            "internal dropdown and ComboPopup both need the scrollbar"
        );
        assert_eq!(
            base.matches("viewport-y <=> root.dd-viewport-y;").count(),
            2,
            "scrollbar must drive the dropdown viewport"
        );
        // Rows exclude the bar width in both forms.
        assert_eq!(
            base.matches("width: parent.width - root.dd-scroll-w;").count(),
            2,
            "dropdown rows must not paint under the scrollbar"
        );
        // Thumb drag anchors the pointer in bar coords, not
        // thumb-local mouse-y: the thumb moves with the scroll, so
        // a local dy subtracts the thumb's own travel and the drag
        // runs at half speed, never reaching the track end (the
        // 112-item list could not be dragged to its last rows).
        // Same fix in the command-list and launcher bars, which
        // shared the pattern.
        assert!(
            base.contains(
                "root.drag-start-y = root.arrow-h + root.thumb-y\n                        + thumb-ta.mouse-y;"
            ) && base.contains(
                "let dy = root.arrow-h + root.thumb-y\n                        + thumb-ta.mouse-y - root.drag-start-y;"
            ),
            "combo thumb drag must use bar-coord pointer y"
        );
        let dir2 = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let list = std::fs::read_to_string(dir2.join("ui/command_list.slint")).unwrap();
        assert!(
            list.contains("root.drag-start-y = root.arrow-h + root.thumb-y")
                && list.contains("let dy = root.arrow-h + root.thumb-y"),
            "command-list thumb drag must use bar-coord pointer y"
        );
        let launcher =
            std::fs::read_to_string(dir2.join("ui/launcher_window.slint")).unwrap();
        assert!(
            launcher.contains("listview.drag-start-y = listview.arrow-h")
                && launcher.contains("let dy = listview.arrow-h + listview.thumb-y"),
            "launcher thumb drag must use bar-coord pointer y"
        );
    }

    /// Combo dropdown flip/clamp audit: the in-window list always
    /// opened below the field at its full capped height, so the
    /// lowest edit-dialog combos (popup top 185/187px in the 375px
    /// client, 200px cap) painted their last rows past the dialog's
    /// bottom edge — unclickable, scrollbar thumb clipped. A native
    /// dropdown is top-level and flips above the field near the
    /// screen bottom; both dropdown forms now flip when above is
    /// roomier and clamp the height to the roomier side either way
    /// (rows scroll), so the panel always stays inside the host
    /// window (`viewport-height`, EditDialogBase's client height).
    #[test]
    fn combo_dropdown_flips_or_clamps_inside_dialog() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let base = std::fs::read_to_string(dir.join("ui/edit_dialog_base.slint")).unwrap();

        // Both forms know the host client height and derive the
        // room below/above the field from their anchored position.
        assert_eq!(
            base.matches("in property <length> viewport-height: 375px;")
                .count(),
            2,
            "EditableCombo and ComboPopup both need the host height"
        );
        assert!(
            base.contains(
                "root.viewport-height - (root.y + root.height)"
            ) && base.contains("root.viewport-height - root.y")
                && base.contains("private property <length> dd-space-above: root.y - 21px;"),
            "space below/above must come from the anchored combo position"
        );
        // Flip only when the list does not fit below and above is
        // roomier; height clamps to the roomier side in both forms.
        assert_eq!(
            base.matches(
                "root.dd-desired-height > root.dd-space-below\n        && root.dd-space-above > root.dd-space-below;"
            )
            .count(),
            2,
            "flip condition must exist in both dropdown forms"
        );
        assert!(
            base.contains(
                "max(0px, min(root.dd-desired-height,\n            max(root.dd-space-below, root.dd-space-above)))"
            ) && base.contains(
                "height: max(0px, min(root.dd-desired-height,\n        max(root.dd-space-below, root.dd-space-above)));"
            ),
            "dropdown height must clamp to the roomier side"
        );
        // Panel placement: internal list above the field, external
        // panel above the combo (root stays at the combo bottom).
        assert!(
            base.contains("y: root.dd-flip ? -root.dd-height : parent.height;")
                && base.contains("y: root.dd-flip ? -(21px + root.height) : 0px;"),
            "flipped dropdown must render above the field"
        );
    }

    /// Menu checkable audit (residual of the main-surface batch):
    /// toggle rows exposed `accessible-checkable` only while checked,
    /// because the menu model could not distinguish a toggle row from
    /// a plain row once unchecked — a screen reader could not tell
    /// the row was toggleable at all. The model now carries an
    /// explicit `checkable` flag at every depth; the only toggle rows
    /// in the app are the two View toolbar rows (context menu, caret
    /// dropdowns and palette have no checked state), and plain rows
    /// must stay non-checkable.
    #[test]
    fn menu_toggle_rows_are_checkable_even_when_unchecked() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let read = |rel: &str| std::fs::read_to_string(dir.join(rel)).unwrap();

        let strip = read("ui/menu_strip.slint");
        assert_eq!(
            strip.matches("checkable: bool,").count(),
            3,
            "MenuLeafItem/MenuNode2/MenuNode1 all need a checkable flag"
        );
        assert_eq!(
            strip
                .matches("accessible-checkable: item.checkable || item.checked;")
                .count(),
            3,
            "leaf/mid/drop panels must expose checkable for toggle rows \
             regardless of checked state"
        );
        assert_eq!(
            strip.matches("accessible-checked: item.checked;").count(),
            3,
            "accessible-checked must keep reflecting the real state"
        );
        assert!(
            !strip.contains("accessible-checkable: item.checked;"),
            "checkable must not collapse to the checked state"
        );

        let main = read("ui/main_window.slint");
        assert_eq!(
            main.matches("checkable: true").count(),
            2,
            "exactly the two View toolbar toggle rows are checkable"
        );
        for (action, state) in [
            ("view.toggle-standard-toolbar", "root.standard-toolbar-visible"),
            ("view.toggle-insert-toolbar", "root.insert-toolbar-visible"),
        ] {
            let row = main
                .lines()
                .find(|l| l.contains(action))
                .unwrap_or_else(|| panic!("toggle row missing: {action}"));
            assert!(
                row.contains("checkable: true") && row.contains(&format!("checked: {state}")),
                "toggle row {action} must be checkable with checked bound to {state}"
            );
        }
        assert!(
            !main.contains("checkable: false"),
            "plain rows rely on the struct default (false), not literals"
        );

        // No other menu surface has toggle rows: nothing there may
        // claim checkable state.
        for rel in ["ui/context_menu.slint", "ui/menus.slint", "ui/palette_rail.slint"] {
            assert!(
                !read(rel).contains("checkable"),
                "{rel} has no toggle rows and must not expose checkable"
            );
        }
    }

    /// Slint `clicked`/`pressed` are left-button only, but
    /// `pointer-event` fires for every button (right/middle/back/
    /// forward). WinForms scrollbars, TrackBar and the image-overlay
    /// region drag react to the left button only, so every custom
    /// scrollbar/slider/overlay handler that acts on `down` must
    /// gate on `PointerEventButton.left` — otherwise a right- or
    /// middle-click pages the list, jumps the slider value, or
    /// starts/ends a region capture. Focus-only and menu-dismiss
    /// handlers stay ungated on purpose (any button focuses /
    /// dismisses in WinForms) and are not listed here.
    #[test]
    fn pointer_down_actions_gate_on_left_button() {
        let ui = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
        // (file, minimum left-gated down/up conditions)
        for (rel, min_gated) in [
            // row press/drag/marquee (3) + page-up, page-down, thumb grab
            ("command_list.slint", 6),
            // empty-area/row/check gates (4) + page-up, page-down, thumb
            ("launcher_window.slint", 7),
            // page zones x2, thumb grab, arrows x2
            ("dialogs/misc_welcome.slint", 5),
            // TrackBar down + up
            ("dialogs/misc_widgets.slint", 2),
            // region-capture overlay down + up
            ("dialogs/misc_image_overlay.slint", 2),
            // combo dropdown scrollbar down + up
            ("edit_dialog_base.slint", 2),
        ] {
            let src = std::fs::read_to_string(ui.join(rel)).unwrap();
            let gated = src.matches("PointerEventKind.down\n").count()
                + src.matches("PointerEventKind.up\n").count();
            let left_gated = src.matches("PointerEventButton.left").count();
            assert!(
                left_gated >= min_gated,
                "{rel}: only {left_gated} left-button gates, want >= {min_gated} \
                 (down/up conditions present: {gated})"
            );
        }
    }

    /// Right-click / double-click / context-menu-key parity for the
    /// command list, launcher list and welcome recent list.
    ///
    /// Already-correct behaviour pinned here: right-click selects an
    /// unselected command row (already-selected keeps the
    /// multi-selection via `focus-changed`), Shift+F10 / Menu key open
    /// the strip at the focused row, and double-click activates the
    /// row / the selection from empty space.
    ///
    /// Two gaps this pins shut:
    /// 1. With the context menu open, a right-press on another row
    ///    must move the menu there (select-under-cursor + reopen),
    ///    like WinForms/Explorer — not merely dismiss it, leaving the
    ///    actions aimed at the stale selection. The overlay catcher
    ///    therefore reports `right-press-outside` on right-DOWN and
    ///    MainWindow replays it into `context-menu-at`; the matching
    ///    right-UP must not then dismiss the reopened menu.
    /// 2. Any-button mouse-down focuses a WinForms ListView without
    ///    changing the selection. Middle/extra-button presses (and
    ///    right-presses on launcher empty space / header) previously
    ///    left keyboard focus wherever it was, so arrows/Delete went
    ///    to the wrong control and the launcher's HideSelection paint
    ///    stayed hidden.
    /// Tall Insert submenus must stay inside the window: the clone
    /// Insert panel is 596px and its IF leaf 374px anchored ~402px
    /// down, so at the preferred 698px window (and worse at the
    /// 544px minimum) an unclamped leaf/sub popup ran past the
    /// window bottom and its last rows were unreachable by mouse
    /// and invisible to keyboard nav. The drop panel already
    /// clamps + scrolls (DOC-14b); the mid/sub panels must do the
    /// same and leaf popups must clamp height + y inside the parent
    /// and scroll (a body shorter than the 374px IF leaf otherwise
    /// leaves its last rows past the window bottom).
    #[test]
    fn insert_submenu_popups_clamp_and_scroll_inside_window() {
        let ui = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
        let strip = std::fs::read_to_string(ui.join("menu_strip.slint")).unwrap();
        assert!(
            strip.contains(
                "height: min(root.items[root.open-sub].sub-h * 1px, root.height - 2px);"
            ) && strip.contains("content-h: root.items[root.open-sub].sub-h * 1px - 2px;"),
            "MenuMidPanel height must clamp to the drop panel and scroll"
        );
        assert!(
            strip.contains(
                "y: max(1px, min(1px + root.sub-anchor-y + flick.content-y, \
                 root.height - 1px - min(root.items[root.open-sub].sub-h * 1px, root.height - 2px)));"
            ) && strip
                .matches("height: min(root.items[root.open-sub].sub-h * 1px, root.height - 2px);")
                .count()
                >= 2
                && strip.matches("content-height: root.content-h;").count() >= 3,
            "MenuLeafPanel must clamp height to the mid panel and scroll its rows"
        );
        let ctx = std::fs::read_to_string(ui.join("context_menu.slint")).unwrap();
        assert!(
            ctx.contains(
                "height: min(root.items[root.open-sub].submenu-height * 1px, root.vp-h - 2px);"
            ) && ctx.contains(
                "content-h: root.items[root.open-sub].submenu-height * 1px - 2px;"
            ),
            "ContextMenuSubPanel height must clamp to the overlay and scroll"
        );
        assert!(
            ctx.contains(
                "y: max(1px, min(1px + root.sub-anchor-y + flick.content-y, \
                 root.height - 1px - min(root.items[root.open-sub].submenu-height * 1px, root.height - 2px)));"
            ) && ctx.contains(
                "height: min(root.items[root.open-sub].submenu-height * 1px, root.height - 2px);"
            ) && ctx.matches("content-height: root.content-h;").count() >= 3,
            "ContextMenuLeafPanel must clamp height to the sub panel and scroll its rows"
        );
    }

    /// The context menu's ROOT panel (488px) must clamp + scroll
    /// like its Insert submenu: the overlay flip/clamp alone pins
    /// it at y=0 when the body is shorter than the panel, leaving
    /// the last rows past the window bottom, unreachable by mouse
    /// and invisible to keyboard nav. The panel height clamps to
    /// the overlay, rows scroll in a Flickable, flip/clamp use the
    /// clamped height, and the hoisted Insert popup tracks the
    /// scrolled anchor row.
    #[test]
    fn context_menu_root_panel_clamps_and_scrolls_inside_window() {
        let ui = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
        let ctx = std::fs::read_to_string(ui.join("context_menu.slint")).unwrap();
        assert!(
            ctx.contains("private property <length> panel-h: min(root.menu-height, root.height);")
                && ctx.contains("height: root.panel-h;")
                && ctx.contains("content-h: root.menu-height - 2px;"),
            "ContextMenuPanel height must clamp to the overlay and scroll"
        );
        assert!(
            ctx.contains("root.menu-y + root.panel-h > root.height")
                && ctx.contains("root.menu-y - root.panel-h")
                && ctx.contains("max(root.height - root.panel-h, 0px)"),
            "root panel flip/clamp must use the clamped height"
        );
        assert!(
            ctx.matches("content-height: root.content-h;").count() >= 2,
            "root panel rows must scroll in a Flickable like the sub panel"
        );
        assert!(
            ctx.matches("1px + root.sub-anchor-y + flick.content-y")
                .count()
                >= 2,
            "Insert popup must track the scrolled root anchor row"
        );
        // Keyboard nav must reveal the highlighted row in every
        // panel (root included): at a clamped height the selected
        // row can start below the fold, and Enter acting on an
        // invisible row is the failure the scroll exists to avoid.
        // Row heights are fixed lengths (30px/6px, 11px elided
        // labels), so a wide font fallback or whole-window UI
        // scale cannot grow the panel past this clamp — scale
        // multiplies panel and overlay alike in logical px.
        assert!(
            ctx.matches("changed is-key-sel => {").count() >= 3
                && ctx.contains("y: max(0px, min(root.py, max(root.height - root.panel-h, 0px)));"),
            "root panel must stay inside the overlay and scroll its key selection into view"
        );
        // The scroll only engages if each panel's Flickable
        // viewport is the clamped panel height (parent - borders)
        // while its content keeps the full row height; sizing the
        // viewport to the content would silently un-clamp every
        // panel. Likewise no panel may size itself straight from
        // the unclamped menu/submenu height, and the hoisted
        // Insert popup's y must clamp against the overlay bottom
        // (vp-h), not just track its anchor row.
        assert!(
            ctx.matches("flick := Flickable {").count() >= 3
                && ctx.matches("height: parent.height - 2px;").count() >= 3
                && ctx.matches("        height: root.content-h;").count() >= 3
                && !ctx.contains("height: root.menu-height;")
                && !ctx.contains("height: root.items[root.open-sub].submenu-height * 1px;"),
            "every context-menu panel must scroll full-height content in a clamped viewport"
        );
        assert!(
            ctx.contains(
                "y: max(-root.y + 1px, min(1px + root.sub-anchor-y + flick.content-y, \
                 root.vp-h - root.y - min(root.items[root.open-sub].submenu-height * 1px, root.vp-h - 2px) - 1px));"
            ),
            "Insert popup y must clamp inside the overlay when its anchor sits low"
        );
    }

    /// Horizontal twin of the root-panel height clamp: the root
    /// panel is 418px wide, the Insert submenu 403px and leaf
    /// popups up to 442px, but none of them clamped width to the
    /// viewport — in a body narrower than the panel (minimum
    /// window width shrinks, or a future wider item) the flip/
    /// clamp pinned the left edge to the window edge and the
    /// shortcut column / submenu arrow ran off-window. Every
    /// level must clamp its effective width to the viewport
    /// (rows elide inside it, like the Recent panel) and place
    /// with the clamped width.
    #[test]
    fn context_menu_panels_clamp_width_inside_window() {
        let ui = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
        let ctx = std::fs::read_to_string(ui.join("context_menu.slint")).unwrap();
        assert!(
            ctx.contains("private property <length> panel-w: min(root.menu-width, root.width);")
                && ctx.contains("width: root.panel-w;")
                && ctx.contains("root.menu-x + root.panel-w > root.width")
                && ctx.contains("root.menu-x - root.panel-w")
                && ctx.contains("max(root.width - root.panel-w, 0px)"),
            "root panel width must clamp to the overlay and flip/clamp with it"
        );
        assert!(
            ctx.matches("property <length> pop-w: min(root.items[root.open-sub].submenu-width * 1px, root.vp-w - 2px);")
                .count()
                >= 2
                && ctx.matches("width: pop-w;").count() >= 2,
            "Insert submenu and leaf popup widths must clamp to the viewport"
        );
        assert!(
            !ctx.contains("width: root.menu-width;")
                && !ctx.contains("width: root.items[root.open-sub].submenu-width * 1px;"),
            "no context-menu panel may size itself unclamped"
        );
    }

    /// The File > Recent popup width is estimated from the longest
    /// stored path with no cap, so a deep path (>~115 chars at the
    /// 743px minimum window) made the panel wider than the window:
    /// the flip/clamp pinned its left edge to the window edge and
    /// the rest ran off-window, clipping paths mid-character with
    /// no ellipsis. The effective width must clamp to the viewport
    /// (rows elide inside it; the tooltip still shows the full
    /// path), and placement must use the clamped width.
    #[test]
    fn recent_popup_clamps_width_inside_window() {
        let ui = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
        let strip = std::fs::read_to_string(ui.join("menu_strip.slint")).unwrap();
        assert!(
            strip.contains(
                "property <length> pop-w: min(root.recent-width, root.vp-w - 2px);"
            ) && strip.contains("width: pop-w;")
                // Anchored to line start + indent: the plumbing line
                // `recent-width: root.recent-width;` contains the
                // unanchored substring and is not a width assignment.
                && !strip.contains("\n        width: root.recent-width;"),
            "MenuRecentPanel width must clamp to the viewport"
        );
    }

    /// Re-entering the already-open menu title with the mouse must
    /// not fire `index-changed` — MainWindow's handler resets the
    /// keyboard selection and closes open submenus, so an unguarded
    /// hover switch collapsed Insert > submenu (and cleared the
    /// highlight) whenever the pointer crossed back over the open
    /// title. Only hovering a DIFFERENT title switches menus.
    #[test]
    fn menu_title_rehover_does_not_reset_open_menu() {
        let ui = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
        let strip = std::fs::read_to_string(ui.join("menu_strip.slint")).unwrap();
        assert!(
            strip.contains("if (root.open-index >= 0 && root.open-index != i) {"),
            "title hover must only switch when a different menu is open"
        );
    }

    #[test]
    fn right_click_context_menu_and_any_button_focus_parity() {
        let ui = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
        let read = |rel: &str| std::fs::read_to_string(ui.join(rel)).unwrap();

        let cmd = read("command_list.slint");
        // Right-click select-under-cursor + double-click activate.
        assert!(cmd.contains("root.focus-changed(i);"));
        assert!(cmd.contains("root.activate(i);"));
        assert!(cmd.contains("root.activate-selection();"));
        // Any-button down focuses the list (middle/extra included).
        assert!(
            cmd.contains("any-button down focuses"),
            "command list must take focus on any-button mouse-down"
        );

        let main = read("main_window.slint");
        // Shift+F10 / Menu key open at the focused row.
        assert!(main.contains("command-list.context-menu-at-current();"));
        assert!(main.contains("event.text == Key.Menu"));
        // Right-press outside an open context menu replays into the
        // list's select-under-cursor + reopen path.
        assert!(
            main.contains("right-press-outside(x, y, ctrl, shift)"),
            "MainWindow must replay right-press-outside into the list"
        );

        let ctx = read("context_menu.slint");
        assert!(
            ctx.contains("callback right-press-outside(length, length, bool, bool);"),
            "context-menu overlay must report right-press-outside"
        );
        assert!(
            ctx.contains("ev.button != PointerEventButton.right"),
            "right-UP must not dismiss a menu reopened on right-DOWN"
        );

        let launcher = read("launcher_window.slint");
        // Right-click select-under-cursor, same contract as the
        // recorder list: an unselected row goes through
        // `selection-changed` (plain selects only, Ctrl toggles in,
        // Shift ranges from the anchor), an already-selected row
        // keeps the multi-selection and only moves the focused item
        // via `focus-changed` so a following Shift+click/Shift+arrow
        // ranges from the right-clicked row. Both hit areas (row
        // body and the state-image checkbox zone) must wire it, and
        // the launcher has no row context menu for the click to open
        // — Delete/Play act on the kept selection.
        assert!(launcher.contains("callback focus-changed(int);"));
        assert_eq!(
            launcher.matches("root.focus-changed(i);").count(),
            2,
            "launcher row + checkbox right-clicks must move the anchor \
             on an already-selected row"
        );
        assert_eq!(
            launcher.matches("if (!row.selected)").count(),
            2,
            "launcher right-click must branch on the row's selected state \
             in both hit areas"
        );
        assert!(
            !launcher.contains("context-menu-request"),
            "launcher rows have no context menu; right-click only \
             selects/focuses"
        );
        // Double-click edit (row + empty space) already wired.
        assert!(launcher.contains("root.edit-requested(i);"));
        assert!(launcher.contains("root.edit-requested(-1);"));
        // Any-button down focuses: empty area, row, checkbox, header.
        assert!(
            launcher.matches("any-button down focuses").count() >= 4,
            "launcher list must take focus on any-button mouse-down \
             (empty/row/checkbox/header)"
        );
    }

    /// Mouse wheel parity for the two edit-dialog controls that
    /// previously had no `scroll-event` at all: a closed ComboBox
    /// moves its selection one item per wheel notch, and a multiline
    /// TextBox scrolls its text (3 lines per notch). NumericUpDown,
    /// TrackBar and the welcome ListBox already handle the wheel in
    /// their own components; pin the combo/textbox handlers here so
    /// they cannot silently regress to dead wheel input.
    #[test]
    fn combo_and_multiline_textbox_handle_mouse_wheel() {
        let ui = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
        let src = std::fs::read_to_string(ui.join("edit_dialog_base.slint")).unwrap();
        assert!(
            src.contains("combo-wheel-scroll"),
            "EditableCombo must handle the mouse wheel (closed combo \
             selection moves one item per notch)"
        );
        assert!(
            src.contains("textbox-wheel-scroll"),
            "DlgEdit multiline must handle the mouse wheel (text \
             scrolls 3 lines per notch)"
        );
    }

    /// The multiline TextBox scrollbar (RUN CSHARP code editor, the
    /// only `show-scrollbar` user) must behave like the other
    /// hand-rolled bars (command list / launcher / combo dropdown):
    /// pressing the thumb starts a drag WITHOUT moving the scroll
    /// position, dragging clamps to [0, max-scroll], and pressing
    /// the track above/below the thumb pages toward the press
    /// (hold-to-repeat, stopping when the thumb reaches the press
    /// point). The old handler recomputed `scroll-pos` from the
    /// grab offset on mouse-down — `(mouse-y - grab) / travel *
    /// max-scroll` with `grab = mouse-y - thumb.y` is `thumb.y /
    /// travel * max-scroll`, i.e. the current scroll plus
    /// `max-scroll / travel` — so merely pressing the thumb jumped
    /// the code by that much (tens of px on a long file), a track
    /// press did the same jump instead of paging, and dragging
    /// past either end left `scroll-pos` unclamped (negative values
    /// pushed the text down out of the field).
    #[test]
    fn multiline_textbox_scrollbar_pages_and_clamps_drag() {
        let ui = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
        let src = std::fs::read_to_string(ui.join("edit_dialog_base.slint")).unwrap();
        // Scope to DlgEdit so ComboScrollBar's page zones (later in
        // the file) cannot satisfy these pins.
        let dlg = src
            .split("export component DlgEdit")
            .nth(1)
            .unwrap()
            .split("export component DlgCheckBox")
            .next()
            .unwrap();
        for needle in [
            // Track press pages toward the press, hold-to-repeat.
            "sb-page-step",
            "sb-page-action",
            // Drag is clamped at both ends.
            "Math.max(0px, Math.min(parent.max-scroll,",
        ] {
            assert!(
                dlg.contains(needle),
                "DlgEdit scrollbar missing {needle:?}: track press \
                 must page and thumb drag must clamp"
            );
        }
        // The unclamped recompute-on-press formula must be gone:
        // pressing the thumb must not move the scroll position.
        assert!(
            !dlg.contains("root.scroll-pos = (self.mouse-y - root.sb-grab)"),
            "DlgEdit scrollbar still recomputes scroll-pos from the \
             grab offset on press, jumping the text on thumb press"
        );
    }

    /// The multiline TextBox scrollbar (RUN CSHARP code editor) was
    /// the only hand-rolled bar without arrow buttons: the command
    /// list, launcher, combo dropdown and Welcome bars all draw the
    /// Win32 17px arrows (line-scroll on press, hold-to-repeat,
    /// grayed while the content fits), but DlgEdit's bar was thumb +
    /// track only, so pressing the very top/bottom of the bar paged
    /// a viewport instead of stepping one line like
    /// ScrollBars.Vertical. The arrows now sit at both ends with
    /// the thumb/track between them, step one 14px line per press
    /// (clamped), repeat while held inside the button, respond to
    /// the left button only, and clear the repeat on cancel.
    #[test]
    fn multiline_textbox_scrollbar_has_arrow_buttons() {
        let ui = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
        let src = std::fs::read_to_string(ui.join("edit_dialog_base.slint")).unwrap();
        // Scope to DlgEdit so ComboScrollBar's arrows (later in the
        // file) cannot satisfy these pins.
        let dlg = src
            .split("export component DlgEdit")
            .nth(1)
            .unwrap()
            .split("export component DlgCheckBox")
            .next()
            .unwrap();
        for needle in [
            // Arrow buttons at both ends of the bar.
            "property <length> arrow-h: 17px;",
            "sb-arrow-up := Rectangle",
            "sb-arrow-down := Rectangle",
            // Arrows arm the line actions (-1/1); the track keeps
            // the page actions (-2/2), same encoding as the other
            // bars.
            "sb.sb-page-arm(-1,",
            "sb.sb-page-arm(1,",
            "sb.sb-page-arm(-2,",
            "sb.sb-page-arm(2,",
            // One line (14px) per arrow step, clamped at the ends.
            "self.scroll-y - 14px",
            "self.scroll-y + 14px",
        ] {
            assert!(
                dlg.contains(needle),
                "DlgEdit scrollbar missing {needle:?}: ScrollBars.\
                 Vertical needs arrow buttons stepping one line"
            );
        }
        // Arrow glyphs gray out while the content fits (both ends),
        // like the command-list/launcher arrows.
        assert_eq!(
            dlg.matches("(sb.max-scroll > 0px ? #404040 : #a0a0a0)")
                .count(),
            2,
            "both DlgEdit scrollbar arrows must gray out on no overflow"
        );
        // Repeat state clears on pointer cancel as well as release
        // (track/thumb handler + both arrow buttons).
        assert!(
            dlg.matches("PointerEventKind.cancel").count() >= 3,
            "DlgEdit scrollbar arrow/track handlers must clear the \
             hold-to-repeat state on pointer cancel"
        );
    }

    /// Text-field editing affordances of the native edit control that
    /// the underlying text input does not provide on its own: the
    /// right-click / Shift+F10 / Menu-key context menu (Undo, Cut,
    /// Copy, Paste, Select All with native enablement) and the
    /// classic shortcuts Ctrl+Insert (copy), Shift+Insert (paste),
    /// Shift+Delete (cut) and Alt+Backspace (undo). Already provided
    /// by the text input itself and therefore not re-implemented:
    /// Ctrl+Z/Ctrl+Y, Ctrl+A/C/X/V, Ctrl+Left/Right and
    /// Ctrl+Backspace/Delete word ops, Shift+Home/End, double-click
    /// word / triple-click paragraph selection, I-beam cursor.
    #[test]
    fn text_field_context_menu_and_classic_shortcuts_parity() {
        let ui = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
        let read = |rel: &str| std::fs::read_to_string(ui.join(rel)).unwrap();

        let base = read("edit_dialog_base.slint");
        // Shared native-edit context menu component.
        assert!(
            base.contains("component TextEditContextMenu inherits Rectangle"),
            "DlgEdit/EditableCombo need the native edit context menu"
        );
        for label in ["\"Undo\"", "\"Cut\"", "\"Copy\"", "\"Paste\"", "\"Select All\""] {
            assert!(base.contains(label), "context menu row {label} missing");
        }
        // Right-press opens it (the text input ignores right presses,
        // so the press falls through to the field's TouchArea), and
        // Shift+F10 / Menu key open it from the keyboard.
        assert!(
            base.contains("ev.button == PointerEventButton.right"),
            "right-press must open the text context menu"
        );
        assert!(base.contains("event.text == Key.Menu"));
        assert!(base.contains("event.text == Key.F10"));
        // Classic edit shortcuts.
        for key in ["Key.Insert", "Key.Backspace"] {
            assert!(base.contains(key), "classic shortcut {key} missing");
        }
        assert!(
            base.matches("ti.cut()").count() >= 2
                && base.matches("ti.copy()").count() >= 2
                && base.matches("ti.paste()").count() >= 2
                && base.matches("ti.undo()").count() >= 2,
            "menu + shortcut paths must both drive the text input"
        );

        // NumericUpDown's edit field is the same native edit control.
        let misc = read("dialogs/misc_widgets.slint");
        assert!(
            misc.contains("TextEditContextMenu"),
            "WinSpinInt field needs the text context menu too"
        );
        assert!(misc.contains("field.cut()") && misc.contains("field.paste()"));
    }

    /// Pin the text context menu's enablement matrix and the
    /// documented API limits behind its remaining gaps. The text
    /// input exposes no delete-selection, can-undo, can-paste or
    /// byte-offset-for-position function, and no string substring
    /// operation, so: the native Delete row cannot be added without
    /// clobbering the clipboard via cut (or assigning text from
    /// outside, which clears the undo stack); Undo/Paste cannot be
    /// greyed by undo-stack/clipboard state (mirroring the stack
    /// from `edited` callbacks miscounts merged typing items and
    /// external text assignments); and right-click cannot move the
    /// caret under the pointer. Until the toolkit exposes those,
    /// Undo/Paste stay enabled on editable fields (activating Undo
    /// with an empty stack and Paste with an empty clipboard are
    /// no-ops) and the matrix below must not regress.
    #[test]
    fn text_field_context_menu_enablement_matrix() {
        let ui = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
        let read = |rel: &str| std::fs::read_to_string(ui.join(rel)).unwrap();
        let base = read("edit_dialog_base.slint");

        // Row order is the native menu order minus Delete (see above).
        assert!(
            base.contains("[\"Undo\", \"Cut\", \"Copy\", \"Paste\", \"Select All\"]"),
            "context menu rows must stay in native order"
        );
        // Enablement: Undo/Paste need an editable field, Cut needs a
        // selection on an editable field, Copy needs a selection
        // (read-only fields still copy), Select All needs text.
        for needle in [
            "if (i == 0) { return !root.read-only; }",
            "if (i == 1) { return root.has-selection && !root.read-only; }",
            "if (i == 2) { return root.has-selection; }",
            "if (i == 3) { return !root.read-only; }",
            "return root.has-text;",
        ] {
            assert!(base.contains(needle), "enablement rule missing: {needle}");
        }
        // Every host feeds the menu live selection/read-only/text
        // state: DlgEdit and EditableCombo in the base file,
        // WinSpinInt in misc widgets.
        assert_eq!(
            base.matches("has-selection: ti.cursor-position-byte-offset")
                .count(),
            2,
            "DlgEdit and EditableCombo must feed live selection state"
        );
        let misc = read("dialogs/misc_widgets.slint");
        assert!(
            misc.contains("has-selection: field.cursor-position-byte-offset"),
            "WinSpinInt must feed live selection state"
        );
        // The API-limit rationale stays documented at the component
        // so the missing Delete row is not "fixed" via cut later.
        assert!(
            base.contains("Delete would have to clobber the clipboard"),
            "Delete-row omission rationale must stay documented"
        );
    }

    /// Hold-to-repeat parity for the controls the native toolkit
    /// auto-repeats while the left button is held: the NumericUpDown
    /// spinner (step on mouse-down, first repeat after 500ms, then
    /// the interval shrinks ×7/10 per tick down to 1ms — UpDownBase
    /// DefaultTimerInterval/TimerHandler) and the ListView vertical
    /// scrollbar arrows + track page zones (step/page on mouse-down,
    /// first repeat after 200ms, then every 50ms, pausing while the
    /// pointer is outside the pressed zone and, for paging, once the
    /// thumb reaches the pointer). Plain push buttons do NOT
    /// auto-repeat natively, so DlgButton stays click-only.
    #[test]
    fn hold_to_repeat_spin_and_scrollbar_parity() {
        let ui = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
        let read = |rel: &str| std::fs::read_to_string(ui.join(rel)).unwrap();

        let misc = read("dialogs/misc_widgets.slint");
        assert!(
            misc.contains("spin-repeat-timer"),
            "WinSpinInt spinner must auto-repeat while held"
        );
        assert!(
            misc.contains("spin-interval-ms: 500"),
            "spinner first repeat must wait the native 500ms"
        );
        assert!(
            misc.contains("* 7 / 10"),
            "spinner repeat interval must accelerate ×7/10 per tick"
        );

        // Every hand-rolled vertical scrollbar, including the
        // Welcome recent-files ListBox bar.
        for rel in [
            "command_list.slint",
            "launcher_window.slint",
            "dialogs/misc_welcome.slint",
        ] {
            let src = read(rel);
            assert!(
                src.contains("sb-repeat-delay"),
                "{rel} scrollbar must arm the 200ms first-repeat delay"
            );
            assert!(
                src.contains("interval: 200ms") && src.contains("interval: 50ms"),
                "{rel} scrollbar repeat must be 200ms then 50ms"
            );
            assert!(
                src.contains("sb-repeat-action"),
                "{rel} scrollbar arrows/page zones must hold-to-repeat"
            );
        }
    }

    /// Pointer cancel (window loses capture/activation mid-hold, OS
    /// gesture takeover) delivers no pointer-up, so a hold-to-repeat
    /// armed on mouse-down must clear on cancel too — otherwise the
    /// repeat timer keeps scrolling/stepping with no button held
    /// (sb-inside stays true) until the next press on that zone.
    /// The multiline DlgEdit bar already clears on cancel; the
    /// command-list, launcher, Welcome recent-list and combo bars
    /// (4 zones each: page-up, page-down, arrow-up, arrow-down) and
    /// both NumericUpDown spinner halves must do the same.
    #[test]
    fn hold_to_repeat_clears_on_pointer_cancel() {
        let ui = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
        let read = |rel: &str| std::fs::read_to_string(ui.join(rel)).unwrap();

        // Each scrollbar zone that clears the repeat on release must
        // pair that release with a cancel branch in the same handler.
        for (rel, clears) in [
            ("command_list.slint", 5),
            ("launcher_window.slint", 5),
            // Welcome additionally clears on content-fit (its
            // conditional scrollbar can vanish mid-hold).
            ("dialogs/misc_welcome.slint", 6),
        ] {
            let src = read(rel);
            // 4 zones + the window-deactivation clear (+ the
            // Welcome content-fit clear).
            assert_eq!(
                src.matches("sb-repeat-action = 0;").count(),
                clears,
                "{rel}: expected 4 scrollbar repeat zones + deactivation"
            );
            assert!(
                src.matches("|| ev.kind == PointerEventKind.cancel")
                    .count()
                    >= 4,
                "{rel}: every scrollbar arrow/page zone must clear \
                 hold-to-repeat on pointer cancel, not only on release"
            );
        }
        // ComboScrollBar is scoped so DlgEdit's already-correct
        // sb-page cancel branches cannot satisfy this pin.
        let base = read("edit_dialog_base.slint");
        let combo = base
            .split("component ComboScrollBar")
            .nth(1)
            .unwrap()
            .split("export component EditableCombo")
            .next()
            .unwrap();
        assert_eq!(
            combo.matches("sb-repeat-action = 0;").count(),
            4,
            "ComboScrollBar: expected 4 scrollbar repeat zones"
        );
        assert!(
            combo.matches("|| ev.kind == PointerEventKind.cancel").count() >= 4,
            "ComboScrollBar: every arrow/page zone must clear \
             hold-to-repeat on pointer cancel, not only on release"
        );
        // Both spinner halves.
        let misc = read("dialogs/misc_widgets.slint");
        assert!(
            misc.matches("|| ev.kind == PointerEventKind.cancel").count() >= 2,
            "WinSpinInt: both spinner halves must clear the repeat \
             state on pointer cancel, not only on release"
        );
    }

    /// The calendar popup's nav arrows (« ‹ › ») were the last
    /// arrow/stepper surface that was click-only: the native
    /// MonthCalendar repeats while the prev/next button is held
    /// (comctl32 `MC_PREVNEXTMONTHDELAY` = 350ms), like the
    /// scrollbar arrows and spinner already do here, so reaching
    /// a month years away took one click per month. They now
    /// step on mouse-down and repeat every 350ms while held
    /// inside the button, clearing on release, pointer cancel
    /// and focus loss (deactivation / popup close). The two
    /// remaining drag latches without a cancel branch — the
    /// TrackBar thumb drag and the image-overlay region drag —
    /// likewise stayed latched after a pointer cancel (no
    /// pointer-up follows), so plain pointer movement kept
    /// moving the slider value / the next button-up reported a
    /// stale region; both clear on cancel like every other
    /// latch (deactivation already cleared them).
    #[test]
    fn hold_to_repeat_calendar_nav_and_drag_latch_cancel() {
        let ui = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
        let read = |rel: &str| std::fs::read_to_string(ui.join(rel)).unwrap();

        let picker = read("dialogs/win_datetime_picker.slint");
        assert!(
            picker.contains("nav-repeat-action")
                && picker.matches("interval: 350ms").count() >= 2,
            "calendar nav arrows must hold-to-repeat at the native \
             350ms MonthCalendar cadence"
        );
        assert_eq!(
            picker.matches("root.nav-arm(").count(),
            4,
            "all four calendar nav buttons (« ‹ › ») must arm the \
             hold-to-repeat on mouse-down"
        );
        assert!(
            picker.matches("|| ev.kind == PointerEventKind.cancel").count() >= 4,
            "every calendar nav button must clear the repeat on \
             pointer cancel, not only on release"
        );
        assert!(
            !picker.contains("clicked => { root.nav-"),
            "calendar nav must step on mouse-down only; a leftover \
             clicked handler would double-step every press"
        );

        // Scoped to WinTrackBar so the spinner halves' cancel
        // branches (earlier in the file) cannot satisfy this pin.
        let misc = read("dialogs/misc_widgets.slint");
        let trackbar = misc.split("export component WinTrackBar").nth(1).unwrap();
        assert!(
            trackbar.contains("|| ev.kind == PointerEventKind.cancel"),
            "WinTrackBar drag must clear on pointer cancel, not \
             only on release/deactivation"
        );

        let overlay = read("dialogs/misc_image_overlay.slint");
        assert!(
            overlay.contains("PointerEventKind.cancel"),
            "image-overlay region drag must clear on pointer \
             cancel, not only on release/deactivation/Escape"
        );
    }

    /// Calendar nav disabling mid-hold: each nav TouchArea is
    /// `enabled: root.enabled && root.can-*`, so the step that
    /// reaches MinDate/MaxDate (Jan 1753 / Dec 9998, or the year
    /// bounds) disables the very area holding the press. A
    /// disabled TouchArea receives no pointer-up/cancel, so
    /// without an exhaustion clear the repeat latch stays armed
    /// (timers firing no-op steps) after the button is released,
    /// and navigating the view away from the bound by keyboard
    /// would resume stepping with no button held. `nav-step`
    /// must therefore clear the latch once the held direction
    /// can no longer move.
    #[test]
    fn hold_to_repeat_calendar_nav_stops_at_date_bounds() {
        let ui = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
        let picker =
            std::fs::read_to_string(ui.join("dialogs/win_datetime_picker.slint")).unwrap();
        let step = picker
            .split("function nav-step()")
            .nth(1)
            .unwrap()
            .split("function nav-arm(")
            .next()
            .unwrap();
        for needle in [
            "root.nav-repeat-action == -2 && !root.can-prev-year",
            "root.nav-repeat-action == -1 && !root.can-prev-month",
            "root.nav-repeat-action == 1 && !root.can-next-month",
            "root.nav-repeat-action == 2 && !root.can-next-year",
            "root.nav-stop();",
        ] {
            assert!(
                step.contains(needle),
                "nav-step must clear the hold latch when the held \
                 direction reaches its date bound, missing: {needle}"
            );
        }
    }

    /// Scrollbar content-fit mid-hold (the calendar date-bound
    /// exhaustion shape, on the two bars whose press holder can
    /// vanish while held): the multiline DlgEdit bar's track and
    /// arrow TouchAreas are `enabled: root.enabled &&
    /// max-scroll > 0px`, so deleting the code down to fitting
    /// (Ctrl+A/Delete with the other hand while holding the
    /// thumb/arrow — the press focused the text input) or
    /// maximizing EditCSharpForm taller disables the very area
    /// holding the press; a disabled TouchArea receives no
    /// pointer-up/cancel, so the thumb-drag and page-repeat
    /// latches stayed armed after release and regrowing the
    /// content (undo / restore) resumed dragging/scrolling with
    /// no button held. The Welcome recent-list bar is conditional
    /// on `scroll-visible`, so enlarging the window until the
    /// rows fit destroys the pressed zone while its repeat latch
    /// and timers live on the root — same stale resume when the
    /// window shrinks again. Both must clear their latches when
    /// the content stops overflowing, and DlgEdit must clamp the
    /// now-stale `scroll-pos` so regrowth cannot jump the view.
    /// The command-list/launcher/combo bars need no such clear:
    /// their TouchAreas are not enabled-gated on overflow (the
    /// press branch checks it, release/cancel always land), and
    /// the combo latch dies with its conditional component.
    #[test]
    fn scrollbar_hold_latches_clear_when_content_fits() {
        let ui = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
        let read = |rel: &str| std::fs::read_to_string(ui.join(rel)).unwrap();

        // Scope to DlgEdit so ComboScrollBar cannot satisfy these.
        let base = read("edit_dialog_base.slint");
        let dlg = base
            .split("export component DlgEdit")
            .nth(1)
            .unwrap()
            .split("export component DlgCheckBox")
            .next()
            .unwrap();
        let fit = dlg
            .split("changed max-scroll =>")
            .nth(1)
            .expect("DlgEdit scrollbar must watch max-scroll for content-fit")
            .split("accessible-role: slider;")
            .next()
            .unwrap();
        for needle in [
            "self.max-scroll <= 0px",
            "root.sb-drag = false;",
            "self.sb-page-action = 0;",
            "self.sb-page-inside = false;",
            "self.sb-page-live = false;",
            // Stale scroll offset clamps to the shrunken range.
            "root.scroll-pos = self.max-scroll;",
        ] {
            assert!(
                fit.contains(needle),
                "DlgEdit content-fit clear missing: {needle}"
            );
        }

        let welcome = read("dialogs/misc_welcome.slint");
        let fit = welcome
            .split("changed scroll-visible =>")
            .nth(1)
            .expect("Welcome scrollbar must watch scroll-visible for content-fit")
            .split("function wheel-scroll")
            .next()
            .unwrap();
        for needle in [
            "!root.scroll-visible",
            "root.sb-repeat-action = 0;",
            "root.sb-inside = false;",
            "root.sb-repeat-live = false;",
        ] {
            assert!(
                fit.contains(needle),
                "Welcome content-fit clear missing: {needle}"
            );
        }
    }

    #[test]
    #[should_panic(expected = "startup trial dialog")]
    fn startup_gate_form_failure_is_fatal() {
        startup_gate_form_failed("create", &"no backend".to_string());
    }
}
