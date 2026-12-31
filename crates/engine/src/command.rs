use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rand::Rng;

use crate::host::{PlatformHost, PlaybackHost};
use crate::primitives::{
    is_collation_ignorable, keys_representation, ClipboardCompareType, CoordinatesMode,
    HotkeyModifiers, KeyboardEventType, MouseEventCodes, Rect,
};
use crate::settings::Settings;

/// Row text color in the command list — mirrors `ListItemColorKind`.
/// Delay is Gray, Mouse is Green, Keyboard is Blue, everything else
/// (incl. WAIT FOR CURSOR) is Red.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemColor {
    Red,
    Gray,
    Green,
    Blue,
}

/// Structural tag used by flow commands for the specified `is XCommand` checks
/// (SkipToENDIF, nested-IF counting, DelayCommand's prev/next inspection and
/// the playback engine's first-screen-command detection). Commands that don't
/// override `kind()` report `Other`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandKind {
    Other,
    /// Any `IfMacroCommand` subclass (the 10 IF conditions).
    If,
    EndIf,
    Else,
    Repeat,
    EndRepeat,
    Label,
    Keyboard,
    Mouse,
    FindPixel,
    FindImage,
    IfPixelColor,
    IfImage,
}

/// `(kind(), mouse_event_code())` of `commands[index]` — used to populate
/// `CommandContext::own_kind`/`own_mouse_event_code` at construction sites
/// outside the playback worker. Do NOT call while holding that command's
/// mutex.
#[cfg(test)]
pub(crate) fn probe(
    commands: &[SharedCommand],
    index: usize,
) -> (CommandKind, Option<MouseEventCodes>) {
    match commands.get(index) {
        Some(c) => {
            let c = c.lock().unwrap_or_else(|e| e.into_inner());
            (c.kind(), c.mouse_event_code())
        }
        None => (CommandKind::Other, None),
    }
}

thread_local! {
    /// Hotkey chords `WAIT FOR USER` registered for itself, pending a
    /// SERIALIZED unregister. The command only sees `&dyn PlatformHost`
    /// / `&mut dyn PlaybackHost` through `CommandContext` — it cannot
    /// reach the engine's `hotkey_ops` mutex — so it records the chords
    /// here instead of calling `unregister_hotkey` directly. The
    /// playback worker drains them inside
    /// `PlaybackProxy::resume_play_wait_for_user` →
    /// `Shared::resume_play_wait_for_user_hotkeys`, which holds
    /// `hotkey_ops` across BOTH the unregisters and the playback-chord
    /// re-arm. Without this serialization a raw unregister could land
    /// after a concurrent `register_playback_hotkeys` re-armed the same
    /// chord (the WAIT FOR USER abort chord IS `Settings.AbortPlayKey`),
    /// leaving the OS binding removed while the engine's slot still
    /// claims it armed — a permanently dead abort chord.
    static WAIT_USER_PENDING_UNREGISTERS: RefCell<Vec<(i32, HotkeyModifiers)>> =
        const { RefCell::new(Vec::new()) };
}

/// Record a WAIT FOR USER chord for serialized unregister — see
/// [`WAIT_USER_PENDING_UNREGISTERS`]. Called on the playback worker
/// thread; drained by `resume_play_wait_for_user_hotkeys` on the same
/// thread inside `resume_play_wait_for_user`.
pub(crate) fn defer_wait_user_unregister(vk: i32, mods: HotkeyModifiers) {
    WAIT_USER_PENDING_UNREGISTERS.with(|v| v.borrow_mut().push((vk, mods)));
}

/// Drain the pending WAIT FOR USER unregisters (worker thread only).
pub(crate) fn take_wait_user_pending_unregisters() -> Vec<(i32, HotkeyModifiers)> {
    WAIT_USER_PENDING_UNREGISTERS.with(|v| std::mem::take(&mut *v.borrow_mut()))
}

/// Drop pending entries WITHOUT unregistering — called when a new WAIT
/// FOR USER begins so chords orphaned by a panicked previous wait
/// can't be unregistered from under a new owner at the next resume.
pub(crate) fn clear_wait_user_pending_unregisters() {
    WAIT_USER_PENDING_UNREGISTERS.with(|v| v.borrow_mut().clear());
}

/// Shared command slot. Commands live behind `Arc<Mutex<..>>` so the
/// collection can be shared between the UI thread (editing, Describe) and
/// the playback worker thread, and so `CommandContext` can hold read access
/// to the list while one element is mutably borrowed for `process`.
pub type SharedCommand = Arc<Mutex<dyn MacroCommand>>;

/// Runtime state for one active REPEAT..ENDREPEAT loop. Mirrors the mutable
/// fields the specified port keeps on `RepeatCommand` itself
/// (`_internalLoopCounter`, `RepeatCount`, `CommandIndex`) — stored here
/// because trait objects can't be kept on a stack alongside the list.
///
/// `RepeatersStack` holds the command OBJECT, so entries pushed for
/// the same REPEAT share one counter/count. `command_index` identifies
/// the command slot, so entries with equal `command_index` emulate that
/// sharing: `RepeatCommand::process` makes a re-push inherit the live
/// `iteration` and writes the resolved `repeat_count` into ALL of them,
/// `EndRepeatCommand` propagates `iterate()` to siblings, and
/// `GotoCommand`/`ExitLoopCommand` zero `iteration` on remaining
/// same-command entries after their pop-reset.
#[derive(Debug, Clone)]
pub struct RepeatState {
    /// Index of the REPEAT command — the jump-back target for ENDOREPEAT.
    pub command_index: usize,
    /// RepeatCommand.RepeatCount at the time REPEAT executed (prompts,
    /// clipboard and random counts are resolved before pushing).
    pub repeat_count: i64,
    /// RepeatCommand._internalLoopCounter.
    pub iteration: i64,
    /// The stack prefix up to and including this entry is properly
    /// nested: `command_index` strictly increases and matching
    /// ENDREPEATs do not increase, so no two entries share a REPEAT
    /// and crossed entries always form a suffix. Set only when
    /// `RepeatCommand` could verify it against the precomputed
    /// [`StructureIndex`]; `false` (the default for hand-built
    /// states) keeps every consumer on its general scan, so a stale
    /// or unverified flag can only cost time, never correctness.
    /// Popping/retaining entries preserves it for the survivors.
    pub nested_prefix: bool,
}

impl RepeatState {
    pub fn new(command_index: usize, repeat_count: i64) -> Self {
        Self {
            command_index,
            repeat_count,
            iteration: 0,
            nested_prefix: false,
        }
    }

    /// Increments the counter, returns true to loop again; resets
    /// the counter and returns false when done. The count is an
    /// `i64` here and the loader saturates out-of-`i32` file values
    /// into it (a clipboard count can exceed `i32` too), so the
    /// threshold must be computed in `i64`: truncating the count
    /// to `i32` turned 2^31 into a practically infinite loop,
    /// 2^32 + 5 into 5 iterations, and a count just below
    /// `i32::MIN` into `i32::MAX`. The one retained wrap is a
    /// count of exactly `i32::MIN`, whose `count - 1` wraps to
    /// `i32::MAX` in unchecked 32-bit arithmetic.
    pub fn iterate(&mut self) -> bool {
        self.iteration = self.iteration.saturating_add(1);
        let threshold = if self.repeat_count == i64::from(i32::MIN) {
            i64::from(i32::MAX)
        } else {
            self.repeat_count.saturating_sub(1)
        };
        if self.iteration > threshold {
            self.iteration = 0;
            return false;
        }
        true
    }
}

/// Precomputed structural matching for one loaded command list:
/// each REPEAT's matching ENDREPEAT, each IF/ELSE skip target and
/// each row's EXIT LOOP target, built in O(n) passes when the list
/// is loaded for playback.
///
/// The depth-counted scans these replace are linear per command,
/// which makes playback through deeply nested REPEAT/IF structure
/// quadratic in the depth across commands (each ENDREPEAT rescanned
/// its whole body, each ELSE rescanned to its ENDIF, and an EXIT
/// LOOP ahead of a long loop body rescanned that body on every
/// outer iteration). Targets here reproduce those scans exactly,
/// including malformed structure: an unterminated REPEAT has no
/// match, an IF skip stops at the first depth-0 ELSE or ENDIF, an
/// ELSE skip at the ENDIF balancing the IFs after it (stray ELSEs
/// included), a skip with no terminator lands on the last command
/// like the capped scan, and an EXIT LOOP target is the first
/// ENDREPEAT after the row at depth 0 relative to that row — which
/// is not always the innermost active loop's ENDREPEAT (a jump into
/// an inner body, or an EXIT LOOP outside any loop, still scans
/// from its own row).
pub struct StructureIndex {
    kinds: Vec<CommandKind>,
    /// Matching ENDREPEAT per REPEAT row; `u32::MAX` elsewhere and
    /// for unterminated REPEATs.
    repeat_end: Vec<u32>,
    /// Skip target per IF/ELSE row; `u32::MAX` elsewhere.
    skip_target: Vec<u32>,
    /// EXIT LOOP target per row: the first ENDREPEAT after the row
    /// at depth 0 relative to it; `u32::MAX` when there is none.
    /// Stored for every row because EXIT LOOP has no dedicated
    /// [`CommandKind`]; only `ExitLoopCommand` reads its own row.
    exit_end: Vec<u32>,
}

impl StructureIndex {
    /// Probe every command's `kind()` once and build the index.
    /// Kinds are fixed per command object, so the index stays valid
    /// for the loaded snapshot even if a command's fields are edited.
    pub fn build(commands: &[SharedCommand]) -> Self {
        let kinds = commands
            .iter()
            .map(|c| c.lock().unwrap_or_else(|e| e.into_inner()).kind())
            .collect();
        Self::from_kinds(kinds)
    }

    pub(crate) fn from_kinds(kinds: Vec<CommandKind>) -> Self {
        let n = kinds.len();
        let mut repeat_end = vec![u32::MAX; n];
        let mut skip_target = vec![u32::MAX; n];
        let mut open_repeats: Vec<usize> = Vec::new();
        // Open IF frames: (IF row or None for a stray ELSE's
        // pseudo-frame, ELSE rows awaiting their ENDIF, whether the
        // IF already recorded its skip target at its first ELSE).
        let mut open_ifs: Vec<(Option<usize>, Vec<usize>, bool)> = Vec::new();
        for (i, &kind) in kinds.iter().enumerate() {
            match kind {
                CommandKind::Repeat => open_repeats.push(i),
                CommandKind::EndRepeat => {
                    if let Some(repeat) = open_repeats.pop() {
                        repeat_end[repeat] = i as u32;
                    }
                }
                CommandKind::If => open_ifs.push((Some(i), Vec::new(), false)),
                CommandKind::Else => match open_ifs.last_mut() {
                    Some((if_row, elses, recorded)) => {
                        if let (Some(if_row), false) = (*if_row, *recorded) {
                            skip_target[if_row] = i as u32;
                            *recorded = true;
                        }
                        elses.push(i);
                    }
                    None => open_ifs.push((None, vec![i], true)),
                },
                CommandKind::EndIf => {
                    if let Some((if_row, elses, recorded)) = open_ifs.pop() {
                        if let (Some(if_row), false) = (if_row, recorded) {
                            skip_target[if_row] = i as u32;
                        }
                        for else_row in elses {
                            skip_target[else_row] = i as u32;
                        }
                    }
                }
                _ => {}
            }
        }
        // Unterminated IF/ELSE: the capped scan lands on the last row.
        if n > 0 {
            let last = (n - 1) as u32;
            for (if_row, elses, recorded) in open_ifs {
                if let (Some(if_row), false) = (if_row, recorded) {
                    skip_target[if_row] = last;
                }
                for else_row in elses {
                    skip_target[else_row] = last;
                }
            }
        }
        // EXIT LOOP targets in one reverse pass. The stack holds
        // the ENDREPEATs to the right that are still exposed at
        // depth 0 for a scan starting just left of them: an
        // ENDREPEAT exposes itself, and a REPEAT consumes the
        // nearest exposed ENDREPEAT (a scan starting before the
        // REPEAT counts it as nesting, so that ENDREPEAT only
        // brings the depth back to 0). The scan from row `i` starts
        // after `i`, so its target is the stack top before row `i`
        // itself is folded in.
        let mut exit_end = vec![u32::MAX; n];
        let mut exposed_ends: Vec<usize> = Vec::new();
        for i in (0..n).rev() {
            if let Some(&end) = exposed_ends.last() {
                exit_end[i] = end as u32;
            }
            match kinds[i] {
                CommandKind::EndRepeat => exposed_ends.push(i),
                CommandKind::Repeat => {
                    exposed_ends.pop();
                }
                _ => {}
            }
        }
        Self {
            kinds,
            repeat_end,
            skip_target,
            exit_end,
        }
    }

    pub fn kind(&self, index: usize) -> Option<CommandKind> {
        self.kinds.get(index).copied()
    }

    /// Matching ENDREPEAT of the REPEAT at `index`: outer `None`
    /// when that row is not a REPEAT (caller falls back to its
    /// scan), inner `None` for an unterminated REPEAT.
    pub fn repeat_end(&self, index: usize) -> Option<Option<usize>> {
        if self.kinds.get(index) != Some(&CommandKind::Repeat) {
            return None;
        }
        Some(match self.repeat_end[index] {
            u32::MAX => None,
            end => Some(end as usize),
        })
    }

    /// Skip target of the IF/ELSE at `index`, or `None` when that
    /// row is neither (caller falls back to its scan).
    pub fn skip_target(&self, index: usize) -> Option<usize> {
        match self.kinds.get(index) {
            Some(CommandKind::If) | Some(CommandKind::Else) => {
                Some(self.skip_target[index] as usize)
            }
            _ => None,
        }
    }

    /// EXIT LOOP target of the row at `index`: outer `None` when
    /// the row is out of range (caller falls back to its scan),
    /// inner `None` when no depth-0 ENDREPEAT follows the row.
    pub fn exit_loop_end(&self, index: usize) -> Option<Option<usize>> {
        let &end = self.exit_end.get(index)?;
        Some(match end {
            u32::MAX => None,
            end => Some(end as usize),
        })
    }
}

/// Everything a command needs while executing — the Rust equivalent of the
/// `PlayList` (MacroCommandsCollection) + static `Host`/`Settings`
/// references that `MacroCommand.ProcessCommand` reaches through fields.
pub struct CommandContext<'a> {
    /// Index of the command currently executing (`CommandIndex`).
    pub index: usize,
    /// The command list. Read-only during playback; the collection owns it.
    pub commands: &'a [SharedCommand],
    /// Label name -> command index, maintained by the collection's Add.
    pub label_commands: &'a HashMap<String, usize>,
    /// Active REPEAT stack (`RepeatersStack`).
    pub repeaters: &'a mut Vec<RepeatState>,
    /// OS services (C# static `Host`). Shared `&` reference — `PlatformHost`
    /// methods all take `&self`, so the playback worker does NOT hold a lock
    /// across `process()` and the mouse-poll thread stays responsive.
    pub host: &'a dyn PlatformHost,
    /// Playback/UI callbacks (`PlayList.Host : IPlaybackHost`).
    pub playback: &'a mut dyn PlaybackHost,
    /// Application settings (C# static `Settings`).
    pub settings: &'a Settings,
    /// `kind()` of the command at `index`, cached by the caller before
    /// `process()` — `command_kind(index)`/`mouse_event_code(index)` return
    /// these for the current index instead of re-locking the mutex the
    /// playback worker already holds across `process()` (a command that
    /// scans a range containing its own index would otherwise
    /// self-deadlock, e.g. GOTO inside REPEAT).
    pub own_kind: CommandKind,
    pub own_mouse_event_code: Option<MouseEventCodes>,
    /// `true` when playing inside a compiled exe — the `extp.etl`
    /// template build, whose `TypeEnvirVar` treats the env var's VALUE
    /// as a .NET date-format string. The recorder/launcher builds
    /// (`reference/MacroRecorder`, `reference/MacroLauncher`) paste
    /// the raw value instead.
    pub compiled_runner: bool,
    /// Precomputed REPEAT/IF matching for `commands`, when the
    /// caller loaded the list through the playback engine. `None`
    /// (direct `process()` calls in tests) keeps the original
    /// depth-counted scans.
    pub structure: Option<&'a StructureIndex>,
}

impl CommandContext<'_> {
    pub fn command_count(&self) -> usize {
        self.commands.len()
    }

    /// Kind tag of the command at `index` — replaces `is XCommand`.
    /// Briefly locks the command's mutex; never call while holding a lock.
    /// The current index is served from `own_kind` (see field docs).
    pub fn command_kind(&self, index: usize) -> Option<CommandKind> {
        if index == self.index {
            return Some(self.own_kind);
        }
        Some(
            self.commands
                .get(index)?
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .kind(),
        )
    }

    /// `MouseCommand.MouseEventCode` of the command at `index`, if it is a
    /// mouse command — used by DelayCommand's <30ms speedup check.
    /// The current index is served from `own_mouse_event_code`.
    pub fn mouse_event_code(&self, index: usize) -> Option<MouseEventCodes> {
        if index == self.index {
            return self.own_mouse_event_code;
        }
        self.commands
            .get(index)?
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .mouse_event_code()
    }

    /// Index of the command a LABEL name points to (C#
    /// `LabelCommands[name].CommandIndex`).
    pub fn label_index(&self, name: &str) -> Option<usize> {
        self.label_commands.get(name).copied()
    }

    /// Convenience wrapper: `pause_execution(ms, rand_ms, playback)`.
    pub fn pause(&self, milliseconds: i32, randomize_ms: i32) {
        pause_execution(milliseconds, randomize_ms, Some(&*self.playback));
    }

    /// [`Self::pause`] with the deadline frozen while playback is
    /// paused — for DELAY, whose whole purpose is the wait itself.
    pub fn pause_frozen(&self, milliseconds: i32, randomize_ms: i32) {
        pause_execution_frozen(milliseconds, randomize_ms, Some(&*self.playback));
    }
}

/// Port of the abstract `MacroCommand` class. Object-safe; the 48 concrete
/// commands are `SharedCommand` (`Arc<Mutex<dyn MacroCommand>>`) slots in the
/// collection, mirroring `List<MacroCommand>`.
pub trait MacroCommand: Send {
    /// Run the command. Return value mirrors `ProcessCommand() -> int?`:
    /// `Some(i)` is an absolute jump target — the engine then does
    /// `curr = i; curr += 1`, i.e. execution resumes at `i + 1` (so returning
    /// a REPEAT/LABEL index skips re-running that command). `None` advances
    /// to the next command.
    fn process(&mut self, ctx: &mut CommandContext) -> Option<usize>;

    /// Display name verbatim (e.g. `"END IF"` while the file says `ENDIF`).
    fn command_name(&self) -> &'static str;

    /// Human-readable list columns `[type, detail1, detail2, detail3]`
    /// (`Describe()`). Default is just the command name.
    fn describe(&self) -> Vec<String> {
        vec![self.command_name().to_string()]
    }

    fn item_color(&self) -> ItemColor {
        ItemColor::Red
    }

    /// Serializer — the .mcr line for this command (`ToString()`).
    fn to_line(&self) -> String;

    /// Structural tag for flow commands; see `CommandKind`.
    fn kind(&self) -> CommandKind {
        CommandKind::Other
    }

    /// True for the four screen-scanning commands the specified playback engine
    /// detects by concrete type for the 300ms first-screen-command delay
    /// (`FindPixelCommand`, `FindImageCommand`, `IfPixelColorCommand`,
    /// `IfImageCommand` — `IfPixelFoundCommand` is NOT in the specified list).
    /// Kept separate from `kind()` because the IF commands all report
    /// `CommandKind::If` for flow bookkeeping.
    fn screen_search(&self) -> bool {
        false
    }

    /// Label name for LABEL commands (used by the collection's label map).
    fn label_name(&self) -> Option<&str> {
        None
    }

    /// Mouse event code for MOUSE commands (DelayCommand speedup check).
    fn mouse_event_code(&self) -> Option<MouseEventCodes> {
        None
    }

    /// `(VK, event type)` for KEYBOARD commands — used by the recording
    /// trimmer (`RemoveLastKeyEvent`) which can't downcast trait objects.
    fn keyboard_key_info(&self) -> Option<(i32, KeyboardEventType)> {
        None
    }

    /// True for DELAY commands — `Recorder::stop` trims the trailing run
    /// (`RemoveLastDelays`).
    fn is_delay_command(&self) -> bool {
        false
    }

    /// Delay payload in milliseconds — `Some` only on DELAY commands
    /// (MainForm `is DelayCommand` checks in BulkEditDelays/CalcDuration).
    fn delay_milliseconds(&self) -> Option<i32> {
        None
    }

    /// Bulk-edit write side for [`Self::delay_milliseconds`]
    /// (MainForm.BulkEditDelays assigns `PauseInMilliseconds`); no-op
    /// unless the command is a delay.
    fn set_delay_milliseconds(&mut self, _milliseconds: i32) {}

    /// Shift mouse X/Y by deltas (MainForm.BulkEditCoordsViaPrompt).
    /// `MouseCommand` skips `RelativeToCurrentMousePosition`; default no-op.
    fn shift_coordinates(&mut self, _dx: i32, _dy: i32) {}

    /// File path for PLAY MACRO commands (`Some` only there) — lets the
    /// collection inline the referenced macro at load time; the command
    /// itself is a runtime no-op like the specified `ProcessCommand() => null`.
    fn play_macro_path(&self) -> Option<String> {
        None
    }

    /// PLAY MACRO import hook (`MacroCommandsCollection.Add`): appends
    /// `suffix` (e.g. `"#ext1#1\0"`) to the operand so LABEL/GOTO names coming
    /// from an inlined .mcr file can't collide with the parent's. Only
    /// LABEL and GOTO commands override; everything else is a no-op.
    fn apply_import_suffix(&mut self, _suffix: &str) {}

    /// `.mcr` writer hook for the `<int> : ` delay-prefix form: `Some(ms)`
    /// when this command is a plain `DELAY : <ms>` (positive, no randomize)
    /// that `mcr_write::serialize_commands_with_delay_prefixes` may fold into
    /// a `"<ms> : <next line>"` prefix. `None` everywhere else — a
    /// randomizing or non-positive delay must keep its own `to_line()`.
    fn delay_prefix_ms(&self) -> Option<i32> {
        None
    }

    /// Edit-dialog field snapshot — `Some` only for the editable
    /// commands covered by an `Edit*Form` dialog (batches 1-4).
    /// `None` for everything else, including the non-editable
    /// WAIT FOR CURSOR.
    fn edit_dialog_fields(&self) -> Option<EditDialogFields> {
        None
    }

    /// Write side of [`Self::edit_dialog_fields`]; no-op unless the
    /// command is an editable type and `fields` is the matching variant.
    fn apply_edit_dialog_fields(&mut self, _fields: &EditDialogFields) {}
}

// ---------- edit-dialog field payloads (batch 1) ----------
//
// Plain-data snapshots of the editable fields of MouseCommand,
// KeyboardCommand, DelayCommand and the three WAIT commands, used by the
// UI edit dialogs so they never need to downcast `SharedCommand` trait
// objects. Populated via `MacroCommand::edit_dialog_fields` /
// `apply_edit_dialog_fields`.

/// `MouseCommand` editable fields (EditMouseForm).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MouseDialogFields {
    pub mouse_x: i32,
    pub mouse_y: i32,
    pub mouse_event_code: MouseEventCodes,
    /// Persisted for `Wheel` and `HorizontalWheel`.
    pub wheel_delta: i32,
    pub use_current_position_ignore_xy: bool,
    pub coordinates_mode: CoordinatesMode,
    pub randomize_coordinates_by: i32,
}

/// `KeyboardCommand` editable fields (EditKeyboardForm).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyboardDialogFields {
    /// Windows VK code.
    pub key_code: i32,
    pub key_event_type: KeyboardEventType,
}

/// `DelayCommand` editable fields (EditDelayForm).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DelayDialogFields {
    pub pause_in_milliseconds: i32,
    pub randomize: bool,
    pub randomize_milliseconds: i32,
}

/// `WaitForWindowCommand` editable fields (EditWaitForWindowForm).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitForWindowDialogFields {
    pub window_caption: String,
    /// Wait for appear (true) or disappear (false).
    pub exists: bool,
    /// 0 waits forever; the dialog stores it verbatim.
    pub pause_in_milliseconds: i64,
    pub treat_as_regex: bool,
}

/// `WaitForUserCommand` editable fields (EditWaitForUserForm).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WaitForUserDialogFields {
    /// `WaitForAnything` — any input resumes; otherwise `key`/`modifiers`
    /// name the resume hotkey.
    pub wait_for_anything: bool,
    /// Windows VK code of the resume hotkey.
    pub key: i32,
    pub modifiers: HotkeyModifiers,
    /// 0 waits forever.
    pub pause_in_milliseconds: i64,
}

/// `WaitForProcessCommand` editable fields (EditWaitProcessForm).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitForProcessDialogFields {
    pub process_name: String,
    /// Wait for appear (true) or disappear (false).
    pub exists: bool,
    /// 0 waits forever.
    pub pause_in_milliseconds: i64,
    pub treat_as_regex: bool,
}

/// Tagged union returned by [`MacroCommand::edit_dialog_fields`] — one
/// variant per editable command with an `Edit*Form` dialog.
#[derive(Debug, Clone)]
pub enum EditDialogFields {
    Mouse(MouseDialogFields),
    Keyboard(KeyboardDialogFields),
    Delay(DelayDialogFields),
    WaitForWindow(WaitForWindowDialogFields),
    WaitForUser(WaitForUserDialogFields),
    WaitForProcess(WaitForProcessDialogFields),
    // ---- batch 2 (file/window/clipboard dialogs) ----
    FileOpen(FileOpenDialogFields),
    CopyFile(CopyFileDialogFields),
    /// Shared by `DeleteFileCommand` and `IfFileExistsCommand` — both
    /// dialogs edit a single path.
    FilePath(FilePathDialogFields),
    /// Shared by `CloseWindowCommand`, `SwitchToWindowCommand`,
    /// `IfWindowExistsCommand` and `IfWindowInFocusCommand` — all four
    /// dialogs edit a caption plus the regex flag.
    WindowCaption(WindowCaptionDialogFields),
    MoveWindow(MoveWindowDialogFields),
    ProcessName(ProcessNameDialogFields),
    SetClipboard(SetClipboardDialogFields),
    IncrementClipboard(IncrementClipboardDialogFields),
    /// Shared by `TypeTextCommand`, `TypeDateCommand` and
    /// `TypeEnvironmentCommand` — each stores one verbatim string.
    PlainText(PlainTextDialogFields),
    // ---- batch 3 (screen/IF dialogs) ----
    IfPixelColor(IfPixelColorDialogFields),
    IfPixelFound(IfPixelFoundDialogFields),
    IfImage(IfImageDialogFields),
    /// `FindPixelCommand` editable fields (EditFindPixelForm). Same shape
    /// as `IfPixelFoundDialogFields` but a distinct variant: the FIND
    /// PIXEL dialog edits the command itself, not an IF condition.
    FindPixel(FindPixelDialogFields),
    /// `FindImageCommand` editable fields (EditFindImageForm). Unlike
    /// `IfImageDialogFields` there is no `position_mouse_to_img` /
    /// `not_found`: FIND IMAGE always moves the cursor to a match and has
    /// no not-found branch; it has `foreground_window_only` instead.
    FindImage(FindImageDialogFields),
    // ---- batch 4 (IF/repeat/flow/misc dialogs) ----
    Comment(CommentDialogFields),
    RunCSharp(RunCSharpDialogFields),
    Goto(GotoDialogFields),
    IfClip(IfClipDialogFields),
    IfCurIter(IfCurIterDialogFields),
    IfMessage(IfMessageDialogFields),
    Label(LabelDialogFields),
    MessageBox(MessageBoxDialogFields),
    PlayMacro(PlayMacroDialogFields),
    Ras(RasDialogFields),
    Repeat(RepeatDialogFields),
    Shutdown(ShutdownDialogFields),
    Url(UrlDialogFields),
}

// ---------- edit-dialog field payloads (batch 2) ----------
//
// Same purpose as the batch-1 payloads above: plain-data snapshots so the
// UI dialogs never downcast `SharedCommand`. Trimming/validation stays in
// the UI layer (it mirrors each `SaveCommand`); these structs carry
// the final values to store.

/// `FileOpenCommand` editable fields (EditFileOpenForm).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileOpenDialogFields {
    pub filename: String,
    pub arguments: String,
    pub run_as_administrator: bool,
}

/// `CopyFileCommand` editable fields (EditCopyFileForm).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyFileDialogFields {
    pub from_filename: String,
    pub to_filename: String,
}

/// Single-path file commands (EditDelFileForm, EditIfFileExistsForm).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilePathDialogFields {
    pub filename: String,
}

/// Caption + regex flag shared by the four window-title dialogs
/// (EditCloseWindowForm, EditSwitchToWindowForm, EditIfWindowExistsForm,
/// EditIfWndInFocusForm).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowCaptionDialogFields {
    pub window_caption: String,
    pub treat_as_regex: bool,
}

/// `MoveWindowCommand` editable fields (EditMoveWndForm). `state` is the
/// stored (swapped) value — see `MoveWindowCommand::state_code`; `rect`
/// is stored as edges like the command itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MoveWindowDialogFields {
    pub window_caption: String,
    pub treat_as_regex: bool,
    /// Stored `MoveWindowCommand.state`: 0 normal, 1 minimized,
    /// 2 maximized (the specified `State`, NOT the file `StateCode`).
    pub state: i32,
    /// `Rect.FromSize(numX, numY, numWidth, numHeight)` — edges.
    pub rect: Rect,
}

/// `IfProcessExistsCommand` editable fields (EditIfProcessForm).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessNameDialogFields {
    pub process_name: String,
    pub treat_as_regex: bool,
}

/// `SetClipboardCommand` editable fields (EditSetClipForm).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetClipboardDialogFields {
    /// Already trimmed by the dialog, like the specified `SaveCommand`.
    pub text: String,
    pub prompt_for_value: bool,
    /// Already trimmed by the dialog.
    pub prompt_text: String,
}

/// `IncrementClipboardCommand` editable fields (EditIncrClipForm).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IncrementClipboardDialogFields {
    pub value: i32,
}

/// Single-string text commands (EditTypeTextForm, EditTypeDateForm,
/// EditTypeEnvirForm). `text` is the already-normalized value (the specified
/// trims TYPE DATE's format but stores the others verbatim).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlainTextDialogFields {
    pub text: String,
}

// ---------- edit-dialog field payloads (batch 3) ----------
//
// Same purpose as the batch-1/2 payloads: plain-data snapshots so the
// UI dialogs never downcast `SharedCommand`. These three exist for the
// IF dialogs' `btnTest` path — the specified `BaseEditIfForm.btnTest_Click`
// runs `SaveCommand()` which mutates the LIVE command before
// `EvaluateCondition()`, so the test needs a write side on the stored
// command (the OK path still builds a replacement command).

/// `IfPixelColorCommand` editable fields (EditIfPixelForm).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IfPixelColorDialogFields {
    /// `R`-prefixed coords on disk; `EvaluateCondition` ignores it.
    pub relative_coordinates: bool,
    pub x: i32,
    pub y: i32,
    /// 0xRRGGBB.
    pub color: u32,
    pub not_equals: bool,
}

/// `IfPixelFoundCommand` editable fields (EditIfPixelFoundForm).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IfPixelFoundDialogFields {
    /// 0xRRGGBB.
    pub color: u32,
    pub foreground_window_only: bool,
    pub search_in_rect: bool,
    /// File order on disk is top : left : bottom : right.
    pub rectangle_to_search_in: Rect,
}

/// `IfImageCommand` editable fields (EditIfImageForm). `image_bytes` is
/// the decoded BMP payload (`None` mirrors the specified `ImageBytes == null`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IfImageDialogFields {
    pub image_bytes: Option<Vec<u8>>,
    pub position_mouse_to_img: bool,
    pub similarity: i32,
    pub not_found: bool,
    /// Absolute screen rect; `None` = whole screen.
    pub search_region: Option<Rect>,
}

/// `FindPixelCommand` editable fields (EditFindPixelForm). Field-for-field
/// the command's stored state; mirrors `IfPixelFoundDialogFields`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FindPixelDialogFields {
    /// 0xRRGGBB.
    pub color: u32,
    pub foreground_window_only: bool,
    pub search_in_rect: bool,
    /// File order on disk is top : left : bottom : right.
    pub rectangle_to_search_in: Rect,
}

/// `FindImageCommand` editable fields (EditFindImageForm).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FindImageDialogFields {
    pub image_bytes: Option<Vec<u8>>,
    pub foreground_window_only: bool,
    pub similarity: i32,
    /// `L;T;W;H` region; `None` = whole screen.
    pub search_region: Option<Rect>,
}

// ---------- edit-dialog field payloads (batch 4) ----------
//
// Same purpose as the batch-1/2 payloads: plain-data snapshots so the UI
// dialogs never downcast `SharedCommand`. Trimming/validation stays in the
// UI layer (it mirrors each `SaveCommand`); these structs carry the
// final values to store.

/// `CommentCommand` editable fields (EditCommentForm).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommentDialogFields {
    pub text: String,
}

/// `RunCSharpCommand` editable fields (EditCSharpForm).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunCSharpDialogFields {
    pub csharp_code: String,
}

/// `GotoCommand` editable fields (EditGotoForm).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GotoDialogFields {
    pub label_name: String,
}

/// `IfClipboardCommand` editable fields (EditIfClipForm). `contains` is
/// kept for parser fidelity alongside `compare_type` — the dialog derives
/// both from the four-way comparison radio like the specified `SaveCommand`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IfClipDialogFields {
    pub compared_text: String,
    pub not_equals: bool,
    pub contains: bool,
    pub compare_type: ClipboardCompareType,
}

/// `IfCurIterCommand` editable fields (EditIfCurIterForm).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IfCurIterDialogFields {
    pub iteration_number: i64,
    pub mod_flag: bool,
}

/// `IfMessageCommand` editable fields (EditIfMessageForm).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IfMessageDialogFields {
    pub message_text: String,
}

/// `LabelCommand` editable fields (EditLabelForm).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LabelDialogFields {
    pub label_name: String,
}

/// `MessageBoxCommand` editable fields (EditMessageBoxForm).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageBoxDialogFields {
    pub message_text: String,
}

/// `PlayMacroCommand` editable fields (EditPlayMacroForm).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayMacroDialogFields {
    pub filename: String,
}

/// `RasCommand` editable fields (EditRasForm).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RasDialogFields {
    pub connection_name: String,
}

/// `RepeatCommand` editable fields (EditRepeatForm) — all six serialized
/// values so the four-mode radio state round-trips exactly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepeatDialogFields {
    pub repeat_count: i64,
    pub prompt_number_repeats: bool,
    pub clipboard_number_repeats: bool,
    /// Written raw into `to_line` (the specified does not escape it).
    pub prompt_text: String,
    pub random_number_repeats: bool,
    pub random_repeats_upper_limit: i64,
}

/// `ShutdownCommand` editable fields (EditShutdownForm) — the raw
/// `ShutdownType` discriminant (1=ShutDown 2=Reboot 3=LogOff 4=Lock).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShutdownDialogFields {
    pub shut_type: i32,
}

/// `UrlCommand` editable fields (EditURLForm).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UrlDialogFields {
    pub url: String,
}

/// Port of `Hotkey.ToString()`/`GetStringRepresentation`: `"(none)"` when
/// the hotkey is empty (keyCode == 0), else `keys_representation` — the
/// `Enum.GetName(Keys)` table, NOT `key_name_by_vk` (`GetKeyByCode`).
/// Specified quirk kept verbatim: vk 48-57 (D0-D9) gets `Substring(1)`
/// applied to the key name (so `D0` -> `"0"`). IL-verified bound — the
/// reference signed compare is an ILSpy artifact; keys below 48 keep
/// their full name (`Menu` -> `"Menu"`, not `"enu"`).
pub fn hotkey_string(vk: i32, mods: HotkeyModifiers) -> String {
    if vk == 0 {
        return "(none)".to_string();
    }
    keys_representation(vk, mods)
}

/// One char of .NET `RegexOptions.IgnoreCase` / `OrdinalIgnoreCase`
/// simple case folding (Unicode CaseFolding.txt, status C/S only): the
/// 1:1 simple lowercase mapping where one exists, else the char itself
/// — plus the fold-only mappings where simple folding differs from
/// simple lowercasing: U+0131 DOTLESS I -> 'i', U+017F LONG S -> 's',
/// U+00B5 MICRO SIGN -> U+03BC GREEK MU, and the variant lowercase
/// letters (final sigma, Greek symbol forms, Cyrillic small variants,
/// and friends) that fold to their regular forms while lowercasing
/// leaves them untouched. Without those, a Greek title ending in
/// final sigma matched its uppercase spelling with TreatAsRegex on
/// (the regex engines fold it) but not in the wildcard arm. The
/// Cherokee small letters are deliberately absent: their fold target
/// is the capital, which lowercases back to the small form, so the
/// pair already agrees through the lowercase mapping. Notably
/// U+0130 (İ) has
/// NO simple fold — Rust `to_lowercase` expands it to 'i' + U+0307
/// (full folding), which both changes the UTF-16 length (`?` could no
/// longer span it) and disagrees with .NET's per-unit simple fold, so
/// it stays itself here. Kelvin sign (U+212A -> 'k') and capital
/// sharp-s (U+1E9E -> 'ß') already come out of the single-char
/// lowercase guard.
pub fn simple_fold_char(c: char) -> char {
    match c {
        '\u{0131}' => 'i',
        '\u{017F}' => 's',
        '\u{00B5}' => '\u{03BC}',
        // Variant lowercase letters: CaseFolding status C/S maps
        // each to its regular form; simple lowercasing is identity.
        '\u{0345}' | '\u{1FBE}' => '\u{03B9}',
        '\u{03C2}' => '\u{03C3}',
        '\u{03D0}' => '\u{03B2}',
        '\u{03D1}' => '\u{03B8}',
        '\u{03D5}' => '\u{03C6}',
        '\u{03D6}' => '\u{03C0}',
        '\u{03F0}' => '\u{03BA}',
        '\u{03F1}' => '\u{03C1}',
        '\u{03F5}' => '\u{03B5}',
        '\u{1C80}' => '\u{0432}',
        '\u{1C81}' => '\u{0434}',
        '\u{1C82}' => '\u{043E}',
        '\u{1C83}' => '\u{0441}',
        '\u{1C84}' | '\u{1C85}' => '\u{0442}',
        '\u{1C86}' => '\u{044A}',
        '\u{1C87}' => '\u{0463}',
        '\u{1C88}' => '\u{A64B}',
        '\u{1E9B}' => '\u{1E61}',
        '\u{1FD3}' => '\u{0390}',
        '\u{1FE3}' => '\u{03B0}',
        '\u{FB05}' => '\u{FB06}',
        _ => {
            let mut it = c.to_lowercase();
            match (it.next(), it.next()) {
                (Some(l), None) => l,
                _ => c,
            }
        }
    }
}

/// Whole-string simple case folding — the `OrdinalIgnoreCase` /
/// `IgnoreCase` comparison basis shared by [`like()`] and the
/// process/window title exact-match passes. 1:1 per char, so UTF-16
/// lengths (and therefore `?`/`*` unit semantics) are preserved.
pub fn fold_case_simple(s: &str) -> String {
    s.chars().map(simple_fold_char).collect()
}

/// Port of `Ext.Like` — unanchored, case-insensitive wildcard match where
/// `*` matches any run and `?` any single char; everything else literal.
/// The C# trims NEITHER side (`Regex.IsMatch(input, pattern, IgnoreCase)`).
/// .NET regex runs on UTF-16 code units: `?` (`.{1}`) consumes exactly ONE
/// unit — an astral char is two, so `a?b` does NOT match "a😀b" — and `.`
/// never matches `\n`. Matching is therefore done over `encode_utf16`
/// units, not `char`s. Case-insensitivity is .NET simple case folding
/// ([`simple_fold_char`]), NOT Rust full `to_lowercase`: 'İ' stays one
/// unit and 'ſ' folds to 's', matching `RegexOptions.IgnoreCase`.
pub fn like(text: &str, pattern: &str) -> bool {
    let text: Vec<u16> = fold_case_simple(text).encode_utf16().collect();
    let pattern: Vec<u16> = fold_case_simple(pattern).encode_utf16().collect();
    // Unanchored IsMatch == the pattern matches some substring of
    // text, i.e. some prefix of text[i..] for some start i. That
    // is simulated as one NFA pass over the text instead of
    // retrying a glob scan at every start position: the retry
    // form rescans the whole tail per start, so a long title
    // checked against a tiny no-match star pattern (`*b` over
    // 50k units) took seconds of quadratic rescanning in what
    // is a polling predicate (WAIT FOR WINDOW / IF WINDOW ...).
    // States are pattern positions 0..=len; state 0 is
    // re-injected at every text position (a fresh start), `*`
    // has an epsilon edge to the next state plus a self-loop on
    // non-newline units, `?` consumes one non-newline unit, and
    // every other unit (a literal newline included) matches
    // only itself — `*` is tested before literal equality, so a
    // literal `*` in the text can't consume the pattern's
    // wildcard (the specified `*` always becomes `.*`). Reaching
    // the final state at any point is a match: trailing text is
    // allowed. Work per text unit is bounded by the number of
    // live states, never by the remaining text length.
    const STAR: u16 = '*' as u16;
    const QUESTION: u16 = '?' as u16;
    const NEWLINE: u16 = '\n' as u16;
    // Activate `state` and everything reachable from it through
    // `*` epsilon edges, recording each newly live state once.
    fn activate(pattern: &[u16], live: &mut [bool], states: &mut Vec<usize>, mut state: usize) {
        while !live[state] {
            live[state] = true;
            states.push(state);
            if state < pattern.len() && pattern[state] == STAR {
                state += 1;
            } else {
                break;
            }
        }
    }
    let mut live = vec![false; pattern.len() + 1];
    let mut states: Vec<usize> = Vec::new();
    let mut next_live = vec![false; pattern.len() + 1];
    let mut next_states: Vec<usize> = Vec::new();
    activate(&pattern, &mut live, &mut states, 0);
    if live[pattern.len()] {
        return true;
    }
    for &unit in &text {
        // A match may also start at the next position.
        activate(&pattern, &mut next_live, &mut next_states, 0);
        for &state in &states {
            if state == pattern.len() {
                continue;
            }
            match pattern[state] {
                STAR if unit != NEWLINE => {
                    activate(&pattern, &mut next_live, &mut next_states, state);
                }
                QUESTION if unit != NEWLINE => {
                    activate(&pattern, &mut next_live, &mut next_states, state + 1);
                }
                want if want == unit => {
                    activate(&pattern, &mut next_live, &mut next_states, state + 1);
                }
                _ => {}
            }
        }
        if next_live[pattern.len()] {
            return true;
        }
        // Recycle the old live set as the next step's empty set:
        // clear exactly the states that were live in it.
        for &state in &states {
            live[state] = false;
        }
        states.clear();
        std::mem::swap(&mut live, &mut next_live);
        std::mem::swap(&mut states, &mut next_states);
    }
    false
}

/// Compiled regex arm of `WinApi.WindowExists` (IF WINDOW EXISTS /
/// WAIT FOR WINDOW): `new Regex(caption, IgnoreCase)` evaluated with
/// whichever engine the pattern needs — plain patterns on the `regex`
/// crate, lookaround/backreference/atomic/conditional patterns on the
/// backtracking engine, balancing-group patterns on the dedicated
/// evaluator — exactly like IF WINDOW IN FOCUS, IF PROCESS EXISTS and
/// the CLOSE/SWITCH/MOVE title matcher. (This path used to compile
/// with the `regex` crate only, so a valid lookahead pattern silently
/// reported "window does not exist" here while the same pattern
/// matched everywhere else.)
pub struct WindowExistsRegex {
    /// The user's original pattern, for the step-limit warning.
    pattern: String,
    kind: WindowExistsRegexKind,
}

enum WindowExistsRegexKind {
    Ready(regex::Regex),
    Fancy(fancy_regex::Regex),
    Balancing(crate::balancing_regex::BalancingRegex),
}

impl WindowExistsRegex {
    /// Match one title; a backtracking pattern that exhausts its
    /// step budget warns once per pattern through `warn` (GUI
    /// queue on playback, deduplicated stderr on `None`) and
    /// reports no match.
    pub fn is_match_warned(
        &self,
        item: &str,
        warn: crate::dotnet_regex::RegexWarningSink<'_>,
    ) -> bool {
        match &self.kind {
            WindowExistsRegexKind::Ready(re) => re.is_match(item),
            WindowExistsRegexKind::Fancy(re) => {
                crate::dotnet_regex::fancy_is_match_warned(re, item, &self.pattern, warn)
            }
            WindowExistsRegexKind::Balancing(re) => re.is_match_warned(item, warn),
        }
    }

    pub fn is_match(&self, item: &str) -> bool {
        self.is_match_warned(item, None)
    }
}

/// Compile the `WindowExists` regex arm. `None` when the pattern is
/// invalid in .NET too or uses .NET-only syntax no engine here can
/// evaluate — the specified `catch { match = false }`, so callers
/// report "does not exist" instead of erroring.
pub fn build_window_exists_regex(pattern: &str) -> Option<WindowExistsRegex> {
    let kind = match crate::dotnet_regex::compile_user_regex(pattern, true) {
        crate::dotnet_regex::UserRegex::Ready(re) => WindowExistsRegexKind::Ready(re),
        crate::dotnet_regex::UserRegex::Fancy(re) => WindowExistsRegexKind::Fancy(re),
        crate::dotnet_regex::UserRegex::Balancing(re) => WindowExistsRegexKind::Balancing(re),
        crate::dotnet_regex::UserRegex::UnsupportedDotNet(_)
        | crate::dotnet_regex::UserRegex::Invalid(_) => return None,
    };
    Some(WindowExistsRegex {
        pattern: pattern.to_string(),
        kind,
    })
}

/// Whether a window caption names nothing: empty, or only
/// whitespace, collation-ignorable chars (soft hyphen,
/// zero-width space — paste artefacts `trim` does not remove),
/// other invisible/blank-placeholder chars (the braille blank,
/// Hangul fillers, unassigned format chars) and control chars.
/// Such a caption renders as an empty field in the edit dialog
/// and no real window title is named by it, so every window
/// command treats it as blank: CLOSE/SWITCH/MOVE and WAIT FOR
/// WINDOW error at playback, the IF window commands match
/// nothing, and every edit dialog rejects it at save time.
/// Shared by playback, the backend title matchers and the
/// dialogs so a caption a dialog accepts never errors — or
/// silently does nothing — at playback. Explicit match-any
/// spellings (`*`, `.*`) are not blank and keep working, and a
/// lone NUL stays on its dedicated error path
/// ([`caption_nul_can_never_match`]) rather than this one.
pub fn window_caption_is_blank(caption: &str) -> bool {
    caption.chars().all(|c| {
        c.is_whitespace()
            || is_collation_ignorable(c)
            || crate::display_text::is_invisible_or_contextual_blank(c)
            || (c.is_control() && c != '\0')
    })
}

/// Whether a caption / process name carrying a literal NUL can
/// never match a real window title or process name, so the edit
/// dialogs refuse it and WAIT/CLOSE/SWITCH/MOVE playback fails
/// clearly instead of hanging or silently doing nothing (see
/// [`window_caption_is_blank`] for the shared-gate rationale).
/// No title or process name contains a NUL, so a literal caption
/// with one can never match. A regex can: when some spelling of
/// the pattern matches without consuming the NUL — a NUL-free
/// alternation branch (`Notepad|<NUL>x`, `(?:<NUL>|Note)pad`),
/// an optional NUL (`foo<NUL>?`, `(<NUL>bar)*foo`), a classed
/// NUL with another member (`[<NUL>N]otepad`, `[^<NUL>]x`) —
/// it matches a real title exactly like the escape spelling
/// `Notepad|\x00x` the dialogs have always accepted, so it is
/// not refused.
///
/// Acceptance beyond the top-level-branch scan is by exhibited
/// witness: a small parser proposes NUL-free strings the
/// pattern might match (choosing the clean alternation branch,
/// skipping optional atoms, picking a non-NUL class member),
/// and a candidate counts only when the playback regex engine
/// itself matches it. A parser misunderstanding therefore
/// refuses, never wrongly accepts. Constructs the parser
/// cannot propose a witness for — backreferences, most
/// `\p{…}` categories, very large repetitions, deep nesting —
/// stay refused rather than risk accepting a pattern whose
/// NUL is mandatory (an invisible paste artefact a WAIT with
/// timeout 0 would hang on); the escape spelling remains
/// available for those.
pub fn caption_nul_can_never_match(caption: &str, treat_as_regex: bool) -> bool {
    if !caption.contains('\0') {
        return false;
    }
    if !treat_as_regex {
        return true;
    }
    // Split into top-level alternation branches; a NUL-free
    // branch can match a real title through that branch.
    let mut depth: i32 = 0;
    let mut in_class = false;
    // `]` right after `[` or `[^` is a literal, not the close.
    let mut class_first = false;
    let mut branch_has_nul = false;
    let mut chars = caption.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\0' => branch_has_nul = true,
            '\\' => {
                // The escaped char is never syntax; a literal NUL
                // behind the backslash still counts as carried.
                if chars.next() == Some('\0') {
                    branch_has_nul = true;
                }
                class_first = false;
            }
            '[' if !in_class => {
                in_class = true;
                class_first = true;
            }
            ']' if in_class && !class_first => in_class = false,
            '(' if !in_class => depth += 1,
            ')' if !in_class => depth -= 1,
            '|' if !in_class && depth == 0 => {
                if !branch_has_nul {
                    return false;
                }
                branch_has_nul = false;
            }
            _ => {}
        }
        if in_class && c != '[' && !(c == '^' && class_first) {
            class_first = false;
        }
    }
    if !branch_has_nul {
        return false;
    }
    // Every top-level branch carries the NUL, but a grouped,
    // optional or classed spelling may still match without it.
    !regex_matches_nul_free_witness(caption)
}

/// Candidate witness strings a pattern might match, capped so a
/// stored pattern cannot make the gate do unbounded work.
type Witnesses = Vec<String>;
/// `Ok(None)` = consumed, but no witness can be proposed for
/// this construct; `Err(())` = the pattern could not even be
/// scanned (unbalanced group/class, trailing escape), so no
/// witness for the whole pattern is trustworthy.
type WitnessResult = Result<Option<Witnesses>, ()>;

const MAX_WITNESSES: usize = 16;
const MAX_WITNESS_LEN: usize = 2048;
const MAX_WITNESS_DEPTH: usize = 64;
const MAX_WITNESS_PATTERN_CHARS: usize = 8192;

/// Whether `pattern` provably matches some NUL-free string:
/// propose witnesses, then let the playback engine judge.
fn regex_matches_nul_free_witness(pattern: &str) -> bool {
    if pattern.chars().count() > MAX_WITNESS_PATTERN_CHARS {
        return false;
    }
    let mut parser = WitnessParser {
        chars: pattern.chars().collect(),
        pos: 0,
        depth: 0,
    };
    let Ok(Some(candidates)) = parser.parse_alt(false) else {
        return false;
    };
    if parser.pos != parser.chars.len() {
        return false;
    }
    let Some(regex) = build_window_exists_regex(pattern) else {
        return false;
    };
    candidates
        .iter()
        .any(|candidate| !candidate.contains('\0') && regex.is_match(candidate))
}

fn cap_witnesses(mut witnesses: Witnesses) -> Witnesses {
    witnesses.retain(|w| w.len() <= MAX_WITNESS_LEN);
    witnesses.sort();
    witnesses.dedup();
    witnesses.truncate(MAX_WITNESSES);
    witnesses
}

struct WitnessParser {
    chars: Vec<char>,
    pos: usize,
    depth: usize,
}

impl WitnessParser {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn peek_at(&self, offset: usize) -> Option<char> {
        self.chars.get(self.pos + offset).copied()
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += 1;
        Some(c)
    }

    fn eat(&mut self, expected: char) -> bool {
        if self.peek() == Some(expected) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    /// Alternation: a witness for any branch is a witness for
    /// the whole. Every branch is still scanned so the closing
    /// paren (or end of pattern) is found reliably.
    fn parse_alt(&mut self, in_group: bool) -> WitnessResult {
        let mut witnesses = Vec::new();
        loop {
            if let Some(branch) = self.parse_concat(in_group)? {
                witnesses.extend(branch);
            }
            if !self.eat('|') {
                break;
            }
        }
        let witnesses = cap_witnesses(witnesses);
        Ok((!witnesses.is_empty()).then_some(witnesses))
    }

    fn parse_concat(&mut self, in_group: bool) -> WitnessResult {
        let mut witnesses: Option<Witnesses> = Some(vec![String::new()]);
        loop {
            match self.peek() {
                None | Some('|') => break,
                Some(')') if in_group => break,
                _ => {}
            }
            let atom = self.parse_atom()?;
            let atom = self.apply_quantifier(atom)?;
            witnesses = match (witnesses, atom) {
                (Some(prefixes), Some(suffixes)) => {
                    let mut combined = Vec::new();
                    for prefix in &prefixes {
                        for suffix in &suffixes {
                            if prefix.len() + suffix.len() <= MAX_WITNESS_LEN {
                                combined.push(format!("{prefix}{suffix}"));
                            }
                        }
                    }
                    let combined = cap_witnesses(combined);
                    (!combined.is_empty()).then_some(combined)
                }
                _ => None,
            };
        }
        Ok(witnesses)
    }

    /// A quantifier after an atom. An optional atom needs no
    /// witness of its own (the empty choice), which is what
    /// lets `foo<NUL>?` and `(<NUL>bar)*foo` through; the
    /// one-repetition choice is kept too for context that
    /// needs it (a preceding lookahead, say).
    fn apply_quantifier(&mut self, atom: Option<Witnesses>) -> WitnessResult {
        let (min, max) = match self.peek() {
            Some('?') => {
                self.pos += 1;
                (0, Some(1))
            }
            Some('*') => {
                self.pos += 1;
                (0, None)
            }
            Some('+') => {
                self.pos += 1;
                (1, None)
            }
            Some('{') => match self.scan_brace_quantifier() {
                Some(bounds) => bounds,
                None => return Ok(atom),
            },
            _ => return Ok(atom),
        };
        // Lazy marker; a further quantifier char is left for
        // `parse_atom`, which refuses it as unscannable here.
        self.eat('?');
        if min > 100_000 || min > max.unwrap_or(u32::MAX) {
            return Ok(None);
        }
        let mut witnesses = Vec::new();
        if min == 0 {
            witnesses.push(String::new());
        }
        if let Some(atom) = atom {
            let reps = if min == 0 {
                vec![1, 2]
            } else if max == Some(min) {
                vec![min]
            } else {
                vec![min, min + 1]
            };
            for candidate in &atom {
                for &count in &reps {
                    if candidate.len() * count as usize <= MAX_WITNESS_LEN {
                        witnesses.push(candidate.repeat(count as usize));
                    }
                }
            }
        }
        let witnesses = cap_witnesses(witnesses);
        Ok((!witnesses.is_empty()).then_some(witnesses))
    }

    /// `{n}`, `{n,}`, `{n,m}` at the cursor; `None` (consuming
    /// nothing) when the brace is a literal, as in `a{`.
    fn scan_brace_quantifier(&mut self) -> Option<(u32, Option<u32>)> {
        let mut i = self.pos + 1;
        let mut min = String::new();
        while let Some(c) = self.chars.get(i).copied() {
            if c.is_ascii_digit() {
                min.push(c);
                i += 1;
            } else {
                break;
            }
        }
        if min.is_empty() {
            return None;
        }
        let (max, end) = match self.chars.get(i).copied() {
            Some('}') => (Some(min.clone()), i + 1),
            Some(',') => {
                i += 1;
                let mut max = String::new();
                while let Some(c) = self.chars.get(i).copied() {
                    if c.is_ascii_digit() {
                        max.push(c);
                        i += 1;
                    } else {
                        break;
                    }
                }
                if self.chars.get(i).copied() != Some('}') {
                    return None;
                }
                ((if max.is_empty() { None } else { Some(max) }), i + 1)
            }
            _ => return None,
        };
        self.pos = end;
        // Absurd counts parse as a huge bound and then simply
        // propose no witness within the length cap.
        let parse = |s: &str| s.parse::<u32>().unwrap_or(u32::MAX);
        Some((parse(&min), max.as_deref().map(parse)))
    }

    fn parse_atom(&mut self) -> WitnessResult {
        match self.bump() {
            None => Err(()),
            Some('\0') => Ok(None),
            Some('.') => Ok(Some(vec!["a".to_string()])),
            Some('^' | '$') => Ok(Some(vec![String::new()])),
            Some('(') => self.parse_group(),
            Some('[') => {
                let info = self.parse_class()?;
                Ok(class_witnesses(&info))
            }
            Some('\\') => self.parse_escape(),
            Some(')' | '*' | '+' | '?') => Err(()),
            Some(c) => Ok(Some(vec![c.to_string()])),
        }
    }

    /// Group forms. Lookarounds and flag directives propose
    /// the empty witness and let engine verification judge
    /// the context; capturing, non-capturing, atomic, named
    /// and conditional groups propose their inner witnesses.
    fn parse_group(&mut self) -> WitnessResult {
        if self.depth >= MAX_WITNESS_DEPTH {
            return Err(());
        }
        if self.peek() != Some('?') {
            return self.parse_group_body();
        }
        self.pos += 1; // '?'
        match self.peek() {
            Some(':') | Some('>') => {
                self.pos += 1;
                self.parse_group_body()
            }
            Some('=' | '!') => {
                self.pos += 1;
                self.parse_group_body()?;
                Ok(Some(vec![String::new()]))
            }
            Some('<') if matches!(self.peek_at(1), Some('=' | '!')) => {
                self.pos += 2;
                self.parse_group_body()?;
                Ok(Some(vec![String::new()]))
            }
            Some('<') | Some('\'') => {
                let close = if self.peek() == Some('<') { '>' } else { '\'' };
                self.pos += 1;
                let name_start = self.pos;
                while let Some(c) = self.peek() {
                    if c == close {
                        break;
                    }
                    self.pos += 1;
                }
                if !self.eat(close) {
                    return Err(());
                }
                let name: String = self.chars[name_start..self.pos - 1].iter().collect();
                let body = self.parse_group_body()?;
                // A balancing pop `(?<-name>…)` matches text
                // captured earlier; no witness can be proposed.
                if name.starts_with('-') {
                    Ok(None)
                } else {
                    Ok(body)
                }
            }
            Some('#') => {
                // Comment group: scan to its closing paren.
                while let Some(c) = self.bump() {
                    if c == ')' {
                        return Ok(Some(vec![String::new()]));
                    }
                }
                Err(())
            }
            Some('(') => {
                // Conditional: consume the condition, then the
                // yes/no branches propose the witnesses.
                self.pos += 1;
                if self.peek() == Some('?') {
                    // Lookaround condition, scanned as a group.
                    self.pos -= 1;
                    self.parse_atom()?;
                } else {
                    while let Some(c) = self.bump() {
                        if c == ')' {
                            break;
                        }
                    }
                }
                self.parse_group_body()
            }
            Some('P') if self.peek_at(1) == Some('<') => {
                self.pos += 1;
                self.parse_group_named_angle()
            }
            _ => {
                // Flag directive `(?i)` or scoped flags
                // `(?i:…)`. Anything else after `(?` is not
                // scanned further.
                let flags_start = self.pos;
                while matches!(self.peek(), Some('i' | 'm' | 's' | 'x' | 'n' | '-')) {
                    self.pos += 1;
                }
                if self.pos == flags_start {
                    return Err(());
                }
                if self.eat(')') {
                    Ok(Some(vec![String::new()]))
                } else if self.eat(':') {
                    self.parse_group_body()
                } else {
                    Err(())
                }
            }
        }
    }

    fn parse_group_named_angle(&mut self) -> WitnessResult {
        // Cursor is on '<' of a `(?P<name>…)` spelling.
        self.pos += 1;
        while let Some(c) = self.bump() {
            if c == '>' {
                return self.parse_group_body();
            }
        }
        Err(())
    }

    fn parse_group_body(&mut self) -> WitnessResult {
        self.depth += 1;
        let body = self.parse_alt(true);
        self.depth -= 1;
        let body = body?;
        if self.eat(')') {
            Ok(body)
        } else {
            Err(())
        }
    }

    /// Escape outside a class. An unrecognized escape matches
    /// the character itself; backreferences and digit escapes
    /// (backreference/octal ambiguity) propose no witness.
    fn parse_escape(&mut self) -> WitnessResult {
        let Some(c) = self.bump() else {
            return Err(());
        };
        let one = |s: &str| Ok(Some(vec![s.to_string()]));
        match c {
            'd' => one("1"),
            'D' | 'w' | 'S' => one("a"),
            'W' => one("-"),
            's' => one(" "),
            'b' | 'B' | 'A' | 'z' | 'Z' | 'G' => one(""),
            'n' => one("\n"),
            'r' => one("\r"),
            't' => one("\t"),
            'f' => one("\u{c}"),
            'v' => one("\u{b}"),
            'a' => one("\u{7}"),
            'e' => one("\u{1b}"),
            'x' => Ok(self
                .hex_char(2)?
                .filter(|&ch| ch != '\0')
                .map(|ch| vec![ch.to_string()])),
            'u' => Ok(self
                .unicode_char()?
                .filter(|&ch| ch != '\0')
                .map(|ch| vec![ch.to_string()])),
            'c' => {
                let Some(control) = self.bump() else {
                    return Err(());
                };
                let value = (control as u32) ^ 0x40;
                Ok(char::from_u32(value)
                    .filter(|&ch| ch != '\0')
                    .map(|ch| vec![ch.to_string()]))
            }
            'p' | 'P' => {
                let name = self.category_name()?;
                Ok(category_witnesses(c == 'P', &name))
            }
            'k' => {
                let close = match self.bump() {
                    Some('<') => '>',
                    Some('\'') => '\'',
                    _ => return Err(()),
                };
                while let Some(ch) = self.bump() {
                    if ch == close {
                        return Ok(None);
                    }
                }
                Err(())
            }
            '0'..='9' => {
                while matches!(self.peek(), Some('0'..='9')) {
                    self.pos += 1;
                }
                Ok(None)
            }
            '\0' => Ok(None),
            other => Ok(Some(vec![other.to_string()])),
        }
    }

    fn hex_char(&mut self, digits: usize) -> Result<Option<char>, ()> {
        let mut value: u32 = 0;
        for _ in 0..digits {
            let Some(c) = self.bump() else {
                return Err(());
            };
            let Some(digit) = c.to_digit(16) else {
                return Err(());
            };
            value = value * 16 + digit;
        }
        Ok(char::from_u32(value))
    }

    fn unicode_char(&mut self) -> Result<Option<char>, ()> {
        let Some(first) = self.hex_char(4)? else {
            // A surrogate half on its own proposes nothing.
            return Ok(None);
        };
        Ok(Some(first))
    }

    fn category_name(&mut self) -> Result<String, ()> {
        if !self.eat('{') {
            return Err(());
        }
        let start = self.pos;
        while let Some(c) = self.peek() {
            if c == '}' {
                let name: String = self.chars[start..self.pos].iter().collect();
                self.pos += 1;
                return Ok(name);
            }
            self.pos += 1;
        }
        Err(())
    }

    /// Character class, including ranges and one subtraction
    /// tail (`[a-z-[b]]`). Members are recorded as codepoint
    /// intervals plus sample chars for the class escapes, so
    /// a non-NUL member can be picked without enumerating.
    fn parse_class(&mut self) -> Result<ClassInfo, ()> {
        if self.depth >= MAX_WITNESS_DEPTH {
            return Err(());
        }
        self.depth += 1;
        let info = self.parse_class_body();
        self.depth -= 1;
        info
    }

    fn parse_class_body(&mut self) -> Result<ClassInfo, ()> {
        let mut info = ClassInfo {
            negated: self.eat('^'),
            ..ClassInfo::default()
        };
        // `]` right after `[` or `[^` is a literal member.
        let mut first = true;
        loop {
            match self.peek() {
                None => return Err(()),
                Some(']') if !first => {
                    self.pos += 1;
                    return Ok(info);
                }
                Some('-') if !first && self.peek_at(1) == Some('[') => {
                    // Subtraction tail.
                    self.pos += 2;
                    let subtracted = self.parse_class()?;
                    if subtracted.negated
                        || !subtracted.predicates.is_empty()
                        || !subtracted.samples.is_empty()
                        || subtracted.unknown
                    {
                        info.unknown = true;
                    }
                    info.subtracted.extend(subtracted.intervals);
                    info.subtracted.extend(subtracted.subtracted);
                }
                _ => {
                    let element = self.parse_class_element()?;
                    // Range `lo-hi`, unless the `-` starts a
                    // subtraction or is a trailing literal.
                    if let Some(lo) = element.codepoint {
                        if self.peek() == Some('-')
                            && !matches!(self.peek_at(1), None | Some(']') | Some('['))
                        {
                            self.pos += 1;
                            let hi = self.parse_class_element()?;
                            match hi.codepoint {
                                Some(hi) if lo <= hi => info.intervals.push((lo, hi)),
                                _ => info.unknown = true,
                            }
                            first = false;
                            continue;
                        }
                    }
                    if let Some(codepoint) = element.codepoint {
                        info.intervals.push((codepoint, codepoint));
                    }
                    info.samples.extend(element.samples);
                    if let Some(predicate) = element.predicate {
                        info.predicates.push(predicate);
                    }
                    info.unknown |= element.unknown;
                }
            }
            first = false;
        }
    }

    fn parse_class_element(&mut self) -> Result<ClassElement, ()> {
        let Some(c) = self.bump() else {
            return Err(());
        };
        if c != '\\' {
            return Ok(ClassElement::literal(c));
        }
        let Some(escape) = self.bump() else {
            return Err(());
        };
        let element = match escape {
            'd' => ClassElement::predicate(ClassPredicate::Digit, "1234567890"),
            'D' => ClassElement::predicate(ClassPredicate::NonDigit, "aA -"),
            'w' => ClassElement::predicate(ClassPredicate::Word, "aA1_"),
            'W' => ClassElement::predicate(ClassPredicate::NonWord, " -."),
            's' => ClassElement::predicate(ClassPredicate::Space, " \t"),
            'S' => ClassElement::predicate(ClassPredicate::NonSpace, "a1-"),
            // In a class `\b` is the backspace character.
            'b' => ClassElement::literal('\u{8}'),
            'n' => ClassElement::literal('\n'),
            'r' => ClassElement::literal('\r'),
            't' => ClassElement::literal('\t'),
            'f' => ClassElement::literal('\u{c}'),
            'v' => ClassElement::literal('\u{b}'),
            'a' => ClassElement::literal('\u{7}'),
            'e' => ClassElement::literal('\u{1b}'),
            'x' => match self.hex_char(2)? {
                Some(ch) => ClassElement::literal(ch),
                None => ClassElement::unknown(),
            },
            'u' => match self.unicode_char()? {
                Some(ch) => ClassElement::literal(ch),
                None => ClassElement::unknown(),
            },
            'c' => {
                let Some(control) = self.bump() else {
                    return Err(());
                };
                match char::from_u32((control as u32) ^ 0x40) {
                    Some(ch) => ClassElement::literal(ch),
                    None => ClassElement::unknown(),
                }
            }
            'p' | 'P' => {
                let name = self.category_name()?;
                match category_witnesses(escape == 'P', &name) {
                    Some(samples) => ClassElement {
                        codepoint: None,
                        samples: samples.iter().flat_map(|s| s.chars()).collect(),
                        predicate: None,
                        unknown: true,
                    },
                    None => ClassElement::unknown(),
                }
            }
            // Digit escapes in a class are never backreferences:
            // `\0`-`\7` start an octal character escape of up
            // to three digits, `\8` / `\9` are literal digits.
            '0'..='7' => {
                let mut value = escape as u32 - '0' as u32;
                for _ in 0..2 {
                    match self.peek() {
                        Some(d @ '0'..='7') => {
                            value = value * 8 + (d as u32 - '0' as u32);
                            self.pos += 1;
                        }
                        _ => break,
                    }
                }
                match char::from_u32(value) {
                    Some(ch) => ClassElement::literal(ch),
                    None => ClassElement::unknown(),
                }
            }
            '8' | '9' => ClassElement::literal(escape),
            other => ClassElement::literal(other),
        };
        Ok(element)
    }
}

#[derive(Clone, Copy)]
enum ClassPredicate {
    Digit,
    NonDigit,
    Word,
    NonWord,
    Space,
    NonSpace,
}

impl ClassPredicate {
    /// Membership for the ASCII candidates proposed here.
    fn matches(self, c: char) -> bool {
        match self {
            ClassPredicate::Digit => c.is_ascii_digit(),
            ClassPredicate::NonDigit => !c.is_ascii_digit(),
            ClassPredicate::Word => c.is_ascii_alphanumeric() || c == '_',
            ClassPredicate::NonWord => !(c.is_ascii_alphanumeric() || c == '_'),
            ClassPredicate::Space => c.is_whitespace(),
            ClassPredicate::NonSpace => !c.is_whitespace(),
        }
    }
}

#[derive(Default)]
struct ClassInfo {
    negated: bool,
    intervals: Vec<(u32, u32)>,
    subtracted: Vec<(u32, u32)>,
    samples: Vec<char>,
    predicates: Vec<ClassPredicate>,
    /// A member or subtraction the samples cannot account
    /// for; candidates are still proposed and verified.
    unknown: bool,
}

struct ClassElement {
    codepoint: Option<u32>,
    samples: Vec<char>,
    predicate: Option<ClassPredicate>,
    unknown: bool,
}

impl ClassElement {
    fn literal(c: char) -> Self {
        ClassElement {
            codepoint: Some(c as u32),
            samples: Vec::new(),
            predicate: None,
            unknown: false,
        }
    }

    fn predicate(predicate: ClassPredicate, samples: &str) -> Self {
        ClassElement {
            codepoint: None,
            samples: samples.chars().collect(),
            predicate: Some(predicate),
            unknown: false,
        }
    }

    fn unknown() -> Self {
        ClassElement {
            codepoint: None,
            samples: Vec::new(),
            predicate: None,
            unknown: true,
        }
    }
}

/// Non-NUL members of a class, as witness strings. Preferred
/// printable characters first; a class whose only members are
/// control characters proposes nothing, so `[\0-\x1f]foo`
/// stays refused like the literal NUL it effectively is.
fn class_witnesses(info: &ClassInfo) -> Option<Witnesses> {
    const PREFERRED: &str = "aA1zZ09 _-.@#eE";
    let in_intervals = |intervals: &[(u32, u32)], c: char| {
        intervals
            .iter()
            .any(|&(lo, hi)| lo <= c as u32 && c as u32 <= hi)
    };
    let mut candidates: Vec<char> = Vec::new();
    let push = |c: char, candidates: &mut Vec<char>| {
        if c != '\0' && !c.is_control() && !candidates.contains(&c) {
            candidates.push(c);
        }
    };
    if info.negated {
        for c in PREFERRED.chars() {
            if !in_intervals(&info.intervals, c)
                && !in_intervals(&info.subtracted, c)
                && !info.predicates.iter().any(|p| p.matches(c))
            {
                push(c, &mut candidates);
            }
        }
    } else {
        for &sample in &info.samples {
            if !in_intervals(&info.subtracted, sample) {
                push(sample, &mut candidates);
            }
        }
        for c in PREFERRED.chars() {
            if in_intervals(&info.intervals, c) && !in_intervals(&info.subtracted, c) {
                push(c, &mut candidates);
            }
        }
        for &(lo, hi) in &info.intervals {
            // The first printable member of the interval,
            // scanning a bounded prefix (printable members of
            // a wide interval are found via PREFERRED above).
            let mut codepoint = lo.max(1);
            while codepoint <= hi && codepoint <= lo.saturating_add(0x300) {
                if let Some(c) = char::from_u32(codepoint) {
                    if !c.is_control() && !in_intervals(&info.subtracted, c) {
                        push(c, &mut candidates);
                        break;
                    }
                }
                codepoint += 1;
            }
        }
    }
    candidates.truncate(4);
    (!candidates.is_empty()).then(|| candidates.into_iter().map(|c| c.to_string()).collect())
}

/// Sample members for the common `\p{…}` categories; named
/// blocks and the rest propose nothing. `\P{…}` proposes a
/// spread and lets verification pick.
fn category_witnesses(negated: bool, name: &str) -> Option<Witnesses> {
    if negated {
        return Some(vec![
            "a".to_string(),
            "1".to_string(),
            " ".to_string(),
            "-".to_string(),
        ]);
    }
    let sample = match name {
        "Lu" => "A",
        "Ll" | "L" | "Letter" => "a",
        "Nd" | "N" | "Number" => "1",
        "P" | "Po" | "Punctuation" => ".",
        "Zs" | "Z" | "Separator" => " ",
        "S" | "Symbol" => "$",
        _ => return None,
    };
    Some(vec![sample.to_string()])
}

/// One-title predicate of `WinApi.WindowExists` (IF WINDOW EXISTS /
/// WAIT FOR WINDOW): with a compiled regex (already `IgnoreCase`, `None`
/// when the pattern was invalid — `catch { match = false }`) it is a
/// plain `IsMatch`; otherwise `item.Trim() == caption.Trim()` — ordinal,
/// CASE-SENSITIVE — or the `Ext.Like` wildcard (itself case-insensitive).
/// Distinct from `GetHWndByCaption` matching, which does NOT trim.
pub fn window_exists_item_match(
    item: &str,
    title: &str,
    regex: Option<&WindowExistsRegex>,
) -> bool {
    window_exists_item_match_warned(item, title, regex, None)
}

/// [`window_exists_item_match`] with the step-limit warning routed
/// to `warn` (GUI queue on playback).
pub fn window_exists_item_match_warned(
    item: &str,
    title: &str,
    regex: Option<&WindowExistsRegex>,
    warn: crate::dotnet_regex::RegexWarningSink<'_>,
) -> bool {
    // A blank caption is invalid in every edit dialog, but a
    // hand-edited macro file can still carry one. It must match
    // nothing: the empty pattern is an unanchored `Like`/regex
    // match against EVERY titled window (and a spaces-only one
    // matches any title containing spaces), so WAIT FOR WINDOW
    // would return at once in appear mode — or wait for every
    // window to close in disappear mode — instead of waiting
    // for the named window. An ignorable-only caption names
    // nothing the same way (see [`window_caption_is_blank`]).
    if window_caption_is_blank(title) {
        return false;
    }
    match regex {
        Some(re) => re.is_match_warned(item, warn),
        None => item.trim() == title.trim() || like(item, title),
    }
}

/// Whole-list `WinApi.WindowExists` over an already-enumerated title
/// list — the Linux/macOS form of the Windows backend's inline loop.
/// An invalid regex pattern is `false` outright (the specified
/// `catch { match = false }`), never a wildcard fallback, and the
/// non-regex arm keeps the `Trim()`-equality + `Like` semantics of
/// [`window_exists_item_match`] — NOT the `GetHWndByCaption`
/// equals-or-Like matcher CLOSE/SWITCH/MOVE use, which does not trim:
/// `IF WINDOW EXISTS : " Notepad "` must match a `Notepad` window on
/// every backend, and `WAIT FOR WINDOW` polls this same predicate.
pub fn window_exists_in_titles<'a>(
    titles: impl IntoIterator<Item = &'a str>,
    title: &str,
    treat_as_regex: bool,
) -> bool {
    window_exists_in_titles_warned(titles, title, treat_as_regex, None)
}

/// [`window_exists_in_titles`] with the step-limit warning routed
/// to `warn` (GUI queue on playback — WAIT FOR WINDOW polls this,
/// so the warning must dedupe there, not log per poll).
pub fn window_exists_in_titles_warned<'a>(
    titles: impl IntoIterator<Item = &'a str>,
    title: &str,
    treat_as_regex: bool,
    warn: crate::dotnet_regex::RegexWarningSink<'_>,
) -> bool {
    let regex = if treat_as_regex {
        match build_window_exists_regex(title) {
            Some(re) => Some(re),
            None => return false,
        }
    } else {
        None
    };
    titles
        .into_iter()
        .any(|item| window_exists_item_match_warned(item, title, regex.as_ref(), warn))
}

/// Port of `Ext.IsInteger` — .NET `int.TryParse` (`NumberStyles.Integer`):
/// leading/trailing whitespace and a sign are allowed, digits only (no
/// thousands separators), value must fit `i32`.
pub fn is_integer(s: &str) -> bool {
    parse_integer(s).is_some()
}

/// .NET Framework `Number.IsWhite` — the only whitespace `ParseNumber`
/// skips around a number: space and `\t`..=`\r`. Unicode whitespace
/// such as NBSP is junk there (the NaN/Infinity symbol check in
/// `parse_numeric` is the exception: it goes through `String.Trim()`).
pub(crate) fn is_dotnet_white(c: char) -> bool {
    c == ' ' || ('\t'..='\r').contains(&c)
}

/// `int.TryParse` returning the value — `None` on any parse/range failure.
pub fn parse_integer(s: &str) -> Option<i64> {
    // `TrailingZeros` compat in `StringToNumber`: NULs after the number
    // (and after any trailing white) are allowed, nowhere else.
    let t = s.trim_end_matches('\0').trim_matches(is_dotnet_white);
    let (neg, digits) = if let Some(rest) = t.strip_prefix('-') {
        (true, rest)
    } else if let Some(rest) = t.strip_prefix('+') {
        (false, rest)
    } else {
        (false, t)
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    // .NET accepts any number of leading zeros ("000...041" is 41);
    // parsing the raw digit run into i64 would overflow on a long
    // zero-padded clipboard counter and wrongly reject it.
    let digits = digits.trim_start_matches('0');
    if digits.is_empty() {
        return Some(0);
    }
    let v: i64 = digits.parse().ok()?;
    let v = if neg { -v } else { v };
    if v < i32::MIN as i64 || v > i32::MAX as i64 {
        return None;
    }
    Some(v)
}

/// Same integer grammar as [`parse_integer`], for the fields the
/// model stores as `i64` (REPEAT count / random upper limit, IF
/// ITERATION number): a syntactically valid integer past the `i64`
/// range saturates to the nearest bound instead of failing the
/// whole file load, and values between the `i32` and `i64` ranges
/// are kept exactly so they round-trip. Malformed input (junk,
/// empty, a bare sign, non-IsWhite padding) still fails — only the
/// magnitude is clamped, never the spelling.
pub fn parse_integer_saturating(s: &str) -> Option<i64> {
    let t = s.trim_end_matches('\0').trim_matches(is_dotnet_white);
    let (neg, digits) = if let Some(rest) = t.strip_prefix('-') {
        (true, rest)
    } else if let Some(rest) = t.strip_prefix('+') {
        (false, rest)
    } else {
        (false, t)
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    // Leading zeros are judged by value, however long the run.
    let digits = digits.trim_start_matches('0');
    if digits.is_empty() {
        return Some(0);
    }
    // Compare on the digit string: a run longer than the bound, or
    // the same length and lexicographically past it, saturates.
    let bound = if neg {
        "9223372036854775808"
    } else {
        "9223372036854775807"
    };
    if digits.len() > bound.len() || (digits.len() == bound.len() && digits > bound) {
        return Some(if neg { i64::MIN } else { i64::MAX });
    }
    // In range by construction; the negative bound itself is
    // `i64::MIN`, whose magnitude does not fit a positive `i64`.
    if neg && digits == bound {
        return Some(i64::MIN);
    }
    let v: i64 = digits.parse().ok()?;
    Some(if neg { -v } else { v })
}

/// `uint.TryParse` returning the value — same `NumberStyles.Integer`
/// grammar as [`parse_integer`] (IsWhite-only padding, trailing-NUL
/// compat, leading zeros by value), with the `u32` range: a signed
/// zero (`"-0"`, however long the zero run) is 0, any nonzero
/// negative or a value past `u32::MAX` fails.
pub fn parse_unsigned_integer(s: &str) -> Option<u32> {
    let t = s.trim_end_matches('\0').trim_matches(is_dotnet_white);
    let (neg, digits) = if let Some(rest) = t.strip_prefix('-') {
        (true, rest)
    } else if let Some(rest) = t.strip_prefix('+') {
        (false, rest)
    } else {
        (false, t)
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let digits = digits.trim_start_matches('0');
    if digits.is_empty() {
        return Some(0);
    }
    if neg {
        return None;
    }
    digits.parse().ok()
}

/// Port of `Ext.IsNumeric` — .NET `double.TryParse`
/// (`NumberStyles.Float | AllowThousands` on the en-US-like invariant
/// culture): whitespace, sign, decimal point, exponent and `,` group
/// separators are accepted, plus the `NaN`/`Infinity` literals.
pub fn is_numeric(s: &str) -> bool {
    parse_numeric(s).is_some()
}

/// `double.TryParse` returning the value.
pub fn parse_numeric(s: &str) -> Option<f64> {
    // .NET Framework checks the NaN/Infinity symbols only after the
    // numeric grammar fails, via `value.Trim().Equals(symbol)` —
    // Unicode-trimmed but case-SENSITIVE (case-insensitive matching
    // arrived in .NET Core 3.0), and "+Infinity" is not the positive
    // symbol. Checking first is equivalent: no symbol spelling can
    // pass the grammar below.
    match s.trim() {
        "NaN" => return Some(f64::NAN),
        "Infinity" => return Some(f64::INFINITY),
        "-Infinity" => return Some(f64::NEG_INFINITY),
        _ => {}
    }
    // `TrailingZeros` compat, as in `parse_integer`.
    let t = s.trim_end_matches('\0').trim_matches(is_dotnet_white);
    // `Number.ParseNumber` grammar for Float | AllowThousands: sign,
    // then digits with at most one '.', where the ',' group separator
    // is consumed only once a digit has been seen and before the
    // decimal point (`StateDigits && !StateDecimal`) — so ",500",
    // "+.5,5" and "1.234,5" are junk while "500,", "1,,000", "1,.5"
    // and "1,e3" parse. The exponent is sign/digits only, so a ','
    // there ("1e1,0") is junk too. Anything left over fails.
    let b = t.as_bytes();
    let mut i = 0;
    if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
        i += 1;
    }
    let (mut seen_digit, mut seen_decimal) = (false, false);
    while i < b.len() {
        match b[i] {
            b'0'..=b'9' => seen_digit = true,
            b'.' if !seen_decimal => seen_decimal = true,
            b',' if seen_digit && !seen_decimal => {}
            _ => break,
        }
        i += 1;
    }
    if !seen_digit {
        return None;
    }
    if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
        i += 1;
        if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
            i += 1;
        }
        let exp_start = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        if i == exp_start {
            return None;
        }
    }
    if i != b.len() {
        return None;
    }
    let cleaned: String = t.chars().filter(|&c| c != ',').collect();
    // .NET Framework `double.TryParse` returns FALSE on overflow
    // ("1e999") — only .NET Core 3.0+ yields Infinity. Rust's parse
    // produces `inf`, so reject non-finite results; the literal
    // NaN/Infinity spellings already returned early above.
    cleaned.parse::<f64>().ok().filter(|v| v.is_finite())
}

/// Text typed into a numeric-up-down field, parsed the way the GUI
/// fields parse it (`decimal.Parse` with `NumberStyles.Number`,
/// en-US pin): leading/trailing white (the `IsWhite` set only), a
/// leading OR trailing sign, `,` group separators, and an optional
/// fractional part. Exponent/`NaN`/`Infinity`/parentheses spellings
/// are junk here even though [`parse_numeric`] accepts some of
/// them, and a magnitude past the field's decimal range
/// (79228162514264337593543950335) is invalid rather than clamped —
/// the caller keeps its previous/default value, exactly like the
/// GUI field reverting. This is the one grammar every numeric
/// field and prompt host (GUI dialogs, compiled runner, terminal)
/// shares; callers only add their own truncate/clamp/fallback.
pub fn parse_updown_decimal(text: &str) -> Option<f64> {
    let t = text.trim_matches(is_dotnet_white);
    let (t, trailing) = match t.strip_suffix(['+', '-']) {
        Some(rest) => (rest, Some(t.as_bytes()[t.len() - 1])),
        None => (t, None),
    };
    let (t, leading) = match t.strip_prefix(['+', '-']) {
        Some(rest) => (rest, Some(t.as_bytes()[0])),
        None => (t, None),
    };
    if t.is_empty() || (trailing.is_some() && leading.is_some()) {
        return None;
    }
    let neg = leading == Some(b'-') || trailing == Some(b'-');
    // Same `ParseNumber` state machine as `parse_numeric`, minus the
    // exponent: digits with at most one '.', ',' consumed only once
    // a digit has been seen and before the decimal point.
    let (mut seen_digit, mut seen_decimal) = (false, false);
    for &c in t.as_bytes() {
        match c {
            b'0'..=b'9' => seen_digit = true,
            b'.' if !seen_decimal => seen_decimal = true,
            b',' if seen_digit && !seen_decimal => {}
            _ => return None,
        }
    }
    if !seen_digit {
        return None;
    }
    // Decimal-range bound checked on the digit string, not the f64:
    // one f64 ulp at 7.9e28 is ~1.8e13, so an f64 comparison would
    // accept values far past the bound as equal to it. A long
    // mantissa is fine either way — leading zeros, a zero fraction
    // past the bound, or a tiny fraction with hundreds of digits
    // never overflow by length alone.
    const DECIMAL_MAX_DIGITS: &str = "79228162514264337593543950335";
    let cleaned: String = t.chars().filter(|&c| c != ',').collect();
    let (int_part, frac_part) = match cleaned.split_once('.') {
        Some((i, f)) => (i, f),
        None => (cleaned.as_str(), ""),
    };
    let int_digits = int_part.trim_start_matches('0');
    let over_max = match int_digits.len().cmp(&DECIMAL_MAX_DIGITS.len()) {
        std::cmp::Ordering::Greater => true,
        std::cmp::Ordering::Less => false,
        std::cmp::Ordering::Equal => {
            int_digits > DECIMAL_MAX_DIGITS
                || (int_digits == DECIMAL_MAX_DIGITS && frac_part.bytes().any(|b| b != b'0'))
        }
    };
    if over_max {
        return None;
    }
    let magnitude: f64 = cleaned.parse().ok()?;
    let v = if neg { -magnitude } else { magnitude };
    v.is_finite().then_some(v)
}

/// [`parse_updown_decimal`] read back as an integer field value:
/// truncated toward zero and clamped into `min..=max` (the REPEAT
/// prompt-for-count field is Min=0 / Max=100000 in every host).
pub fn parse_updown_int(text: &str, min: i32, max: i32) -> Option<i32> {
    parse_updown_decimal(text).map(|v| v.trunc().clamp(min as f64, max as f64) as i32)
}

/// [`parse_updown_int`] for a field whose minimum is 0 and where 0
/// is a deliberate value in its own right (the REPEAT
/// prompt-for-count: 0 repeats skips the loop): a typed negative
/// — or a fraction in (0, 1) that truncates to 0 — is invalid
/// (`None`, so the host rejects / re-prompts / keeps its default)
/// instead of silently clamping/truncating into that 0. An
/// explicit 0 still applies, a fraction at or above 1 still
/// truncates, and over-max still clamps.
pub fn parse_updown_int_zero_is_value(text: &str, max: i32) -> Option<i32> {
    parse_updown_decimal(text)
        .filter(|v| *v == 0.0 || *v >= 1.0)
        .map(|v| v.trunc().clamp(0.0, max as f64) as i32)
}

/// Escape a text payload for `to_line()` — the chain used by
/// TYPE TEXT / MESSAGE BOX / IF MESSAGE / IF CLIPBOARD / SET CLIPBOARD:
/// `Replace("\n", "{#crlf#}").Replace("\r", "").Replace(" : ", " :: ")`.
pub fn escape_text(s: &str) -> String {
    s.replace('\n', "{#crlf#}")
        .replace('\r', "")
        .replace(" : ", " :: ")
}

/// Deterministic encodings for a middle-field value past the
/// 512-unit search bound in [`escape_text_middle_field`] /
/// [`escape_title_middle_field`], where the full encoding search
/// is skipped: the literal spelling (which the tail anchoring
/// reloads exact for a trailing overlapping separator), the
/// right-greedy escape (each non-overlapping `" : "` taken from
/// the right written as a `" :: "` block, which covers an
/// overlapping separator beside a literal `" :: "`), and the
/// caller's mixed encodings from
/// [`separator_encoding_alternatives`] (which cover a value
/// needing the blocked spelling in one place and the literal
/// spelling in another, e.g. an interior `" : :: "` beside a
/// trailing `" : :"`). Each is used only when it unescapes to
/// `s` and the caller confirms the full line parses back
/// exact; otherwise `None` and the caller keeps the standard
/// encoding, exactly as before.
fn long_middle_field_encoding(
    s: &str,
    standard: &str,
    literal: String,
    mixed: impl IntoIterator<Item = String>,
    unescape: impl Fn(&str) -> String,
    round_trips: &impl Fn(&str) -> bool,
) -> Option<String> {
    let right_greedy = escape_separators_right_greedy(&literal);
    [literal, right_greedy]
        .into_iter()
        .chain(mixed)
        .find(|candidate| {
            candidate != standard && unescape(candidate) == s && round_trips(candidate)
        })
}

/// Write each non-overlapping `" : "` in `s` as a `" :: "` block,
/// choosing occurrences greedily from the right (the standard
/// escape chooses from the left, which is what leaves an
/// overlapping separator's second half raw).
fn escape_separators_right_greedy(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut chosen: Vec<usize> = Vec::new();
    let mut limit = bytes.len();
    while limit >= 3 {
        match (0..=limit - 3).rev().find(|&i| &bytes[i..i + 3] == b" : ") {
            Some(i) => {
                chosen.push(i);
                limit = i;
            }
            None => break,
        }
    }
    if chosen.is_empty() {
        return s.to_string();
    }
    chosen.reverse();
    let mut out = String::with_capacity(s.len() + chosen.len());
    let mut pos = 0;
    for i in chosen {
        out.push_str(&s[pos..i]);
        out.push_str(" :: ");
        pos = i + 3;
    }
    out.push_str(&s[pos..]);
    out
}

/// [`escape_text`] for a text payload that is a MIDDLE field of
/// its command line (SET CLIPBOARD, IF CLIPBOARD), where flag
/// fields follow it.
///
/// The plain chain replaces only the first, non-overlapping
/// `" : "`, so a text with overlapping separators keeps a raw
/// `" : "` in the written field (`"a : : 1"` -> `"a :: : 1"`).
/// That raw separator re-splits the line on reload and shifts
/// the following flag fields — for SET CLIPBOARD the text's own
/// trailing `1` lands in the prompt-flag position, flipping
/// the command to prompt mode and clearing the text. Such a
/// text is reachable by loading a hand-authored line (the
/// parser anchors the flag field and re-joins the text), so a
/// plain load/save cycle silently corrupted it.
///
/// When the standard encoding carries that hazard and does not
/// reload exact, search the other encodings of the same text
/// (each `" : "` written literally or as a `" :: "` block, CRLF
/// as `"{#crlf#}"`) for one the caller confirms reloads exact:
/// `round_trips` receives a candidate field text and reports
/// whether the full written line parses back to the same
/// command fields, tail included. Texts with no exact encoding
/// (a literal `"{#crlf#}"` / `" :: "`, a lone CR/LF, or a
/// search past the bounds below) keep the standard encoding,
/// exactly as before. A text past the search bound still gets
/// the deterministic encodings in
/// [`long_middle_field_encoding`] tried, so a long text ending
/// in the overlapping separator reloads exact instead of
/// corrupting on save.
pub fn escape_text_middle_field(s: &str, round_trips: impl Fn(&str) -> bool) -> String {
    let standard = escape_text(s);
    if !standard.contains(" : ") && !standard.ends_with(" :") {
        return standard;
    }
    if round_trips(&standard) {
        return standard;
    }
    // Units: a char, or CRLF as one unit. A lone CR/LF has no
    // exact line encoding (the standard chain normalizes it),
    // and a long text's encoding space is not searched — both
    // keep the standard encoding.
    #[derive(Clone, Copy, PartialEq)]
    enum Unit {
        Char(char),
        Crlf,
    }
    let mut units: Vec<Unit> = Vec::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' if chars.peek() == Some(&'\n') => {
                chars.next();
                units.push(Unit::Crlf);
            }
            '\r' | '\n' => return standard,
            c => units.push(Unit::Char(c)),
        }
    }
    if units.len() > 512 {
        let literal = s.replace("\r\n", "{#crlf#}");
        let mixed = [false, true]
            .into_iter()
            .flat_map(|block_first| separator_encoding_alternatives(s, true, block_first));
        return long_middle_field_encoding(
            s,
            &standard,
            literal,
            mixed,
            unescape_text,
            &round_trips,
        )
        .unwrap_or(standard);
    }
    // Depth-first over the encoding choices, literal-first (the
    // block-first greedy path is the standard encoding, already
    // known not to reload exact). Bounded node budget: each
    // leaf that unescapes to `s` costs the caller one parse.
    let mut budget = 8192usize;
    let mut stack: Vec<(usize, String)> = vec![(0, String::new())];
    while let Some((i, mut candidate)) = stack.pop() {
        if budget == 0 {
            break;
        }
        budget -= 1;
        if i == units.len() {
            if candidate != standard && unescape_text(&candidate) == s && round_trips(&candidate) {
                return candidate;
            }
            continue;
        }
        let separator = matches!(
            units.get(i..i + 3),
            Some([Unit::Char(' '), Unit::Char(':'), Unit::Char(' ')])
        );
        if separator {
            let mut blocked = candidate.clone();
            blocked.push_str(" :: ");
            stack.push((i + 3, blocked));
            candidate.push(' ');
            stack.push((i + 1, candidate));
        } else {
            match units[i] {
                Unit::Char(c) => candidate.push(c),
                Unit::Crlf => candidate.push_str("{#crlf#}"),
            }
            stack.push((i + 1, candidate));
        }
    }
    standard
}

/// Escape a window/process title for a MIDDLE field of its command
/// line (CLOSE/SWITCH/MOVE WINDOW, IF WINDOW EXISTS/IN FOCUS,
/// IF PROCESS EXISTS, WAIT FOR / WAIT FOR PROCESS), where tail
/// fields follow it.
///
/// The plain chain replaces only the first, non-overlapping
/// `" : "`, so a title ending in the overlapping separator
/// (`"a : :"`) is written `a :: :`, whose last colon merges into
/// the following flag/mode field on reload and returns a
/// different title (`a :: :`) — CLOSE WINDOW would close a
/// window the macro never named. A title carrying both an
/// overlapping separator and a literal `" :: "` (`"a : : :: b"`)
/// likewise leaves the literal block for the loader to unescape.
/// Both shapes load exactly from a hand-authored literal line
/// through the tail anchoring, so a plain load/save cycle
/// silently corrupted them.
///
/// When the standard encoding carries that hazard and does not
/// reload exact, search the other encodings of the same title
/// (each `" : "` written literally or as a `" :: "` block) for
/// one the caller confirms reloads exact, like
/// [`escape_text_middle_field`] does for clipboard text.
/// Titles with no exact encoding (a bare literal `" :: "`, or a
/// search past the bounds below) keep the standard encoding,
/// exactly as before. A title past the search bound still gets
/// the deterministic encodings in
/// [`long_middle_field_encoding`] tried, so a long title ending
/// in the overlapping separator reloads exact instead of
/// corrupting on save.
pub fn escape_title_middle_field(s: &str, round_trips: impl Fn(&str) -> bool) -> String {
    let standard = s.replace(" : ", " :: ");
    if !standard.contains(" : ")
        && !standard.ends_with(" :")
        && crate::mcr::unescape_title(&standard) == s
    {
        return standard;
    }
    if round_trips(&standard) {
        return standard;
    }
    let units: Vec<char> = s.chars().collect();
    if units.len() > 512 {
        let mixed = [false, true]
            .into_iter()
            .flat_map(|block_first| separator_encoding_alternatives(s, false, block_first));
        return long_middle_field_encoding(
            s,
            &standard,
            s.to_string(),
            mixed,
            crate::mcr::unescape_title,
            &round_trips,
        )
        .unwrap_or(standard);
    }
    // Depth-first over the encoding choices, literal-first (the
    // block-first greedy path is the standard encoding, already
    // known not to reload exact). Bounded node budget: each
    // leaf that unescapes to `s` costs the caller one parse.
    let mut budget = 8192usize;
    let mut stack: Vec<(usize, String)> = vec![(0, String::new())];
    while let Some((i, mut candidate)) = stack.pop() {
        if budget == 0 {
            break;
        }
        budget -= 1;
        if i == units.len() {
            if candidate != standard
                && crate::mcr::unescape_title(&candidate) == s
                && round_trips(&candidate)
            {
                return candidate;
            }
            continue;
        }
        if units.get(i..i + 3) == Some(&[' ', ':', ' ']) {
            let mut blocked = candidate.clone();
            blocked.push_str(" :: ");
            stack.push((i + 3, blocked));
            candidate.push(' ');
            stack.push((i + 1, candidate));
        } else {
            candidate.push(units[i]);
            stack.push((i + 1, candidate));
        }
    }
    standard
}

/// [`escape_text`] for a text payload that is the LAST field of its
/// command line (TYPE TEXT, MESSAGE BOX, IF MESSAGE).
///
/// The line parser strips one trailing `" :"` before splitting
/// fields, so text ending in `" :"` lost that tail on reload and a
/// lone `":"` made the whole command vanish (the strip ate the
/// separator's colon too). Append a sacrificial `" :"` for the
/// strip to consume: the reloaded tail is then exactly the escaped
/// text, older parsers strip the same suffix and also recover the
/// text, and every other line is byte-identical to before. Only
/// safe for a last field — a middle-field text (IF CLIPBOARD,
/// SET CLIPBOARD) must use plain [`escape_text`], where a trailing
/// `" :"` instead merges with the following separator.
///
/// The plain escape chain is not always an inverse of the loader's
/// unescape: for a text carrying both `" : "` and a literal
/// `" :: "` in overlapping positions (`"a : : :: b"`, which a
/// hand-authored line loads as exactly that), the chain replaces
/// only the first, non-overlapping `" : "` and leaves the literal
/// `" :: "` for the loader to unescape into `" : "`, so a plain
/// save/reload silently changed the text. The loader re-joins a
/// last field's tail, so other encodings of the same text exist
/// (that one reloads exactly from `"a : :: :: b"`); when the
/// standard encoding does not round-trip, search for one that
/// does and write that instead. Texts with no exact encoding at
/// all (a literal `"{#crlf#}"`, a bare `" :: "`) keep the
/// standard encoding — the edit dialogs refuse those up front.
pub fn escape_text_last_field(s: &str) -> String {
    let standard = raw_last_field(&escape_text(s));
    if last_field_text_round_trips(s, &standard) {
        return standard;
    }
    if let Some(alternative) = escape_text_last_field_alternative(s) {
        let candidate = raw_last_field(&alternative);
        if last_field_text_round_trips(s, &candidate) {
            return candidate;
        }
    }
    standard
}

/// Simulate the loader on a written last-field text tail: strip
/// line-boundary NUL padding, strip one trailing `" :"`
/// culture-sensitively (the blind last-two-UTF-16-units slice),
/// split on `" : "`, re-join the tail and unescape it. True when
/// the reloaded text is exactly `original`.
fn last_field_text_round_trips(original: &str, written: &str) -> bool {
    let line = format!("TEXT : {written}");
    let line = line.trim_end_matches('\0');
    let mut last_two = [None, None];
    for c in line.chars() {
        if !is_collation_ignorable(c) {
            last_two = [last_two[1], Some(c)];
        }
    }
    let stripped = if last_two == [Some(' '), Some(':')] {
        let total_units: usize = line.chars().map(char::len_utf16).sum();
        let mut units = 0;
        let mut end = line.len();
        for (i, c) in line.char_indices() {
            if units >= total_units.saturating_sub(2) {
                end = i;
                break;
            }
            units += c.len_utf16();
        }
        &line[..end]
    } else {
        line
    };
    let mut fields = stripped.split(" : ");
    matches!(fields.next(), Some("TEXT"))
        && unescape_text(&fields.collect::<Vec<_>>().join(" : ")) == original
}

/// Search for an encoding of `s` the loader's unescape reads back
/// exactly, for the overlapping-separator shapes the plain
/// [`escape_text`] chain corrupts (see [`escape_text_last_field`]).
///
/// An encoding is built left to right from literal characters and
/// `" :: "` blocks (each block unescapes to `" : "`), with CRLF
/// written as `"{#crlf#}"`. It is exact iff no literal character
/// starts a `" :: "` window in the encoded text — the loader's
/// non-overlapping replace would consume that window instead of
/// copying it. That is a small-state search: the state is the
/// last three encoded characters plus which of them start a
/// literal, choices exist only inside runs of spaces/colons, and
/// every other character is forced literal. Returns `None` when
/// no exact encoding exists (a bare `" :: "`, a literal
/// `"{#crlf#}"` the caller rejects via the round-trip check) or
/// the text carries a lone CR/LF, which no line-based encoding
/// carries exactly.
fn escape_text_last_field_alternative(s: &str) -> Option<String> {
    separator_encoding_alternatives(s, true, false)
        .into_iter()
        .next()
}

/// [`escape_text_last_field_alternative`] generalized for the
/// middle-field writers: with `crlf_escape` false the value is a
/// window/process title, so CR/LF stay literal characters (the
/// title unescape has no `"{#crlf#}"` step) instead of CRLF
/// becoming `"{#crlf#}"` and a lone CR/LF rejecting the search.
/// `block_first` flips the transition preference inside a
/// separator run, yielding other mixed encodings when both
/// exist. Every distinct final search state yields a candidate
/// (e.g. a trailing separator run written literally and the
/// same run blocked both unescape exact, but only the literal
/// spelling parses back past a tail field) — the middle-field
/// caller tries each, verified by parse-back.
fn separator_encoding_alternatives(s: &str, crlf_escape: bool, block_first: bool) -> Vec<String> {
    // Units: a char, or CRLF as one unit (represented by '\n' in
    // the search state, written as "{#crlf#}").
    let mut units: Vec<char> = Vec::with_capacity(s.len());
    if crlf_escape {
        let mut chars = s.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '\r' if chars.peek() == Some(&'\n') => {
                    chars.next();
                    units.push('\n');
                }
                '\r' | '\n' => return Vec::new(),
                c => units.push(c),
            }
        }
    } else {
        units.extend(s.chars());
    }

    // (last up-to-three encoded chars, literal-start mask over
    // them, count of valid chars in the array)
    type State = ([char; 3], u8, u8);
    fn emit(mut state: State, encoded: &[(char, bool)]) -> Option<State> {
        for &(c, literal_start) in encoded {
            let (suffix, mask, len) = state;
            if len == 3 && mask & 1 != 0 && suffix == [' ', ':', ':'] && c == ' ' {
                // A literal-started " :: " window: the loader
                // would consume it as an escape, not copy it.
                return None;
            }
            state = if len < 3 {
                let mut suffix = suffix;
                suffix[len as usize] = c;
                let mask = if literal_start {
                    mask | (1 << len)
                } else {
                    mask
                };
                (suffix, mask, len + 1)
            } else {
                let mask = (mask >> 1) | if literal_start { 0b100 } else { 0 };
                ([suffix[1], suffix[2], c], mask, 3)
            };
        }
        Some(state)
    }

    // Boundaries between segments: for each reachable state, the
    // previous boundary's state index and the text emitted since.
    type Boundary = Vec<(State, Option<(usize, String)>)>;
    let mut boundaries: Vec<Boundary> = vec![vec![((['\0'; 3], 0, 0), None)]];
    let mut i = 0;
    while i < units.len() {
        let separator_run = matches!(units[i], ' ' | ':');
        let start = i;
        while i < units.len() && matches!(units[i], ' ' | ':') == separator_run {
            i += 1;
        }
        let segment = &units[start..i];
        let prev = boundaries.last().unwrap();
        let mut next: Boundary = Vec::new();
        let mut seen: HashMap<State, usize> = HashMap::new();
        let mut push = |next: &mut Boundary, state: State, from: (usize, String)| {
            if !seen.contains_key(&state) {
                seen.insert(state, next.len());
                next.push((state, Some(from)));
            }
        };
        if !separator_run {
            // Forced literal segment, same emitted text for every
            // incoming state.
            let mut piece = String::new();
            for &c in segment {
                if crlf_escape && c == '\n' {
                    piece.push_str("{#crlf#}");
                } else {
                    piece.push(c);
                }
            }
            for (idx, (state, _)) in prev.iter().enumerate() {
                let mut current = Some(*state);
                for &c in segment {
                    current = current.and_then(|st| emit(st, &[(c, true)]));
                    if current.is_none() {
                        break;
                    }
                }
                if let Some(state) = current {
                    push(&mut next, state, (idx, piece.clone()));
                }
            }
        } else {
            if segment.len() > 8192 {
                // A pathological separator run: keep the standard
                // encoding rather than search it.
                return Vec::new();
            }
            // Layers over the run: state -> (previous layer index
            // into `layers`, state there, emitted piece). Literal
            // steps advance one unit, " :: " blocks advance three
            // (consuming a " : " of the original).
            type Layer = Vec<(State, Option<(usize, State, &'static str)>)>;
            let mut layers: Vec<Layer> = (0..=segment.len()).map(|_| Vec::new()).collect();
            for (state, _) in prev {
                layers[0].push((*state, None));
            }
            for pos in 0..segment.len() {
                let mut transitions: Vec<(usize, State, State, &'static str)> = Vec::new();
                for (state, _) in &layers[pos] {
                    let literal = emit(*state, &[(segment[pos], true)]).map(|ns| {
                        let piece: &'static str = if segment[pos] == ' ' { " " } else { ":" };
                        (pos + 1, ns, *state, piece)
                    });
                    let blocked = if segment[pos..].starts_with(&[' ', ':', ' ']) {
                        emit(
                            *state,
                            &[(' ', false), (':', false), (':', false), (' ', false)],
                        )
                        .map(|ns| (pos + 3, ns, *state, " :: "))
                    } else {
                        None
                    };
                    let ordered = if block_first {
                        [blocked, literal]
                    } else {
                        [literal, blocked]
                    };
                    transitions.extend(ordered.into_iter().flatten());
                }
                for (target_pos, ns, state, piece) in transitions {
                    let target = &mut layers[target_pos];
                    if !target.iter().any(|(st, _)| *st == ns) {
                        target.push((ns, Some((pos, state, piece))));
                    }
                }
            }
            for (state, _) in &layers[segment.len()] {
                // Reconstruct this state's run encoding and the
                // incoming boundary state it came from.
                let mut pieces: Vec<&'static str> = Vec::new();
                let mut pos = segment.len();
                let mut current = *state;
                while pos > 0 {
                    let (_, from) = layers[pos]
                        .iter()
                        .find(|(st, _)| *st == current)
                        .expect("layer state recorded");
                    let (prev_pos, prev_state, piece) = from.expect("non-initial layer state");
                    pieces.push(piece);
                    pos = prev_pos;
                    current = prev_state;
                }
                let idx = prev
                    .iter()
                    .position(|(st, _)| *st == current)
                    .expect("initial layer state is a boundary state");
                pieces.reverse();
                push(&mut next, *state, (idx, pieces.concat()));
            }
        }
        if next.is_empty() {
            return Vec::new();
        }
        boundaries.push(next);
    }

    // Walk the boundaries back from each final state.
    let mut candidates: Vec<String> = Vec::new();
    for start in 0..boundaries.last().map_or(0, Vec::len) {
        let mut pieces: Vec<String> = Vec::new();
        let mut idx = start;
        for boundary in boundaries.iter().rev() {
            let (_, from) = &boundary[idx];
            match from {
                Some((prev_idx, piece)) => {
                    pieces.push(piece.clone());
                    idx = *prev_idx;
                }
                None => break,
            }
        }
        pieces.reverse();
        let candidate = pieces.concat();
        if !candidates.contains(&candidate) {
            candidates.push(candidate);
        }
    }
    candidates
}

/// Sacrificial-suffix writer for a RAW text payload that is the LAST
/// field of its command line (GOTO / PLAY MACRO / TYPE DATE / TYPE
/// ENVIRONMENT / SET CLIPBOARD prompt / IF FILE EXISTS / DELETE FILE
/// / COPY FILE destination / OPEN WEBSITE / RASCONNECT / RUN CSHARP
/// after its line-break escaping): same trailing-`" :"` strip hazard
/// as [`escape_text_last_field`], so a lone `":"` or a trailing
/// `" :"` gets one sacrificial `" :"` appended for the strip to
/// consume and reloads exactly — including under older parsers,
/// which strip the same suffix and recover the same value. The
/// strip is culture-sensitive (collation-ignorable chars are
/// skipped), so the suffix is also appended when the value ends
/// in `" :"` plus ignorables, with an ignorable between the space
/// and the colon, or as a lone `":"` behind ignorables — those
/// spellings stripped too, eating the value's last two UTF-16
/// units (or the whole command for a lone colon). A trailing NUL
/// gets the same suffix: written raw it sits at the line
/// boundary, where the loader strips NUL padding, so the value
/// silently lost its tail on save/reload (and a lone `":\0"`
/// lost the whole command once the exposed trailing `" :"`
/// stripped too); shielded behind the suffix the NUL is interior
/// payload and reloads exactly, under older parsers as well.
/// Every other value is byte-identical to before. This only covers the
/// tail shapes: an interior `" : "` is carried verbatim because every
/// raw last field's loader re-joins the tail (DELETE FILE, COPY FILE
/// destination, OPEN WEBSITE and RASCONNECT included), so the edit
/// dialogs accept it there; only raw middle fields still refuse it.
/// LABEL / COMMENT must NOT use this — they are prefix fields the
/// loader never strips or splits, so their payload is already exact.
pub fn raw_last_field(s: &str) -> String {
    // The loader strips a trailing " :" culture-sensitively, so
    // judge the whole written tail (`" : "` separator + value):
    // it strips exactly when the last two significant
    // (non-ignorable) chars are space + colon. That covers the
    // literal lone-":" / trailing-" :" shapes and the ignorable
    // variants (`":\u{200B}"`, `"a :\u{200B}"`, `"a \u{200B}:"`,
    // `"\u{200B}:"`) the literal check missed.
    let mut last_two = [None, None];
    for c in " : ".chars().chain(s.chars()) {
        if !is_collation_ignorable(c) {
            last_two = [last_two[1], Some(c)];
        }
    }
    if s.ends_with('\0') || last_two == [Some(' '), Some(':')] {
        format!("{s} :")
    } else {
        s.to_string()
    }
}

/// Whether a written MIDDLE field needs the sacrificial-tail form:
/// the field text ends in `" :"` and carries no `" : "` anywhere.
/// Such a value loads only from a line ending in the sacrificial
/// `" :"` the loader strips (the strip merges the tail into the
/// field and the following fields take their defaults), and
/// writing the canonical following fields after it
/// (`... : Notepad : : 0`) re-splits the value on reload,
/// silently dropping its trailing colon. When every following
/// field is at its load default, the writer instead omits them
/// and ends the line with the sacrificial `" :"` again, which
/// reloads the value exactly. A written field carrying a
/// `" : "` — interior, or overlapping the trailing colon as in
/// `a : :` — has no such form (the sacrificial line would
/// re-split at that separator, truncating a raw OPEN FILE
/// arguments / REPEAT prompt value) and keeps the canonical
/// tail, which the tail anchoring reloads exact.
pub fn middle_field_needs_sacrificial_tail(written: &str) -> bool {
    written.ends_with(" :") && !written.contains(" : ")
}

/// Port of `MacroCommand.Unescape` — inverse used by the parser:
/// `{#crlf#}` -> CRLF first, then ` :: ` -> ` : `.
pub fn unescape_text(s: &str) -> String {
    s.replace("{#crlf#}", "\r\n").replace(" :: ", " : ")
}

/// Total pause for `milliseconds` plus a random draw from
/// `0..randomize_ms` (upper bound exclusive, so `randomize_ms == 1`
/// always adds 0). The draw is never negative, so the total must never
/// drop below the base: saturate at `i32::MAX` instead of wrapping —
/// a wrapping add turned e.g. `DELAY : 2147483647 : 1 : 2147483647`
/// into a negative/small total that returned immediately instead of
/// waiting (stop still interrupts within one <=50 ms slice).
fn randomized_pause_ms(milliseconds: i32, randomize_ms: i32) -> i32 {
    if randomize_ms == 0 {
        return milliseconds;
    }
    // A negative `randomize_ms` errors — the engine's `catch_unwind`
    // surfaces it as "Error executing command 'DELAY': …", so name
    // the offending value instead of leaking the rand crate's
    // internal "cannot sample empty range".
    if randomize_ms < 0 {
        panic!("randomize milliseconds must not be negative ({randomize_ms})");
    }
    milliseconds.saturating_add(rand::rng().random_range(0..randomize_ms))
}

/// Port of `MacroCommand.PauseExecution`: adds `rand(0..rand_ms)` when
/// `rand_ms != 0`, returns immediately when the total is <= 2ms, otherwise
/// sleeps in <=50ms slices checking the playback stop flag. Runs on the
/// playback worker thread.
///
/// Wave-2 W2-L4 divergence (accepted): the specified sleeps via
/// `MsgWaitForMultipleObjects(..., QS_ALLINPUT)` which wakes on ANY queued
/// thread input message and calls `Application.DoEvents()` each iteration —
/// necessary because the desktop UI playback ran ON the UI thread, so the pump
/// kept the message loop (and marshalled `Control.Invoke` work) alive.
/// This implementation's playback worker is a dedicated thread that never owned the
/// UI message loop: the Slint UI thread runs its event loop independently
/// and stays responsive during sleeps, and there is no thread-affine work
/// to marshal (`run_on_ui_thread` only dispatches closures; it cannot pump
/// the UI loop). The only residue is stop-check latency, bounded by the
/// <=50ms slice granularity vs the specified's input-wake promptness — well under
/// any human-perceptible threshold. No pump is implemented because there
/// is no UI-thread message queue on this thread to service.
pub fn pause_execution(milliseconds: i32, randomize_ms: i32, playback: Option<&dyn PlaybackHost>) {
    pause_execution_inner(milliseconds, randomize_ms, playback, false);
}

/// [`pause_execution`] with the deadline frozen while playback is
/// paused. Pause only parks the worker at command boundaries, so a
/// plain DELAY kept counting down behind the "Paused" status:
/// resuming before it ended made the pause a no-op, and resuming
/// after it fired the next command immediately. Only unpaused time
/// counts here; stop still breaks the freeze. Deliberately NOT the
/// behaviour of every `pause_execution`: the short gaps inside the
/// paste chord / clipboard dance must finish promptly even when a
/// pause lands in them (a modifier or a cleared clipboard must not
/// be held for the whole pause), and the WAIT loops freeze their
/// own deadlines around their slices.
pub fn pause_execution_frozen(
    milliseconds: i32,
    randomize_ms: i32,
    playback: Option<&dyn PlaybackHost>,
) {
    pause_execution_inner(milliseconds, randomize_ms, playback, true);
}

fn pause_execution_inner(
    milliseconds: i32,
    randomize_ms: i32,
    playback: Option<&dyn PlaybackHost>,
    freeze_while_paused: bool,
) {
    let ms = randomized_pause_ms(milliseconds, randomize_ms);
    if ms <= 2 {
        return;
    }
    let stopped = |p: Option<&dyn PlaybackHost>| p.is_some_and(|p| p.is_stopped());
    let paused =
        |p: Option<&dyn PlaybackHost>| freeze_while_paused && p.is_some_and(|p| p.is_paused());
    // Anchor to a `Duration` deadline and sleep the exact remaining
    // time (capped at 50 ms for stop latency). Computing the remainder
    // from whole elapsed milliseconds truncated the fractional part,
    // adding up to ~1 ms of overshoot to every pause — drift that
    // accumulates across the DELAYs of a REPEAT loop. A frozen span
    // shifts the anchor by the time spent paused, so only unpaused
    // time counts toward the target.
    let target = Duration::from_millis(ms as u64);
    let mut start = Instant::now();
    while let Some(remaining) = target.checked_sub(start.elapsed()) {
        if remaining.is_zero() {
            break;
        }
        if stopped(playback) {
            return;
        }
        if paused(playback) {
            let pause_start = Instant::now();
            std::thread::sleep(Duration::from_millis(50));
            start += pause_start.elapsed();
            continue;
        }
        std::thread::sleep(remaining.min(Duration::from_millis(50)));
        if stopped(playback) {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::primitives::key_name_by_vk;
    use crate::primitives::vk_by_key_name;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct MockPlayback {
        stopped: AtomicBool,
    }

    impl PlaybackHost for MockPlayback {
        fn is_stopped(&self) -> bool {
            self.stopped.load(Ordering::Relaxed)
        }
        fn pause_playback(&mut self) {}
        fn resume_playback(&mut self) {}
        fn stop_playback(&mut self) {}
        fn pause_play_wait_for_user(&mut self) {}
        fn resume_play_wait_for_user(&mut self) {}
    }

    #[test]
    fn like_unanchored_case_insensitive_wildcards() {
        assert!(like("Notepad", "note*"));
        assert!(like("Untitled - Notepad", "*notepad"));
        assert!(like("  abc  ", "abc"));
        assert!(like("xabcy", "abc"));
        assert!(like("abc", "a?c"));
        assert!(like("fbr", "f*r"));
        assert!(like("a.b", "a.b"));
        assert!(like("anything", "*"));
        assert!(like("", "*"));
        assert!(!like("abc", "a?d"));
        assert!(!like("axb", "a.b"));
        assert!(!like("abc", "bcd"));
        assert!(!like("", "a"));
    }

    #[test]
    fn caption_nul_can_never_match_only_without_a_nul_free_branch() {
        // No literal NUL: never refused, either mode (the escape
        // spelling of a NUL branch has always been accepted).
        assert!(!caption_nul_can_never_match("Notepad", false));
        assert!(!caption_nul_can_never_match(r"Notepad|\x00x", true));
        // Literal mode: any NUL is unmatchable, alternation or not.
        assert!(caption_nul_can_never_match("Note\0pad", false));
        assert!(caption_nul_can_never_match("Notepad|\0x", false));
        // Regex mode: a NUL-free top-level branch can match a
        // real title, so the pattern is usable...
        assert!(!caption_nul_can_never_match("Notepad|\0x", true));
        assert!(!caption_nul_can_never_match("\0x|Notepad", true));
        assert!(!caption_nul_can_never_match("a|\0|b", true));
        // ...but when every branch carries the NUL it cannot.
        assert!(caption_nul_can_never_match("Note\0pad", true));
        assert!(caption_nul_can_never_match("a\0|b\0", true));
        // An escaped pipe is not an alternation.
        assert!(caption_nul_can_never_match("a\\|\0", true));
        // A classed pipe is a class member, so this matches
        // "|a" without the NUL (witness test below).
        // Grouped, optional and classed spellings are covered
        // by the witness test below.
        // A group does not hide a later top-level branch.
        assert!(!caption_nul_can_never_match("(?:\0x)|Notepad", true));
        // The alternation really matches through the clean
        // branch on the playback matcher (IF/WAIT window path).
        let re = build_window_exists_regex("Notepad|\0x").expect("valid regex");
        assert!(window_exists_item_match(
            "Untitled - Notepad",
            "Notepad|\0x",
            Some(&re)
        ));
        assert!(!window_exists_item_match(
            "Calculator",
            "Notepad|\0x",
            Some(&re)
        ));
    }

    #[test]
    fn caption_nul_grouped_optional_classed_witness() {
        // Grouped alternation: the clean branch matches.
        for pattern in [
            "(foo|\0bar)",
            "(?:\0|Note)pad",
            "((\0|a)b)",
            "(?:\0x|Notepad)+",
            "(\0|)foo",
            "(?<word>foo|\0bar)",
            "(?(?=foo)foo|\0bar)",
        ] {
            assert!(
                !caption_nul_can_never_match(pattern, true),
                "grouped {pattern:?} can match without the NUL"
            );
        }
        // Optional NUL: zero repetitions match.
        for pattern in [
            "foo\0?",
            "\0?Notepad",
            "\0*Notepad",
            "foo\0{0,2}bar",
            "\0{0}foo",
            "(\0bar)*foo",
            "foo(\0bar)?baz",
            "foo\0??bar",
            "^foo\0?$",
            "(?=foo)foo\0?",
        ] {
            assert!(
                !caption_nul_can_never_match(pattern, true),
                "optional {pattern:?} can match without the NUL"
            );
        }
        // Classed NUL with another member, a range reaching
        // printable text, or a negated class.
        for pattern in [
            "[\0N]otepad",
            "[a\0]foo",
            "[\0|]a",
            "[^\0]otepad",
            "[\0-a]foo",
            "[\0-\\x7f]foo",
            "[\0\\w]foo",
            "[\0a-[\0]]foo",
        ] {
            assert!(
                !caption_nul_can_never_match(pattern, true),
                "classed {pattern:?} can match without the NUL"
            );
        }
        // Mandatory NUL in every spelling stays refused, as
        // does a class left with only the NUL after
        // subtraction and a control-only class range.
        for pattern in [
            "[\0]foo",
            "[\0-\0]foo",
            "[\0-\\x1f]foo",
            "[\0a-[a]]foo",
            "(foo\0|bar\0)",
            "(?:\0|Note)\0pad",
            "foo\0+",
            "foo\0{1,2}",
            "(\0)",
            "foo\0bar",
        ] {
            assert!(
                caption_nul_can_never_match(pattern, true),
                "mandatory {pattern:?} can never match"
            );
        }
        // No witness can be proposed (backreference), the
        // witness does not verify in context, or the pattern
        // cannot be scanned: refused, never guessed.
        for pattern in [
            "(a)\\1\0?",
            "foo$^bar\0?",
            "(?=bar)foo\0?",
            "(foo|\0",
            "[\0a",
            "foo\0?\\",
        ] {
            assert!(
                caption_nul_can_never_match(pattern, true),
                "unprovable {pattern:?} stays refused"
            );
        }
        // Non-regex mode is unchanged: any literal NUL refuses.
        assert!(caption_nul_can_never_match("(foo|\0bar)", false));
        assert!(caption_nul_can_never_match("foo\0?", false));
        assert!(caption_nul_can_never_match("[\0N]otepad", false));
        // The grouped spelling really matches through the
        // clean branch on the playback matcher.
        let re = build_window_exists_regex("(?:\0|Note)pad").expect("valid regex");
        assert!(window_exists_item_match(
            "Notepad",
            "(?:\0|Note)pad",
            Some(&re)
        ));
        assert!(!window_exists_item_match(
            "Calculator",
            "(?:\0|Note)pad",
            Some(&re)
        ));
    }

    #[test]
    fn hotkey_string_formats_mods_and_none() {
        assert_eq!(hotkey_string(0, HotkeyModifiers::NONE), "(none)");
        assert_eq!(hotkey_string(81, HotkeyModifiers::CONTROL), "Ctrl+Q");
        assert_eq!(
            hotkey_string(80, HotkeyModifiers::CONTROL | HotkeyModifiers::SHIFT),
            "Shift+Ctrl+P"
        );
        assert_eq!(
            hotkey_string(88, HotkeyModifiers::ALT | HotkeyModifiers::CONTROL),
            "Ctrl+Alt+X"
        );
        assert_eq!(hotkey_string(91, HotkeyModifiers::WIN), "Windows+LWin");
        assert_eq!(hotkey_string(121, HotkeyModifiers::NONE), "F10");
    }

    #[test]
    fn hotkey_string_strips_first_char_only_for_d_digits() {
        // IL-verified quirk: Substring(1) applies to vk 48-57 (D0-D9)
        // only. Keys below 48 keep their full enum name.
        assert_eq!(hotkey_string(48, HotkeyModifiers::NONE), "0");
        assert_eq!(hotkey_string(57, HotkeyModifiers::NONE), "9");
        assert_eq!(hotkey_string(33, HotkeyModifiers::NONE), "PageUp");
        assert_eq!(hotkey_string(18, HotkeyModifiers::NONE), "Menu");
        assert_eq!(hotkey_string(32, HotkeyModifiers::NONE), "Space");
        assert_eq!(hotkey_string(8, HotkeyModifiers::NONE), "Back");
        assert_eq!(hotkey_string(13, HotkeyModifiers::NONE), "Return");
    }

    #[test]
    fn hotkey_string_full_vk_table_edges() {
        // Boundary sweep through the Keys table (GetStringRepresentation):
        // vk 8/18/33 are the classic signed-vs-unsigned-bound canaries —
        // the IL `bgt.un` keeps their FULL names.
        for (vk, expected) in [
            (0, "(none)"),
            (8, "Back"),
            (9, "Tab"),
            (13, "Return"),
            (18, "Menu"),
            (30, "IMEAceept"), // real .NET Keys misspelling
            (33, "PageUp"),
            (34, "Next"),
            (44, "PrintScreen"),
            (48, "0"),
            (57, "9"),
            (58, ""), // no Keys member -> GetName null -> ""
            (64, ""), // gap between D9 and A
            (91, "LWin"),
            (92, "RWin"),
            (226, "OemBackslash"),
            (300, ""), // out of enum range
            (-1, ""),  // negative vk
        ] {
            assert_eq!(
                hotkey_string(vk, HotkeyModifiers::NONE),
                expected,
                "vk {vk}"
            );
        }
        // "(none)" short-circuits on vk == 0 EVEN with modifiers set —
        // `Hotkey.Empty => keyCode == 0` ignores Modifiers.
        assert_eq!(
            hotkey_string(0, HotkeyModifiers::SHIFT | HotkeyModifiers::CONTROL),
            "(none)"
        );
    }

    #[test]
    fn hotkey_string_compositions_and_modifier_order() {
        // Win+key compositions and the fixed Shift/Ctrl/Alt/Windows order.
        assert_eq!(hotkey_string(88, HotkeyModifiers::WIN), "Windows+X");
        assert_eq!(hotkey_string(123, HotkeyModifiers::WIN), "Windows+F12");
        assert_eq!(hotkey_string(91, HotkeyModifiers::WIN), "Windows+LWin");
        let all = HotkeyModifiers::SHIFT
            | HotkeyModifiers::CONTROL
            | HotkeyModifiers::ALT
            | HotkeyModifiers::WIN;
        assert_eq!(hotkey_string(80, all), "Shift+Ctrl+Alt+Windows+P");
        assert_eq!(
            hotkey_string(49, HotkeyModifiers::CONTROL | HotkeyModifiers::SHIFT),
            "Shift+Ctrl+1"
        );
        // Digit strip composes with modifiers.
        assert_eq!(hotkey_string(57, HotkeyModifiers::ALT), "Alt+9");
    }

    #[test]
    fn like_does_not_trim_either_side() {
        // `Ext.Like` is a bare `Regex.IsMatch(input, pattern,
        // IgnoreCase)` — neither side is trimmed. Unanchored matching
        // makes interior whitespace irrelevant, but edge whitespace is
        // significant on BOTH sides.
        assert!(like(" foo ", "foo"));
        assert!(like("  abc  ", "abc"));
        assert!(!like("foo", " foo"));
        assert!(like("a foo b", "?foo"));
        // The trim the old port applied would have made this false;
        // C# matches the literal trailing space inside the subject.
        assert!(like("foo ", "foo "));
        assert!(!like("foo", "foo "));
    }

    #[test]
    fn like_utf16_code_unit_semantics() {
        // .NET `?` -> `.{1}` consumes ONE UTF-16 code unit: an astral
        // char (surrogate pair) is two units, so `a?b` does NOT match
        // "a😀b" — but `a??b` does.
        assert!(!like("a😀b", "a?b"));
        assert!(like("a😀b", "a??b"));
        // `*` (`.*`) matches any run of non-newline units — it CAN span
        // an astral char (each unit matched individually).
        assert!(like("a😀b", "a*b"));
        // Neither `.` nor `.*` crosses `\n` (RegexOptions.Singleline is
        // not set) — window titles CAN contain `\n` via SetWindowText.
        assert!(!like("a\nb", "a*b"));
        assert!(!like("a\nb", "a?b"));
        assert!(like("a\nb", "a\nb")); // literal newline still matches
        assert!(!like("axb\ny", "a?b?y"));
        // `*` cannot jump over the newline to reach a later literal.
        assert!(!like("axb\nyc", "a*c"));
        assert!(like("axb\nyc", "a*\nyc"));
        // A literal `*` in the text is just a unit — the pattern's `*`
        // stays a wildcard (`*` -> `.*` unconditionally).
        assert!(like("a*b", "a?b"));
        assert!(like("a*b", "a*b")); // pattern star still wildcards
    }

    #[test]
    fn like_brackets_are_literal_not_char_classes() {
        // `Ext.Like` only knows `*` and `?` — `[`/`]` are literal text,
        // NOT regex character classes. `a[bx]` matches only itself.
        assert!(like("a[bx]", "a[bx]"));
        assert!(!like("ab", "a[bx]"));
        assert!(!like("ax", "a[bx]"));
    }

    #[test]
    fn like_empty_side_edges() {
        // Empty pattern matches any subject (unanchored, zero-width).
        assert!(like("abc", ""));
        assert!(like("", ""));
        // Empty subject still matches a non-empty pattern if `*` can
        // absorb nothing — `*` matches the empty run.
        assert!(like("", "*"));
        // ...but `?` needs one non-newline unit, so it fails on "".
        assert!(!like("", "?"));
        // `?` refuses `\n` even as the sole char.
        assert!(!like("\n", "?"));
    }

    #[test]
    fn window_exists_blank_caption_matches_nothing() {
        // IF WINDOW EXISTS / WAIT FOR WINDOW item match: a blank
        // caption (hand-edited file; the dialogs reject it) must
        // match nothing, and so must a caption of only
        // collation-ignorable chars — invisible in the list, it
        // names no window, even one whose title literally
        // contains the soft hyphen. Real captions with ignorables
        // around them and explicit match-any spellings keep
        // working.
        for blank in ["", "   ", "\t", "\u{AD}", " \u{200B} ", "\u{FEFF}\u{2060}"] {
            assert!(
                !window_exists_in_titles(["Untitled\u{AD} - Notepad"], blank, false),
                "caption {blank:?}"
            );
            assert!(
                !window_exists_in_titles(["Untitled\u{AD} - Notepad"], blank, true),
                "caption {blank:?} regex"
            );
        }
        // Blank-looking chars outside the collation-ignorable set
        // name nothing the same way: the braille blank, a Hangul
        // filler, an unassigned invisible format char and a
        // control-char-only caption all render as an empty field
        // in the edit dialog, so they must be blank too — before
        // this they saved fine and then silently matched no real
        // title (CLOSE/SWITCH/MOVE no-op, WAIT FOR WINDOW appear
        // waiting out its full timeout, forever at 0). Even a
        // title literally carrying the char must not match, like
        // the soft-hyphen case above. A lone NUL stays on its
        // dedicated error path, not the blank one.
        for blank in [
            "\u{2800}",
            "\u{3164}",
            " \u{115F}\u{2800} ",
            "\u{2065}",
            "\u{1}\u{7}\u{7F}",
        ] {
            assert!(window_caption_is_blank(blank), "caption {blank:?}");
            assert!(
                !window_exists_in_titles([blank], blank, false),
                "caption {blank:?}"
            );
            assert!(
                !window_exists_in_titles([blank], blank, true),
                "caption {blank:?} regex"
            );
        }
        assert!(!window_caption_is_blank("\0"));
        assert!(!window_caption_is_blank("\u{2800}Notepad"));
        assert!(window_exists_in_titles(
            ["\u{2800}Notepad"],
            "\u{2800}Notepad",
            false
        ));
        assert!(window_exists_in_titles(
            ["Untitled - Notepad"],
            "Notepad",
            false
        ));
        assert!(window_exists_in_titles(
            ["x\u{AD}Notepad"],
            "\u{AD}Notepad",
            false
        ));
        assert!(window_exists_in_titles(["Untitled - Notepad"], "*", false));
        assert!(window_exists_in_titles(["Untitled - Notepad"], ".*", true));
    }

    #[test]
    fn like_case_fold_expansion_edge() {
        // FIXED (ENG-7): `like` now uses .NET simple case folding
        // (`simple_fold_char`), not Rust full `to_lowercase`. 'İ'
        // (U+0130) has NO simple fold, so it stays ONE UTF-16 unit and
        // `?` (one unit) spans it — the specified `a?b` matches "aİb".
        assert_eq!("aİb".chars().map(simple_fold_char).count(), 3);
        assert!(like("aİb", "a?b"));
        // "aİb" is 3 units under simple folding, so "a??b" (4 units)
        // can no longer match — the old `true` only held because full
        // folding had expanded 'İ' to two units.
        assert!(!like("aİb", "a??b"));
        // Same for the pattern side — but 'İ' still does NOT equal 'i'
        // (no simple fold either way), so this stays a non-match.
        assert!(!like("aib", "aİ?")); // pattern "aİ?" -> a,İ,? = 3 units
        assert!(!like("aİb", "aib"));
        assert!(like("aİb", "aİb"));
    }

    #[test]
    fn like_case_fold_kelvin_and_simple_fold_residual() {
        // FIXED (ENG-7, internal notes AC34): `like` now applies .NET
        // simple case folding per UTF-16 unit instead of Rust full
        // `to_lowercase`.
        //
        // U+212A KELVIN SIGN: both sides agree — simple folding maps
        // it to 'k' and .NET simple-folds 'k'/'K'/U+212A into one class,
        // so all three spellings match each other.
        assert!(like("k", "\u{212A}"));
        assert!(like("K", "\u{212A}"));
        assert!(like("\u{212A}", "k"));
        assert!(like("a\u{212A}c", "A?C"));
        // 'ſ' (U+017F LATIN SMALL LETTER LONG S): Unicode simple case
        // folding maps it to 's', so it now matches 's'/'S' like the
        // C# specified (previously an accepted residual edge).
        assert!(like("ſ", "s"));
        assert!(like("s", "ſ"));
        assert!(like("ſ", "S"));
        // 'ı' (U+0131 DOTLESS I) folds to 'i'; 'µ' (U+00B5 MICRO SIGN)
        // folds to 'μ' (U+03BC) — both fold-only mappings, invisible
        // to plain `to_lowercase`.
        assert!(like("ı", "i"));
        assert!(like("I", "ı"));
        assert!(like("µ", "μ"));
        assert!(like("Μ", "µ"));
        // 'ß' stays 'ß' under simple folding; .NET's simple fold keeps
        // it distinct from 'ss' too — agreement, pinned anyway.
        assert!(!like("ß", "ss"));
        assert!(like("ß", "ẞ")); // U+1E9E capital sharp-s folds to ß
    }

    #[test]
    fn like_case_fold_variant_letters() {
        // Simple case folding (CaseFolding.txt status C/S) maps the
        // variant lowercase letters to their regular forms, which
        // plain `to_lowercase` leaves untouched: a Greek title
        // ending in final sigma must match its uppercase spelling
        // (and the regex arm, which already folds this way) in the
        // wildcard arm too — IF WINDOW EXISTS / IN FOCUS and
        // CLOSE/SWITCH/MOVE all share this matcher.
        assert!(like("ΟΔΟΣ", "οδος"));
        assert!(like("οδος", "ΟΔΟΣ"));
        assert!(like("Σ", "ς"));
        assert!(like("ς", "σ"));
        // Greek symbol variants fold to the regular letters.
        assert!(like("\u{03D0}", "β")); // ϐ beta symbol
        assert!(like("Β", "\u{03D0}"));
        assert!(like("\u{03D1}", "θ")); // ϑ theta symbol
        assert!(like("\u{03D5}", "φ")); // ϕ phi symbol
        assert!(like("\u{03D6}", "π")); // ϖ pi symbol
        assert!(like("\u{03F0}", "κ")); // ϰ kappa symbol
        assert!(like("\u{03F1}", "ρ")); // ϱ rho symbol
        assert!(like("\u{03F5}", "ε")); // ϵ lunate epsilon
                                        // Combining ypogegrammeni / prosgegrammeni fold to iota.
        assert!(like("\u{0345}", "ι"));
        assert!(like("Ι", "\u{1FBE}"));
        // Cyrillic small variant letters fold to the regular forms.
        assert!(like("\u{1C80}", "в"));
        assert!(like("В", "\u{1C80}"));
        assert!(like("\u{1C88}", "\u{A64B}"));
        // Long-s-with-dot, dialytika/oxia composites, st ligature.
        assert!(like("\u{1E9B}", "\u{1E61}"));
        assert!(like("\u{1FD3}", "\u{0390}"));
        assert!(like("\u{1FE3}", "\u{03B0}"));
        assert!(like("\u{FB05}", "\u{FB06}"));
        // Cherokee already agreed through the lowercase mapping
        // (capital lowercases to the small form); pin it so the
        // variant table does not break the pair by folding the
        // small form up to the capital.
        assert!(like("\u{AB70}", "\u{13A0}"));
        assert!(like("\u{13A0}", "\u{AB70}"));
        assert!(like("\u{13F8}", "\u{13F0}"));
        // The evaluator-routed regex arm folds the same way, in
        // literals and in character classes.
        let re = build_window_exists_regex("(?n)οδος").unwrap();
        assert!(window_exists_item_match("ΟΔΟΣ", "(?n)οδος", Some(&re)));
        let re = build_window_exists_regex("(?n)[ς]").unwrap();
        assert!(window_exists_item_match("Σ", "(?n)[ς]", Some(&re)));
        let re = build_window_exists_regex("(?n)[σ]").unwrap();
        assert!(window_exists_item_match("ς", "(?n)[σ]", Some(&re)));
        let re = build_window_exists_regex("(?n)ſ").unwrap();
        assert!(window_exists_item_match("S", "(?n)ſ", Some(&re)));
        // No simple fold exists for U+0130, and ß is not 's': the
        // evaluator arm must not invent either equivalence.
        let re = build_window_exists_regex("(?n)i").unwrap();
        assert!(!window_exists_item_match("İ", "(?n)i", Some(&re)));
        let re = build_window_exists_regex("(?n)[i]").unwrap();
        assert!(!window_exists_item_match("İ", "(?n)[i]", Some(&re)));
        let re = build_window_exists_regex("(?n)[s]").unwrap();
        assert!(!window_exists_item_match("ß", "(?n)[s]", Some(&re)));
    }

    #[test]
    fn repeat_iterate_wraps_threshold_like_csharp_int() {
        // Normal counts.
        let mut s = RepeatState::new(0, 3);
        assert!(s.iterate());
        assert!(s.iterate());
        assert!(!s.iterate()); // counter hit 3 > 3-1 -> reset, done
        assert_eq!(s.iteration, 0);
        // i32::MIN RepeatCount: `RepeatCount - 1` wraps to i32::MAX —
        // the loop is effectively infinite, NOT a one-shot exit.
        let mut s = RepeatState::new(0, i32::MIN as i64);
        for _ in 0..1000 {
            assert!(s.iterate());
        }
        assert_eq!(s.iteration, 1000);
    }

    /// Audit w4 §4.8 / T8: `RepeatState::iterate` threshold boundary pins
    /// (command.rs:149-157) — pure math, no loops run. C#
    /// `RepeatCommand.Iterate` is `mInternalLoopCounter > RepeatCount - 1`
    /// on unchecked `int`s, so `RepeatCount - 1` wraps at i32::MIN.
    #[test]
    fn repeat_iterate_threshold_boundaries() {
        // count <= 0: threshold <= -1, first increment already exceeds
        // it -> done immediately (the count-0 "body runs once" quirk
        // lives in the caller, not here).
        for count in [0i64, -1, i32::MIN as i64 + 1] {
            let mut s = RepeatState::new(0, count);
            assert!(!s.iterate(), "count {count} should finish on first Iterate");
            assert_eq!(s.iteration, 0, "counter resets when Iterate fails");
        }
        // count == 1: threshold 0 -> first Iterate (counter 1) finishes.
        let mut s = RepeatState::new(0, 1);
        assert!(!s.iterate());
        assert_eq!(s.iteration, 0);
        // count == 2: exactly one `true` before the finish.
        let mut s = RepeatState::new(0, 2);
        assert!(s.iterate());
        assert!(!s.iterate());
        assert_eq!(s.iteration, 0);
        // i32::MIN itself wraps `count - 1` to i32::MAX — covered
        // by `repeat_iterate_wraps_threshold_like_csharp_int` above.
        // Counts outside i32 DO arrive: the loader saturates file
        // values into the i64 count and a clipboard count is parsed
        // as i64, so the threshold is i64 math, never a truncating
        // cast. 2^31 loops (it does not wrap to the i32::MIN
        // threshold), 2^32 + 5 is not 5 iterations, and a count
        // just below i32::MIN finishes at once instead of becoming
        // i32::MAX. Preset counters pin the thresholds without
        // running billions of iterations.
        let mut s = RepeatState::new(0, i64::from(i32::MAX) + 1);
        assert!(s.iterate());
        s.iteration = i64::from(i32::MAX);
        assert!(!s.iterate(), "2^31 iterations then done");
        let big = (1i64 << 32) + 5;
        let mut s = RepeatState::new(0, big);
        s.iteration = 5;
        assert!(s.iterate(), "not truncated to a count of 5");
        s.iteration = big - 1;
        assert!(!s.iterate());
        let mut s = RepeatState::new(0, i64::from(i32::MIN) - 1);
        assert!(!s.iterate(), "below i32::MIN finishes on first Iterate");
        // Saturated extremes stay total: no overflow at either end.
        let mut s = RepeatState::new(0, i64::MAX);
        s.iteration = i64::MAX - 1;
        assert!(!s.iterate());
        let mut s = RepeatState::new(0, i64::MIN);
        assert!(!s.iterate());
    }

    #[test]
    fn window_exists_item_match_trims_but_stays_case_sensitive() {
        // `item.Trim() == caption.Trim()` — ordinal, case-SENSITIVE;
        // Like is the case-insensitive fallback.
        assert!(window_exists_item_match("  Notepad  ", "Notepad", None));
        assert!(window_exists_item_match("Notepad", "  Notepad  ", None));
        // Case-different exact match: trim-equality is ordinal
        // (case-sensitive) but the Like fallback is case-insensitive, so
        // it still matches — the specified `||` covers both.
        assert!(window_exists_item_match("notepad", "Notepad", None));
        // Wildcard still works through the same predicate.
        assert!(window_exists_item_match(
            "Untitled - Notepad",
            "*notepad*",
            None
        ));
        assert!(!window_exists_item_match("Other", "Notepad", None));
    }

    #[test]
    fn window_exists_item_match_regex_is_ignore_case() {
        let re = build_window_exists_regex("note.*").unwrap();
        assert!(window_exists_item_match("My NOTEpad", "note.*", Some(&re)));
        assert!(!window_exists_item_match("Other", "note.*", Some(&re)));
        // No regex -> wildcard path even for regex-looking patterns.
        assert!(window_exists_item_match("axbxc", "a*b*c", None));
    }

    #[test]
    fn window_exists_regex_evaluates_lookaround_and_backreferences() {
        // Regression: the WindowExists regex arm compiled with the
        // `regex` crate only, so valid .NET patterns needing the
        // backtracking engine silently reported "does not exist"
        // while IF WINDOW IN FOCUS / CLOSE WINDOW matched them.
        let re = build_window_exists_regex("^(?=.*note).*").unwrap();
        assert!(window_exists_item_match(
            "Untitled - Notepad",
            "^(?=.*note).*",
            Some(&re)
        ));
        assert!(!window_exists_item_match(
            "Calculator",
            "^(?=.*note).*",
            Some(&re)
        ));
        let re = build_window_exists_regex(r"(\w+) - \1").unwrap();
        assert!(window_exists_item_match(
            "Doc - Doc",
            r"(\w+) - \1",
            Some(&re)
        ));
        assert!(!window_exists_item_match(
            "Doc - Other",
            r"(\w+) - \1",
            Some(&re)
        ));
        // Invalid in .NET too -> None (the specified catch -> false),
        // never a panic on this path.
        assert!(build_window_exists_regex("(").is_none());
    }

    #[test]
    fn window_exists_in_titles_trims_and_invalid_regex_is_false() {
        // Regression: the macOS backend matched IF/WAIT window
        // existence with the GetHWndByCaption equals-or-Like
        // matcher (no Trim), so a caption with surrounding spaces
        // matched on Windows/Linux but never on macOS.
        let titles = ["Notepad", "Calculator"];
        assert!(window_exists_in_titles(titles, " Notepad ", false));
        assert!(window_exists_in_titles(titles, "note*", false));
        assert!(window_exists_in_titles(titles, "^note", true));
        assert!(!window_exists_in_titles(titles, "Other", false));
        // Invalid regex = false outright, even when a title
        // literally equals the pattern (no wildcard fallback).
        assert!(!window_exists_in_titles(["("], "(", true));
        assert!(!window_exists_in_titles([], "Notepad", false));
        // Blank caption (hand-edited file; the dialogs reject it)
        // matches nothing in either mode — the empty pattern is
        // an unanchored match against every titled window and a
        // spaces-only one matches any title containing spaces.
        for blank in ["", "   ", "\t"] {
            assert!(!window_exists_in_titles(titles, blank, false));
            assert!(!window_exists_in_titles(titles, blank, true));
        }
        // Explicit match-any spellings still match.
        assert!(window_exists_in_titles(titles, "*", false));
        assert!(window_exists_in_titles(titles, ".*", true));
    }

    #[test]
    fn window_exists_step_limit_abort_warns_through_sink() {
        // IF/WAIT FOR WINDOW with a catastrophic pattern: the
        // backtracking engines give up per title and report no
        // match. That used to log to stderr per title per poll
        // and never reach the GUI; the warned variant queues the
        // warn-once warning (identical key + message, so the host
        // gate dedupes across polls), result unchanged.
        let title = format!("{}b", "a".repeat(24));
        let warnings = std::cell::RefCell::new(Vec::new());
        let sink = |key: &str, msg: String| {
            warnings.borrow_mut().push((key.to_string(), msg));
        };
        let fancy_pat = r"^(a+)+\1$";
        for _ in 0..2 {
            assert!(!window_exists_in_titles_warned(
                [title.as_str()],
                fancy_pat,
                true,
                Some(&sink)
            ));
        }
        let balancing_pat = r"(?n)^(a+)+$";
        assert!(!window_exists_in_titles_warned(
            [title.as_str()],
            balancing_pat,
            true,
            Some(&sink)
        ));
        let seen = warnings.borrow();
        assert_eq!(seen.len(), 3, "warnings: {seen:?}");
        assert_eq!(seen[0].0, format!("regex-match-aborted:{fancy_pat}"));
        assert_eq!(seen[0], seen[1], "identical key+message dedupes");
        assert_eq!(seen[2].0, format!("regex-match-aborted:{balancing_pat}"));
    }

    #[test]
    fn window_exists_step_limit_pattern_with_zero_titles_does_not_warn() {
        // Same pinned verdict as the process-name scan: the
        // step limit is a property of (pattern, title), so
        // zero titles means no evaluation and no warning —
        // "window does not exist" is simply correct, and a
        // synthetic probe title could only false-warn (or
        // miss) depending on its shape. A benign real title
        // likewise evaluates without warning.
        let warnings = std::cell::RefCell::new(Vec::new());
        let sink = |key: &str, msg: String| {
            warnings.borrow_mut().push((key.to_string(), msg));
        };
        for pat in [r"^(a+)+\1$", r"(?n)^(a+)+$"] {
            assert!(!window_exists_in_titles_warned(
                std::iter::empty(),
                pat,
                true,
                Some(&sink)
            ));
            assert!(!window_exists_in_titles_warned(
                ["Notepad"],
                pat,
                true,
                Some(&sink)
            ));
        }
        assert!(
            warnings.borrow().is_empty(),
            "warnings: {:?}",
            warnings.borrow()
        );
    }

    #[test]
    fn integer_and_numeric_match_dotnet_try_parse() {
        // int.TryParse: whitespace/sign OK, no group separators, i32 range.
        assert!(is_integer(" 5 "));
        assert!(is_integer("-42"));
        assert!(is_integer("+7"));
        assert!(!is_integer("1,000"));
        assert!(!is_integer("3000000000"));
        assert!(!is_integer("5.0"));
        assert_eq!(parse_integer(" 5 "), Some(5));
        // Leading zeros never overflow in .NET, however long the run:
        // a zero-padded clipboard counter still parses.
        assert_eq!(parse_integer("00000000000000000000041"), Some(41));
        assert_eq!(
            parse_integer("-00000000000000000002147483648"),
            Some(-2147483648)
        );
        assert_eq!(parse_integer("00000000000000000000000"), Some(0));
        assert_eq!(parse_integer("0003000000000"), None);
        // double.TryParse (Float | AllowThousands): separators + whitespace.
        assert!(is_numeric("1,000"));
        assert!(is_numeric(" 5 "));
        assert!(is_numeric("1e3"));
        assert!(!is_numeric("abc"));
        assert_eq!(parse_numeric("1,000"), Some(1000.0));
        // f64::parse-only literals .NET rejects; mixed separators are
        // invalid under every culture (was 1.2345 before the guard).
        assert!(!is_numeric("inf"));
        assert!(!is_numeric("-inf"));
        assert!(!is_numeric("1.234,5"));
        assert!(is_numeric("Infinity"));
        assert_eq!(parse_numeric("1,234.5"), Some(1234.5));
    }

    /// `parse_numeric` is an en-US approximation of .NET Framework
    /// `double.TryParse` (`NumberStyles.Float | AllowThousands`,
    /// en-US-like invariant culture — internal notes AC34). These edges
    /// pin the CURRENT approximation so a culture or grammar change
    /// can't silently alter command parsing.
    #[test]
    fn parse_numeric_en_us_approximation_edges() {
        // ',' is the en-US GROUP separator and is stripped loosely —
        // "1,5" parses as 15, NOT 1.5 (a de-DE reader would see 1.5).
        // This is the documented approximation: the specified behaviour runs under
        // the machine's current culture, which for the reference was
        // en-US.
        assert_eq!(parse_numeric("1,5"), Some(15.0));
        assert_eq!(parse_numeric("1,000"), Some(1000.0));
        // '.' is the decimal point — "1.5" is 1.5, never grouped.
        assert_eq!(parse_numeric("1.5"), Some(1.5));
        // Mixed separators: '.' BEFORE ',' is invalid under every
        // culture ("1.234,5" would be 1234.5 in de-DE) — rejected.
        assert_eq!(parse_numeric("1.234,5"), None);
        // ',' BEFORE '.' is en-US-valid grouping ("1,234.5" -> 1234.5).
        assert_eq!(parse_numeric("1,234.5"), Some(1234.5));
        // Whitespace: AllowLeadingWhite/TrailingWhite in ParseNumber
        // skip only `IsWhite` (space, \t..=\r) — NBSP padding is junk,
        // unlike `char.IsWhiteSpace`/`String.Trim()`.
        assert_eq!(parse_numeric("  1.5  "), Some(1.5));
        assert_eq!(parse_numeric("\t-2.5\n"), Some(-2.5));
        assert_eq!(parse_numeric("\u{A0}1.5\u{A0}"), None);
        // Sign/exponent forms accepted by Float style.
        assert_eq!(parse_numeric("+1.5"), Some(1.5));
        assert_eq!(parse_numeric("-1.5e2"), Some(-150.0));
        assert_eq!(parse_numeric("1E3"), Some(1000.0));
        // Rust `f64::from_str` forms .NET rejects: "inf"/"infinity"
        // short forms are handled above; hex floats and underscores
        // are not accepted by either.
        assert_eq!(parse_numeric("0x10"), None);
        assert_eq!(parse_numeric("1_000"), None);
        // Bare "." / "," / sign-only are not numbers.
        assert_eq!(parse_numeric("."), None);
        assert_eq!(parse_numeric(","), None);
        assert_eq!(parse_numeric("-"), None);
        assert_eq!(parse_numeric(""), None);
        // Overflow -> .NET Framework returns FALSE (not Infinity);
        // underflow to 0.0 is accepted.
        assert_eq!(parse_numeric("1e999"), None);
        assert_eq!(parse_numeric("1e-999"), Some(0.0));
        // NaN/Infinity symbols match case-SENSITIVELY in .NET Framework
        // (`sTrim.Equals(symbol)`); case-insensitive matching is a
        // .NET Core 3.0+ change.
        assert_eq!(parse_numeric("nan"), None);
        assert_eq!(parse_numeric("NAN"), None);
        assert_eq!(parse_numeric("-INFINITY"), None);
    }

    /// .NET Framework `Number.ParseNumber` grammar (the `double.TryParse`
    /// / `int.TryParse` core): the group separator is only consumed once
    /// a digit has been seen and before the decimal point
    /// (`StateDigits && !StateDecimal`), the exponent is digits/sign
    /// only, leading/trailing white is `IsWhite` (0x20, 0x09..=0x0D —
    /// NOT Unicode whitespace like NBSP), and the NaN/Infinity symbols
    /// match case-sensitively (`sTrim.Equals(symbol)`).
    #[test]
    fn numeric_parse_dotnet_framework_grammar() {
        // Group separator before any digit: not consumed -> junk.
        assert_eq!(parse_numeric(",500"), None);
        assert_eq!(parse_numeric("-,500"), None);
        assert_eq!(parse_numeric("+.5,5"), None);
        // Group separator in/after the exponent: exponent is digits only.
        assert_eq!(parse_numeric("1e1,0"), None);
        assert_eq!(parse_numeric("1e+,5"), None);
        assert_eq!(parse_numeric("1,000e1,0"), None);
        // ...but .NET is loose once a digit precedes it, even with no
        // digit after: trailing/consecutive separators and one right
        // before the decimal point or exponent all parse.
        assert_eq!(parse_numeric("500,"), Some(500.0));
        assert_eq!(parse_numeric("1,,000"), Some(1000.0));
        assert_eq!(parse_numeric("1,.5"), Some(1.5));
        assert_eq!(parse_numeric("1,e3"), Some(1000.0));
        // IsWhite is ASCII-only: NBSP / em-space padding is junk, for
        // both the double and the int parse (INCREMENT CLIPBOARD and
        // clipboard REPEAT counts ride on `parse_integer`).
        assert_eq!(parse_numeric("\u{A0}1.5\u{A0}"), None);
        assert_eq!(parse_numeric("\u{2003}1.5"), None);
        assert_eq!(parse_integer("\u{A0}5\u{A0}"), None);
        assert_eq!(parse_integer("\u{2003}5"), None);
        assert_eq!(parse_integer("\t -42 \r\n"), Some(-42));
        // NaN/Infinity symbols are exact-case; "+Infinity" is not the
        // positive-infinity symbol either.
        assert!(parse_numeric("NaN").unwrap().is_nan());
        assert_eq!(parse_numeric("nan"), None);
        assert_eq!(parse_numeric("NAN"), None);
        assert_eq!(parse_numeric("Infinity"), Some(f64::INFINITY));
        assert_eq!(parse_numeric("-Infinity"), Some(f64::NEG_INFINITY));
        assert_eq!(parse_numeric("infinity"), None);
        assert_eq!(parse_numeric("+Infinity"), None);
        assert_eq!(parse_numeric("-INFINITY"), None);
        // ...but the symbol check trims with `String.Trim()` (Unicode),
        // so NBSP padding is fine around a symbol, unlike around digits.
        assert!(parse_numeric("\u{A0}NaN\u{A0}").unwrap().is_nan());
        assert_eq!(
            parse_numeric("\u{A0}-Infinity\u{A0}"),
            Some(f64::NEG_INFINITY)
        );
        // `TrailingZeros` compat: NULs after the number are allowed,
        // NULs anywhere else (or followed by more text) are not.
        assert_eq!(parse_numeric("1.5\0\0"), Some(1.5));
        assert_eq!(parse_integer("5 \0"), Some(5));
        assert_eq!(parse_numeric("1.5\0 "), None);
        assert_eq!(parse_integer("\0 5"), None);
    }

    #[test]
    fn numeric_negative_zero_and_long_mantissa_edges() {
        // "-0" is a signed zero: the sign survives the parse (and
        // an underflowing negative), while every comparison still
        // treats it as equal to +0 — so a GreaterThan condition
        // can never flip on the sign of a zero.
        for text in ["-0", "-0.0", "-0e10", "-1e-999"] {
            let v = parse_numeric(text).unwrap();
            assert_eq!(v, 0.0, "input {text:?}");
            assert!(v.is_sign_negative(), "input {text:?}");
            assert!(!(v > 0.0) && !(0.0 > v), "input {text:?}");
        }
        assert!(parse_numeric("0").unwrap().is_sign_positive());
        // A zero mantissa never overflows, however large the
        // exponent (even with a hundred exponent digits); a
        // nonzero mantissa at that exponent is the overflow case
        // `double.TryParse` reports as failure.
        assert_eq!(parse_numeric("0e999"), Some(0.0));
        assert_eq!(parse_numeric(&format!("0e{}", "9".repeat(100))), Some(0.0));
        assert_eq!(parse_numeric(&format!("1e{}", "9".repeat(100))), None);
        assert_eq!(parse_numeric(&format!("-1e{}", "9".repeat(100))), None);
        assert_eq!(parse_numeric(&format!("1e-{}", "9".repeat(100))), Some(0.0));
        // Signed NaN spellings are not the NaN symbol.
        assert_eq!(parse_numeric("-NaN"), None);
        assert_eq!(parse_numeric("+NaN"), None);

        // Mantissas far past 50 digits round to the nearest f64
        // (ties to even) instead of truncating: the exact halfway
        // value between 1.0 and the next f64 stays 1.0, a hair
        // below it stays 1.0, and a hair above it — decided only
        // by a digit past position 50 — rounds up one ulp.
        let halfway = "1.00000000000000011102230246251565404236316680908203125";
        assert_eq!(parse_numeric(halfway), Some(1.0));
        assert_eq!(
            parse_numeric("1.00000000000000011102230246251565404236316680908203124"),
            Some(1.0)
        );
        assert_eq!(
            parse_numeric(&format!("{halfway}00000000000000000001")),
            Some(1.0 + f64::EPSILON)
        );
        // Long mantissas with a compensating exponent, and pure
        // zero runs, parse by value — not by length.
        assert_eq!(
            parse_numeric(&format!("1{}e-60", "0".repeat(60))),
            Some(1.0)
        );
        assert_eq!(parse_numeric(&"0".repeat(400)), Some(0.0));
        assert!(parse_numeric(&format!("-{}", "0".repeat(400)))
            .unwrap()
            .is_sign_negative());
        assert_eq!(parse_numeric(&"9".repeat(400)), None);
        assert_eq!(parse_numeric(&format!("0.{}1", "0".repeat(400))), Some(0.0));

        // Integer parse: signed zero and long zero runs are 0,
        // a long nonzero run is a range failure, never a panic.
        assert_eq!(parse_integer("-0"), Some(0));
        assert_eq!(parse_integer(&format!("-{}", "0".repeat(200))), Some(0));
        assert_eq!(parse_integer(&"9".repeat(200)), None);
        assert_eq!(parse_integer(&format!("-{}", "9".repeat(200))), None);

        // Unsigned parse shares the grammar with the u32 range:
        // signed zero (any zero-run length) is 0, u32::MAX itself
        // parses even zero-padded past 50 digits, one past it and
        // any nonzero negative fail.
        assert_eq!(parse_unsigned_integer("-0"), Some(0));
        assert_eq!(
            parse_unsigned_integer(&format!("-{}", "0".repeat(200))),
            Some(0)
        );
        assert_eq!(parse_unsigned_integer("4294967295"), Some(u32::MAX));
        assert_eq!(
            parse_unsigned_integer(&format!("{}4294967295", "0".repeat(60))),
            Some(u32::MAX)
        );
        assert_eq!(parse_unsigned_integer("4294967296"), None);
        assert_eq!(parse_unsigned_integer("-1"), None);
        assert_eq!(parse_unsigned_integer(&"9".repeat(200)), None);
        assert_eq!(parse_unsigned_integer("\u{A0}5"), None);
        assert_eq!(parse_unsigned_integer("5\0"), Some(5));
    }

    /// The one numeric-up-down grammar shared by the GUI fields,
    /// the compiled runner and the terminal prompt
    /// (`decimal.Parse` / `NumberStyles.Number`, en-US pin). These
    /// pins moved here with the implementation when the UI crate's
    /// identical copy was deleted — a grammar change must land
    /// here once, not drift between hosts.
    #[test]
    fn updown_decimal_grammar_and_overflow() {
        // Past decimal.MaxValue (~7.9e28) the parse overflows and
        // the field keeps its old value: reject like other invalid
        // text instead of clamping a huge magnitude to the Maximum.
        assert_eq!(parse_updown_decimal(&"9".repeat(400)), None);
        assert_eq!(parse_updown_decimal(&format!("-{}", "9".repeat(400))), None);
        assert_eq!(parse_updown_decimal("100000000000000000000000000000"), None);
        // The bound is exact, not f64-rounded: MaxValue parses,
        // MaxValue+1 (the same f64) rejects; leading zeros, group
        // separators and a zero fraction don't change the bound,
        // any nonzero fraction digit past it overflows.
        assert!(parse_updown_decimal("79228162514264337593543950335").is_some());
        assert_eq!(parse_updown_decimal("79228162514264337593543950336"), None);
        assert_eq!(parse_updown_decimal("-79228162514264337593543950336"), None);
        assert!(parse_updown_decimal("00079228162514264337593543950335").is_some());
        assert!(parse_updown_decimal(
            "79,228,162,514,264,337,593,543,950,335.000000000000000000000000000000"
        )
        .is_some());
        assert_eq!(
            parse_updown_decimal("79228162514264337593543950335.000000000000000000000000000001"),
            None
        );
        assert_eq!(parse_updown_decimal(&"1".repeat(60)), None);
        assert_eq!(parse_updown_decimal("1,234.5"), Some(1234.5));

        // Group separator before any digit / after the point,
        // exponent, NaN/inf, parentheses and currency are junk.
        for bad in [
            ",500", "-,5", "+,5", ",.5", "1.234,5", "1e3", "NaN", "inf", "(5)", "$5",
        ] {
            assert_eq!(parse_updown_decimal(bad), None, "input {bad:?}");
        }
        // Separators after a digit (even doubled / trailing / right
        // before the point) parse.
        assert_eq!(parse_updown_decimal("500,"), Some(500.0));
        assert_eq!(parse_updown_decimal("1,,000"), Some(1000.0));
        assert_eq!(parse_updown_decimal("1,.5"), Some(1.5));
        // `AllowTrailingSign` is part of `NumberStyles.Number`; a
        // sign at both ends (or doubled) is junk.
        assert_eq!(parse_updown_decimal("5-"), Some(-5.0));
        assert_eq!(parse_updown_decimal("1,234.5-"), Some(-1234.5));
        assert_eq!(parse_updown_decimal("5+"), Some(5.0));
        for bad in ["-5-", "+5+", "-5+", "+", "-", "-+", "5--"] {
            assert_eq!(parse_updown_decimal(bad), None, "input {bad:?}");
        }
        // Only .NET white (space, \t..=\r) is trimmed; NBSP and
        // other Unicode spaces are junk, not padding. Non-ASCII
        // digits/signs stay junk under the en-US pin.
        assert_eq!(parse_updown_decimal(" \t-2.5\r\n"), Some(-2.5));
        assert_eq!(parse_updown_decimal("\u{A0}5\u{A0}"), None);
        assert_eq!(parse_updown_decimal("\u{2003}5"), None);
        assert_eq!(parse_updown_decimal("５"), None);
        assert_eq!(parse_updown_decimal("\u{2212}5"), None);
        // "-0" keeps its sign in the parsed value.
        for text in ["-0", "0-", "-0.0", "-0.000"] {
            let v = parse_updown_decimal(text).unwrap();
            assert_eq!(v, 0.0, "input {text:?}");
            assert!(v.is_sign_negative(), "input {text:?}");
        }

        // Integer read-back truncates toward zero and clamps into
        // the caller's range; invalid text stays `None` so each
        // host applies its own keep-previous/default rule.
        assert_eq!(parse_updown_int("2.9", 0, 100_000), Some(2));
        assert_eq!(parse_updown_int("-2.9", -100, 100), Some(-2));
        assert_eq!(parse_updown_int("1,000", 0, 100_000), Some(1_000));
        assert_eq!(parse_updown_int("9999999999", 0, 100_000), Some(100_000));
        assert_eq!(parse_updown_int("-5", 0, 100_000), Some(0));
        assert_eq!(parse_updown_int("abc", 0, 100_000), None);
        assert_eq!(parse_updown_int("", 0, 100_000), None);

        // Zero-is-a-value read-back (REPEAT prompt): negative and
        // fraction-to-zero reject instead of becoming the
        // deliberate 0; explicit 0, truncation and over-max clamp
        // keep working.
        for bad in ["-5", "-1", "0.5", "-0.5", "5-", "abc", ""] {
            assert_eq!(
                parse_updown_int_zero_is_value(bad, 100_000),
                None,
                "input {bad:?}"
            );
        }
        assert_eq!(parse_updown_int_zero_is_value("0", 100_000), Some(0));
        assert_eq!(parse_updown_int_zero_is_value("2.9", 100_000), Some(2));
        assert_eq!(
            parse_updown_int_zero_is_value("9999999999", 100_000),
            Some(100_000)
        );
    }

    #[test]
    fn vk_tables_roundtrip() {
        assert_eq!(key_name_by_vk(8), "Back");
        assert_eq!(key_name_by_vk(48), "D0");
        assert_eq!(key_name_by_vk(0), "none");
        assert_eq!(key_name_by_vk(999), "KeyCode999");
        assert_eq!(vk_by_key_name("D0"), 48);
        assert_eq!(vk_by_key_name("Return"), 13);
        assert_eq!(vk_by_key_name("Enter"), 13);
        assert_eq!(vk_by_key_name("KeyCode77"), 77);
        assert_eq!(vk_by_key_name("Bogus"), 0);
    }

    #[test]
    fn pause_execution_sleeps_and_honors_stop() {
        let start = Instant::now();
        pause_execution(40, 0, None);
        assert!(start.elapsed() >= Duration::from_millis(30));

        // <=2ms returns immediately.
        let start = Instant::now();
        pause_execution(2, 0, None);
        assert!(start.elapsed() < Duration::from_millis(50));

        // Randomized total still sleeps.
        pause_execution(20, 5, None);

        // Stopped host aborts a long delay quickly.
        let host = MockPlayback {
            stopped: AtomicBool::new(true),
        };
        let start = Instant::now();
        pause_execution(60_000, 0, Some(&host));
        assert!(start.elapsed() < Duration::from_millis(500));
    }

    /// Audit w4 §4.8 / T8: pin the <=50 ms stop-check latency. The C#
    /// `PauseExecution` sleeps the FULL remaining time in one
    /// `MsgWaitForMultipleObjects(QS_ALLINPUT)` call — abort latency is
    /// the rest of the delay — while this implementation slices into <=50 ms
    /// chunks checking `is_stopped` twice per slice (documented
    /// accepted divergence in `pause_execution`'s doc comment and
    /// playback.rs module docs; the specified `DoEvents` pump has no analogue
    /// because the playback worker never owned a UI message loop).
    /// Flip the stop flag mid-sleep and bound the observed latency.
    #[test]
    fn pause_execution_stop_latency_bounded_by_slice() {
        // FlipHost shares one AtomicBool between the sleeper's view and
        // the flipper thread (MockPlayback owns its flag privately).
        struct FlipHost {
            stopped: Arc<AtomicBool>,
        }
        impl PlaybackHost for FlipHost {
            fn is_stopped(&self) -> bool {
                self.stopped.load(Ordering::SeqCst)
            }
            fn pause_playback(&mut self) {}
            fn resume_playback(&mut self) {}
            fn stop_playback(&mut self) {}
            fn pause_play_wait_for_user(&mut self) {}
            fn resume_play_wait_for_user(&mut self) {}
        }
        let flag = Arc::new(AtomicBool::new(false));
        let flag2 = flag.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(120));
            flag2.store(true, Ordering::SeqCst);
        });
        let start = Instant::now();
        pause_execution(60_000, 0, Some(&FlipHost { stopped: flag }));
        let elapsed = start.elapsed();
        // Worst case is one full 50 ms slice past the flip; allow
        // generous scheduler slack but stay far under the remaining
        // ~59.8 s the specified single-sleep would have run.
        assert!(
            elapsed < Duration::from_millis(600),
            "stop observed after {elapsed:?} — slice granularity regressed"
        );
        assert!(
            elapsed >= Duration::from_millis(100),
            "returned before the flip at ~120 ms — slept through the flag"
        );
    }

    #[test]
    fn pause_execution_negative_randomize_reports_clear_error() {
        // `DELAY : 5 : 1 : -100` (hand-edited .mcr) reaches here with a
        // negative randomize span. The engine surfaces the panic as
        // "Error executing command 'DELAY': <message>", so the message
        // must name the actual problem instead of leaking the rand
        // crate's internal "cannot sample empty range".
        let payload = std::panic::catch_unwind(|| pause_execution(5, -100, None))
            .expect_err("negative randomize must error, not sleep or no-op");
        let message = payload
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| payload.downcast_ref::<String>().cloned())
            .unwrap_or_default();
        assert!(
            message.contains("randomize"),
            "error must name the randomize value, got: {message}"
        );
    }

    #[test]
    fn randomized_pause_ms_range_and_overflow() {
        // No randomize: base passes through untouched, incl. 0/negative
        // (pause_execution then returns immediately at <= 2 ms).
        assert_eq!(randomized_pause_ms(0, 0), 0);
        assert_eq!(randomized_pause_ms(-100, 0), -100);
        // Upper bound exclusive: a span of 1 can only draw 0.
        assert_eq!(randomized_pause_ms(100, 1), 100);
        for _ in 0..200 {
            let total = randomized_pause_ms(100, 50);
            assert!((100..150).contains(&total), "total {total} out of range");
        }
        // Overflow saturates instead of wrapping: the random draw is
        // never negative, so a huge base + huge span must stay huge —
        // wrapping made the total negative/small and the delay
        // returned immediately. Deterministic: any draw >= 0
        // saturates i32::MAX to itself.
        assert_eq!(randomized_pause_ms(i32::MAX, i32::MAX), i32::MAX);
        assert_eq!(randomized_pause_ms(i32::MAX, 1), i32::MAX);
        // A stopped host still interrupts the saturated total at once.
        let host = MockPlayback {
            stopped: AtomicBool::new(true),
        };
        let start = Instant::now();
        pause_execution(i32::MAX, i32::MAX, Some(&host));
        assert!(start.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn like_long_text_no_match_is_not_quadratic() {
        // A long window title / process name checked against a
        // star pattern with no match: retrying the glob scan at
        // every start position rescans the whole tail each time
        // (O(n^2) — 50k units is ~1.25e9 steps, seconds of frozen
        // playback polling), even though the pattern is tiny.
        let text = "a".repeat(50_000);
        let start = Instant::now();
        assert!(!like(&text, "*b"));
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "like() on 50k units took {:?}",
            start.elapsed()
        );
        // The matching and newline-restricted shapes still agree
        // with the unanchored definition: a match may start after
        // a newline, but `*`/`?` themselves never cross one —
        // only a literal newline in the pattern does.
        assert!(like(&format!("{text}b"), "*b"));
        assert!(like("\na", "*a"));
        assert!(like("a\nb", "*b"));
        assert!(!like("ab\ncd", "a*d"));
        assert!(like("ab\ncd", "a*\ncd"));
        assert!(!like("ab\ncd", "a?cd"));
    }

    #[test]
    fn like_matches_brute_force_definition() {
        // Reference definition: some start position where the
        // pattern matches a prefix, `*` = any run of non-newline
        // units, `?` = one non-newline unit, else literal.
        fn matches_prefix(pattern: &[char], text: &[char]) -> bool {
            match pattern.split_first() {
                None => true,
                Some(('*', rest)) => {
                    matches_prefix(rest, text)
                        || text
                            .split_first()
                            .is_some_and(|(&c, tail)| c != '\n' && matches_prefix(pattern, tail))
                }
                Some(('?', rest)) => text
                    .split_first()
                    .is_some_and(|(&c, tail)| c != '\n' && matches_prefix(rest, tail)),
                Some((&want, rest)) => text
                    .split_first()
                    .is_some_and(|(&c, tail)| c == want && matches_prefix(rest, tail)),
            }
        }
        fn brute(text: &str, pattern: &str) -> bool {
            let text: Vec<char> = text.chars().collect();
            let pattern: Vec<char> = pattern.chars().collect();
            (0..=text.len()).any(|start| matches_prefix(&pattern, &text[start..]))
        }
        // Deterministic pseudo-random small cases over the
        // alphabet that exercises stars, `?` and newlines.
        let mut state = 0x2545_F491_4F6C_DD1Du64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for case in 0..2_000 {
            let text: String = (0..next() % 11)
                .map(|_| ['a', 'b', '\n', '*'][(next() % 4) as usize])
                .collect();
            let pattern: String = (0..next() % 8)
                .map(|_| ['a', 'b', '\n', '*', '?'][(next() % 5) as usize])
                .collect();
            assert_eq!(
                like(&text, &pattern),
                brute(&text, &pattern),
                "case {case}: text {text:?} pattern {pattern:?}"
            );
        }
    }

    #[test]
    fn escape_unescape_roundtrip() {
        assert_eq!(escape_text("a\nb\r\nc : d"), "a{#crlf#}b{#crlf#}c :: d");
        assert_eq!(unescape_text("a{#crlf#}b :: c"), "a\r\nb : c");
        // Serialize -> parse -> serialize is a fixed point after
        // the first cycle for every shape, including the
        // overlapping-separator and literal-escape spellings the
        // dialogs refuse up front: a reloaded command re-saves
        // byte-identically instead of drifting on every save.
        for text in [
            "",
            "plain",
            "a : b",
            "a :: b",
            "a : : b",
            "a{#crlf#}b",
            "line1\r\nline2\nline3",
            " : ",
            " :: ",
            "trailing :",
            "http://example.test:8080/a : b",
            "12:30:45",
            "emoji 😀 : text",
        ] {
            let once = escape_text(&unescape_text(&escape_text(text)));
            let twice = escape_text(&unescape_text(&once));
            assert_eq!(once, twice, "text {text:?}");
        }
    }

    #[test]
    fn parse_integer_i32_boundaries_and_junk() {
        // Exact i32 bounds parse; one past either end is a range
        // failure, never a wrap or a panic.
        assert_eq!(parse_integer("2147483647"), Some(i64::from(i32::MAX)));
        assert_eq!(parse_integer("-2147483648"), Some(i64::from(i32::MIN)));
        assert_eq!(parse_integer("2147483648"), None);
        assert_eq!(parse_integer("-2147483649"), None);
        assert_eq!(parse_integer("+2147483647"), Some(i64::from(i32::MAX)));
        // Empty / whitespace-only / sign-only / interior junk,
        // interior NUL and non-ASCII digits or signs are junk;
        // only trailing NULs are tolerated (pinned above).
        for bad in [
            "",
            " ",
            "\t\r\n",
            "+",
            "-",
            "+ 5",
            "- 5",
            "5 5",
            "5\0x",
            "5\0 5",
            "\0",
            "５",
            "\u{2212}5",
            "0x10",
            "1_000",
            "5.0",
            "5,000",
        ] {
            assert_eq!(parse_integer(bad), None, "input {bad:?}");
            assert!(!is_integer(bad), "input {bad:?}");
        }
    }

    #[test]
    fn parse_integer_saturating_clamps_magnitude_only() {
        // In-range values are exact, including past the i32 range,
        // with the same sign / padding / leading-zero grammar.
        assert_eq!(parse_integer_saturating("2147483648"), Some(2147483648));
        assert_eq!(parse_integer_saturating("-2147483649"), Some(-2147483649));
        assert_eq!(parse_integer_saturating(" +00042 "), Some(42));
        assert_eq!(parse_integer_saturating("\t-0\r\n"), Some(0));
        assert_eq!(
            parse_integer_saturating(&format!("{}41", "0".repeat(60))),
            Some(41)
        );
        assert_eq!(
            parse_integer_saturating("9223372036854775807"),
            Some(i64::MAX)
        );
        assert_eq!(
            parse_integer_saturating("-9223372036854775808"),
            Some(i64::MIN)
        );
        // Past either i64 bound the magnitude saturates; the value
        // is never wrapped, truncated, or read as 0.
        assert_eq!(
            parse_integer_saturating("9223372036854775808"),
            Some(i64::MAX)
        );
        assert_eq!(
            parse_integer_saturating("-9223372036854775809"),
            Some(i64::MIN)
        );
        assert_eq!(
            parse_integer_saturating("99999999999999999999"),
            Some(i64::MAX)
        );
        assert_eq!(
            parse_integer_saturating(&format!("-{}", "9".repeat(60))),
            Some(i64::MIN)
        );
        // Malformed spellings still fail, exactly like parse_integer.
        for bad in ["", " ", "+", "-", "++5", "+ 5", "5.0", "1e3", "abc"] {
            assert_eq!(parse_integer_saturating(bad), None, "input {bad:?}");
        }
        assert_eq!(parse_integer_saturating("\u{A0}5"), None);
    }
}
