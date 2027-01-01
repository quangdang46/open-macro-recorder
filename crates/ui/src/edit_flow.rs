//! Insert/Edit command orchestration + undo — implementation of the
//! the specification command-list flows (`InsertCommand`, `EditSelected`,
//! `UndoEngine`, `DeleteSelected`, `MoveSelected`, `OnPaste`, file ops,
//! play specials) onto [`MacroCommandsCollection`].
//!
//! This module is the testable orchestration layer: it owns the command
//! collection, selection, undo/redo stacks, file path, dirty flag and all
//! dispatch decisions. Anything needing the OS (file pickers, the clipboard,
//! playback/recording engines, Slint dialogs) is returned as a
//! [`MenuOutcome`] for the app shell to perform; the shell then calls back
//! into the matching `AppState` method (`open_file`, `save_file`,
//! `confirm_dialog`, `finish_recording`, ...).
//!
//! spec-faithful quirks preserved:
//! - Undo is fine-grained add/delete tracking via serialized `.mcr` text
//!, NOT whole-document snapshots. Undo of an add
//!   deletes the commands; undo of a delete re-inserts the logged rows.
//!   Every content mutator recomputes `dirty` against the last
//!   saved/loaded content (the specified asymmetries — undo-of-add and
//!   bulk delay/coordinate edits never marking dirty — silently
//!   dropped the prompt for real changes; deliberate deviation).
//!   Restoring the exact saved content by any path (undo, delete of a
//!   pasted row, move back, edit back, bulk edit back) reads clean.
//! - Insert opens the per-type editor immediately: Cancel removes the row
//!   and restores the previous dirty flag; OK selects the new row and logs
//!   an `AddCommands` undo entry. Plain edit never logs undo.
//! - The 9 non-editable command types (`CommandEdit.NonEditable`) insert
//!   raw — no dialog, but still select + undo-log like an OK'd insert.
//! - `RefreshGrid` clears the ListView selection on whole-list
//!   rebuilds (new/open/record-adopt); delete shifts the surviving
//!   selection, paste/insert/move re-select explicitly, and
//!   undo/redo re-select the rows they bring back (anchor/focus on
//!   the first restored row) so the next edit acts on them.
//! - Bulk delay/coordinate edits ARE undoable as one step (a
//!   no-change bulk edit logs nothing and keeps a pending redo).
//! - Move up/down and drag-drop reorders ARE undoable and set
//!   `_dirty` (deliberate deviation: a silent, unlogged reorder
//!   was discarded on close and Ctrl+Z undid an earlier edit).
//! - Paste joins the clipboard text with `"\r\n"` per command on copy and
//!   parses each trimmed line with `CreateFromCommandString`.
//! - `AddRecent`'s MoveToTop SWAPS slots 0 and idx (settings_store port).

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use openrecorder_engine::clipboard;
use openrecorder_engine::collection::{FileMacroParser, MacroCommandsCollection};
use openrecorder_engine::command::{
    simple_fold_char, CommandKind, EditDialogFields, MacroCommand, SharedCommand,
};
use openrecorder_engine::commands::flow::{
    CommentCommand, GotoCommand, LabelCommand, PlayMacroCommand,
};
use openrecorder_engine::commands::input::{
    ClearClipboardCommand, DelayCommand, IncrementClipboardCommand, KeyboardCommand, MouseCommand,
    PasteCommand, SetClipboardCommand, TypeDateCommand, TypeEnvironmentCommand, TypeTextCommand,
};
use openrecorder_engine::commands::misc::{
    CloseWindowCommand, CopyFileCommand, DeleteFileCommand, FileOpenCommand, FindImageCommand,
    FindPixelCommand, MessageBoxCommand, MoveWindowCommand, RasCommand, RunCSharpCommand,
    ShutdownCommand, SwitchToWindowCommand, UrlCommand,
};
use openrecorder_engine::commands_if::{
    IfClipboardCommand, IfCurIterCommand, IfFileExistsCommand, IfImageCommand, IfMessageCommand,
    IfPixelColorCommand, IfPixelFoundCommand, IfProcessExistsCommand, IfWindowExistsCommand,
    IfWindowInFocusCommand,
};
use openrecorder_engine::commands_wait::{
    RepeatCommand, WaitForCursorCommand, WaitForProcessCommand, WaitForUserCommand,
    WaitForWindowCommand,
};
use openrecorder_engine::mcr;
use openrecorder_engine::primitives::{ClipboardCompareType, MouseEventCodes, Rect};
use openrecorder_engine::recording::{merge_recorded, RecordMergeMode};
use openrecorder_engine::settings::Settings;
use openrecorder_engine::settings_store;
use openrecorder_engine::HotkeyModifiers;
use openrecorder_engine::{ClipboardTextRead, PlatformHost};

use crate::command_list::{
    click_selection, indent_apply_insert_rule, indent_note_clear, indent_note_insert,
    indent_note_move, indent_note_move_many, indent_note_move_selected, indent_note_remove,
    indent_note_remove_indices, indent_note_remove_range, indent_note_replace,
    indent_note_set_many, indent_redraw_from, indent_snapshot, marquee_selection,
    single_line_detail,
};

// ---------------------------------------------------------------------------
// Dialog dispatch
// ---------------------------------------------------------------------------

/// The Slint edit-dialog component to instantiate for a command — one
/// variant per `Edit*Form` in `ui/dialogs/`. The app shell maps each
/// variant to its generated component (`crate::EditMouseForm`, ...).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DialogKind {
    EditMouse,
    EditKeyboard,
    EditDelay,
    EditWaitForWindow,
    EditWaitForUser,
    EditWaitProcess,
    EditFileOpen,
    EditCopyFile,
    EditDelFile,
    EditIfFileExists,
    EditCloseWindow,
    EditSwitchToWindow,
    EditMoveWnd,
    EditIfWindowExists,
    EditIfWndInFocus,
    EditIfProcess,
    EditSetClip,
    EditIncrClip,
    EditTypeText,
    EditTypeDate,
    EditTypeEnvir,
    EditFindPixel,
    EditIfPixel,
    EditIfPixelFound,
    EditFindImage,
    EditIfImage,
    EditIfMessage,
    EditIfClip,
    EditIfCurIter,
    EditRepeat,
    EditGoto,
    EditLabel,
    EditComment,
    EditShutdown,
    EditRas,
    EditMessageBox,
    EditURL,
    EditPlayMacro,
    EditCSharp,
}

/// `CommandEdit.NonEditable` — the 9 types that never show a dialog
/// (BREAKPOINT, CLEAR CLIPBOARD, ELSE, END IF, END REPEAT, EXIT LOOP,
/// PASTE, PAUSE PLAYBACK, WAIT FOR CURSOR). Everything else with a
/// registered `Edit*Form` maps to a [`DialogKind`]; unknown command names
/// fall through to the specified PropertyGrid (unreachable in practice — every
/// shipped command is covered) and return `None` here.
pub fn dialog_kind_for_name(command_name: &str) -> Option<DialogKind> {
    Some(match command_name {
        "MOUSE" => DialogKind::EditMouse,
        "KEYBOARD" => DialogKind::EditKeyboard,
        "DELAY" => DialogKind::EditDelay,
        "WAIT FOR WINDOW" => DialogKind::EditWaitForWindow,
        "WAIT FOR USER" => DialogKind::EditWaitForUser,
        "WAIT FOR PROCESS" => DialogKind::EditWaitProcess,
        "OPEN FILE" => DialogKind::EditFileOpen,
        "COPY FILE" => DialogKind::EditCopyFile,
        "DELETE FILE" => DialogKind::EditDelFile,
        "IF FILE EXISTS" => DialogKind::EditIfFileExists,
        "CLOSE WINDOW" => DialogKind::EditCloseWindow,
        "SWITCH TO WINDOW" => DialogKind::EditSwitchToWindow,
        "MOVE WINDOW" => DialogKind::EditMoveWnd,
        "IF WINDOW EXISTS" => DialogKind::EditIfWindowExists,
        "IF WINDOW IN FOCUS" => DialogKind::EditIfWndInFocus,
        "IF PROCESS EXISTS" => DialogKind::EditIfProcess,
        "SET CLIPBOARD" => DialogKind::EditSetClip,
        "INCREMENT CLIPBOARD" => DialogKind::EditIncrClip,
        "TYPE TEXT" => DialogKind::EditTypeText,
        "TYPE DATE" => DialogKind::EditTypeDate,
        "TYPE ENVIRONMENT" => DialogKind::EditTypeEnvir,
        "FIND PIXEL" => DialogKind::EditFindPixel,
        "IF PIXEL COLOR EQUALS" => DialogKind::EditIfPixel,
        "IF PIXEL FOUND" => DialogKind::EditIfPixelFound,
        "FIND IMAGE" => DialogKind::EditFindImage,
        "IF IMAGE" => DialogKind::EditIfImage,
        "IF MESSAGE" => DialogKind::EditIfMessage,
        "IF CLIPBOARD EQUALS" => DialogKind::EditIfClip,
        "IF ITERATION EQUALS" => DialogKind::EditIfCurIter,
        "REPEAT" => DialogKind::EditRepeat,
        "GOTO" => DialogKind::EditGoto,
        "LABEL" => DialogKind::EditLabel,
        "COMMENT" => DialogKind::EditComment,
        "SHUTDOWN" => DialogKind::EditShutdown,
        "DIAL-UP/VPN" => DialogKind::EditRas,
        "MESSAGE BOX" => DialogKind::EditMessageBox,
        "OPEN URL" => DialogKind::EditURL,
        "PLAY MACRO" => DialogKind::EditPlayMacro,
        "RUN CSHARP" => DialogKind::EditCSharp,
        // NonEditable set + anything unregistered (C# PropertyGrid
        // fallback — currently unreachable).
        _ => return None,
    })
}

// ---------------------------------------------------------------------------
// Insert factories (MainForm.GetViewInsertSpec `() => new XCommand()`)
// ---------------------------------------------------------------------------

fn shared<C: MacroCommand + 'static>(cmd: C) -> SharedCommand {
    Arc::new(Mutex::new(cmd))
}

/// Build the default command for an `insert_spec`/`insert-command` action
/// id — the `() => new XCommand()` factories of `GetViewInsertSpec`.
/// Verbatim-string ids (`ENDIF`, `ELSE`, ...) go through
/// `MacroCommand.CreateFromCommandString` and are handled by the caller.
/// `ImportMacro` is not a command — the caller routes it to a file picker.
fn default_command(action_id: &str) -> Option<SharedCommand> {
    Some(match action_id {
        "MouseCommand" => shared(MouseCommand::default()),
        "KeyboardCommand" => shared(KeyboardCommand::default()),
        "DelayCommand" => shared(DelayCommand {
            pause_in_milliseconds: 0,
            randomize: false,
            randomize_milliseconds: 0,
        }),
        "WaitForWindowCommand" => shared(WaitForWindowCommand::new()),
        "WaitForUserCommand" => shared(WaitForUserCommand::new()),
        "WaitForProcessCommand" => shared(WaitForProcessCommand::new()),
        "WaitForCursorCommand" => shared(WaitForCursorCommand::new()),
        "FileOpenCommand" => shared(FileOpenCommand {
            filename: String::new(),
            arguments: String::new(),
            run_as_administrator: false,
        }),
        "CopyFileCommand" => shared(CopyFileCommand {
            from_filename: String::new(),
            to_filename: String::new(),
        }),
        "DeleteFileCommand" => shared(DeleteFileCommand {
            filename: String::new(),
        }),
        "IfFileExistsCommand" => shared(IfFileExistsCommand {
            filename: String::new(),
        }),
        "CloseWindowCommand" => shared(CloseWindowCommand {
            window_caption: String::new(),
            treat_as_regex: false,
        }),
        "SwitchToWindowCommand" => shared(SwitchToWindowCommand {
            window_caption: String::new(),
            treat_as_regex: false,
        }),
        // Prefill an 800x600 size at 0,0, not Rect::EMPTY: the
        // dialog rejects a typed zero width/height in the Normal
        // state, but its stored-size preservation (for a
        // non-positive size loaded from a file) let an untouched
        // OK on a fresh insert silently keep 0x0, which playback
        // clamps to a 1x1 window.
        "MoveWindowCommand" => shared(MoveWindowCommand {
            window_caption: String::new(),
            treat_as_regex: false,
            state: 0,
            rect: Rect::new(0, 0, 800, 600),
        }),
        "IfWindowExistsCommand" => shared(IfWindowExistsCommand {
            window_name: String::new(),
            treat_as_regex: false,
        }),
        "IfWindowInFocusCommand" => shared(IfWindowInFocusCommand {
            window_name: String::new(),
            treat_as_regex: false,
        }),
        "ClearClipboardCommand" => shared(ClearClipboardCommand),
        "SetClipboardCommand" => shared(SetClipboardCommand::new("")),
        // Prefill 1, not the ctor's 0: the dialog rejects a typed
        // 0, but its stored-zero preservation (for a 0 loaded
        // from a file) let an untouched OK on a fresh insert
        // silently create that no-op value.
        "IncrementClpbrdCommand" => shared(IncrementClipboardCommand { value: 1 }),
        // Prefill EMPTY mode, not Equals with blank text: the
        // dialog rejects blank compared text outside EMPTY mode,
        // but its stored-empty preservation (for an empty text
        // loaded from a file in another mode) let an untouched
        // OK on a fresh insert silently create that blank-Equals
        // combination.
        "IfClipboardCommand" => shared(IfClipboardCommand {
            compared_text: String::new(),
            contains: false,
            not_equals: false,
            compare_type: ClipboardCompareType::Empty,
        }),
        "PasteCommand" => shared(PasteCommand),
        "TypeTextCommand" => shared(TypeTextCommand {
            text: String::new(),
        }),
        "TypeDateCommand" => shared(TypeDateCommand::default()),
        "TypeEnvirVar" => shared(TypeEnvironmentCommand {
            var_name: String::new(),
        }),
        "FindPixelCommand" => shared(FindPixelCommand {
            color: 0,
            foreground_window_only: false,
            search_in_rect: false,
            rectangle_to_search_in: Rect::EMPTY,
        }),
        "IfPixelColorCommand" => shared(IfPixelColorCommand {
            relative_coordinates: false,
            x: 0,
            y: 0,
            color: 0,
            not_equals: false,
        }),
        "IfPixelFoundCommand" => shared(IfPixelFoundCommand {
            color: 0,
            foreground_window_only: false,
            search_in_rect: false,
            rectangle_to_search_in: Rect::EMPTY,
        }),
        "FindImageCommand" => shared(FindImageCommand::default()),
        "IfImageCommand" => shared(IfImageCommand {
            image_bytes: None,
            position_mouse_to_img: false,
            similarity: 0,
            not_found: false,
            search_region: None,
        }),
        "ShutdownCommand" => shared(ShutdownCommand::default()),
        "RASCommand" => shared(RasCommand {
            connection_name: String::new(),
        }),
        "MessageBoxCommand" => shared(MessageBoxCommand {
            message_text: String::new(),
        }),
        "URLCommand" => shared(UrlCommand { url: String::new() }),
        "PlayMacroCommand" => shared(PlayMacroCommand {
            filename: String::new(),
        }),
        "RunCSharpCommand" => shared(RunCSharpCommand::default()),
        "IfMessageCommand" => shared(IfMessageCommand {
            message_text: String::new(),
        }),
        "IfProcessExistsCommand" => shared(IfProcessExistsCommand {
            process_name: String::new(),
            treat_as_regex: false,
        }),
        // `IfCurIterCommand() { IterationNumber = 1; MOD = false; }`.
        "IfCurIterCommand" => shared(IfCurIterCommand {
            iteration_number: 1,
            mod_flag: false,
        }),
        // Prefill a count of 1, not the ctor's 0, for the same
        // reason as INCREMENT CLIPBOARD above: an untouched OK
        // on a fresh insert must not create the zero-iteration
        // loop the dialog's validation refuses when typed.
        "RepeatCommand" => shared({
            let mut cmd = RepeatCommand::new();
            cmd.repeat_count = 1;
            cmd
        }),
        "LabelCommand" => shared(LabelCommand {
            label_name: String::new(),
        }),
        "GotoCommand" => shared(GotoCommand {
            label_name: String::new(),
        }),
        "CommentCommand" => shared(CommentCommand {
            text: String::new(),
        }),
        _ => return None,
    })
}

/// Fresh default row for a command name — the insert factories
/// above keyed by the name a row reports instead of the insert
/// action id. Used to clone a snapshot row whose own line does
/// not parse back (see `AppState::clone_snapshot_row`): the
/// logged field snapshot is applied over the default, so only
/// types with an edit-dialog field snapshot need an entry; the
/// fieldless types parse back from their bare keyword line.
fn default_command_for_name(command_name: &str) -> Option<SharedCommand> {
    default_command(match command_name {
        "MOUSE" => "MouseCommand",
        "KEYBOARD" => "KeyboardCommand",
        "DELAY" => "DelayCommand",
        "WAIT FOR WINDOW" => "WaitForWindowCommand",
        "WAIT FOR USER" => "WaitForUserCommand",
        "WAIT FOR PROCESS" => "WaitForProcessCommand",
        "OPEN FILE" => "FileOpenCommand",
        "COPY FILE" => "CopyFileCommand",
        "DELETE FILE" => "DeleteFileCommand",
        "IF FILE EXISTS" => "IfFileExistsCommand",
        "CLOSE WINDOW" => "CloseWindowCommand",
        "SWITCH TO WINDOW" => "SwitchToWindowCommand",
        "MOVE WINDOW" => "MoveWindowCommand",
        "IF WINDOW EXISTS" => "IfWindowExistsCommand",
        "IF WINDOW IN FOCUS" => "IfWindowInFocusCommand",
        "IF PROCESS EXISTS" => "IfProcessExistsCommand",
        "SET CLIPBOARD" => "SetClipboardCommand",
        "INCREMENT CLIPBOARD" => "IncrementClpbrdCommand",
        "TYPE TEXT" => "TypeTextCommand",
        "TYPE DATE" => "TypeDateCommand",
        "TYPE ENVIRONMENT" => "TypeEnvirVar",
        "FIND PIXEL" => "FindPixelCommand",
        "IF PIXEL COLOR EQUALS" => "IfPixelColorCommand",
        "IF PIXEL FOUND" => "IfPixelFoundCommand",
        "FIND IMAGE" => "FindImageCommand",
        "IF IMAGE" => "IfImageCommand",
        "IF MESSAGE" => "IfMessageCommand",
        "IF CLIPBOARD EQUALS" => "IfClipboardCommand",
        "IF ITERATION EQUALS" => "IfCurIterCommand",
        "REPEAT" => "RepeatCommand",
        "GOTO" => "GotoCommand",
        "LABEL" => "LabelCommand",
        "COMMENT" => "CommentCommand",
        "SHUTDOWN" => "ShutdownCommand",
        "DIAL-UP/VPN" => "RASCommand",
        "MESSAGE BOX" => "MessageBoxCommand",
        "OPEN URL" => "URLCommand",
        "PLAY MACRO" => "PlayMacroCommand",
        "RUN CSHARP" => "RunCSharpCommand",
        _ => return None,
    })
}

/// Action ids that are verbatim `.mcr` command strings rather than class
/// names — `MacroCommand.CreateFromCommandString("ENDIF")` etc.
fn verbatim_command(action_id: &str) -> Option<SharedCommand> {
    if !matches!(
        action_id,
        "ENDIF" | "ELSE" | "ENDREPEAT" | "EXIT LOOP" | "BREAKPOINT" | "PAUSE PLAYBACK"
    ) {
        return None;
    }
    mcr::parse_multiline(action_id).ok().and_then(|mut v| {
        if v.len() == 1 {
            Some(v.remove(0))
        } else {
            None
        }
    })
}

// ---------------------------------------------------------------------------
// Undo engine
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum UndoActionKind {
    /// Commands were added — undo deletes them, redo re-inserts.
    AddCommands,
    /// Commands were deleted — undo re-inserts, redo deletes.
    DeleteCommands,
    /// Commands replaced a deleted selection in one user action
    /// (paste over a multi-selection) — undo removes the added
    /// commands and restores the deleted ones at their original
    /// positions, redo replays both halves. One entry, so one
    /// undo restores the exact prior document.
    ReplaceCommands,
    /// Rows were reordered in place (Move up/down, drag-drop) —
    /// undo returns each moved row to its original index, redo
    /// re-applies the post-move indices. Deliberate deviation: a
    /// reorder used to log nothing and leave `_dirty` clear, so
    /// closing discarded it with no save prompt and Ctrl+Z skipped
    /// past it to undo (delete) an earlier edit instead.
    MoveCommands,
    /// Rows were edited in place in bulk (bulk delay reset /
    /// coordinate shift) — undo restores each row's pre-edit
    /// serialization, redo re-applies the post-edit one.
    /// Deliberate deviation, same rationale as
    /// [`UndoActionKind::MoveCommands`]: a bulk edit used to log
    /// nothing, so Ctrl+Z skipped past it and undid (deleted) an
    /// earlier insert, and a pending redo survived the edit and
    /// could remove a row the user had just bulk-edited.
    EditCommands,
}

/// The deleted half of a [`UndoActionKind::ReplaceCommands`] entry:
/// the rows a paste removed, with the position each occupied, so
/// undo can restore a non-contiguous selection exactly instead of
/// re-inserting the rows as one block.
#[derive(Clone)]
pub struct ReplacedRows {
    /// Original index of each deleted row, ascending, parallel to
    /// the payload lines in `commands_str`.
    pub indices: Vec<usize>,
    /// Serialized deleted rows (`"\n"`-joined, like a delete entry).
    pub commands_str: String,
    /// Identity of the deleted rows — after an undo, the fresh
    /// rows it restored (redo removes exactly those).
    pub rows: Vec<Weak<Mutex<dyn MacroCommand>>>,
    /// Edit-dialog field snapshot of each deleted row, parallel
    /// to the payload lines — see [`UndoAction::row_fields`].
    pub fields: Vec<Option<EditDialogFields>>,
    /// Strong snapshot of the deleted row objects themselves,
    /// parallel to the payload lines — see
    /// [`UndoAction::row_snapshot`].
    pub snapshot: Vec<SharedCommand>,
}

/// Stored indent of one row a reorder affected, before and after
/// the move. A move up/down re-inserts the swapped neighbour as a
/// fresh list item, resetting its stored indent to 0, so undo
/// cannot reconstruct the original from the post-move state —
/// both values are recorded per affected row (moved rows plus
/// the swapped neighbour) and restored by identity.
#[derive(Clone)]
pub struct MoveIndent {
    pub row: Weak<Mutex<dyn MacroCommand>>,
    pub before: i32,
    pub after: i32,
}

/// One logged undo step (`UndoEngine.Action`).
#[derive(Clone)]
pub struct UndoAction {
    pub kind: UndoActionKind,
    pub index: usize,
    /// Serialized `.mcr` payload: `SerializeCommands` (trailing `\n` per
    /// command) for adds, `"\n"`-joined `ToString()` for deletes — exactly
    /// like the specified `CommandsStr`.
    pub commands_str: String,
    /// Identity of the live rows this action added (or, for a delete,
    /// the rows most recently restored by its undo). The specified
    /// `UndoDeleteAt` removes by position, so an edit-dialog change
    /// to an added row does not stop undo removing it; matching the
    /// payload text alone no-ops after such an edit and redo then
    /// duplicates the row. Weak refs: rows that left the document
    /// (record Replace, file load) simply don't resolve, keeping the
    /// removal a no-op instead of deleting an innocent neighbour.
    /// Empty when the caller has no live rows (empty parse/recording)
    /// — removal then falls back to payload matching.
    pub rows: Vec<Weak<Mutex<dyn MacroCommand>>>,
    /// Original index of each deleted row, ascending, parallel to
    /// the payload lines — [`UndoActionKind::DeleteCommands`] only,
    /// empty for adds. A delete selection need not be contiguous
    /// (e.g. only the IF and END IF rows), so undo must restore
    /// each row at its own index; re-inserting the payload as one
    /// block at `index` would strand the rows between them
    /// outside their structure. Empty (entries logged without
    /// positions) falls back to the block insert at `index`.
    pub indices: Vec<usize>,
    /// Deleted half for [`UndoActionKind::ReplaceCommands`];
    /// `None` for plain add/delete entries.
    pub replaced: Option<ReplacedRows>,
    /// Post-move index of each row in `rows`, parallel to
    /// `indices` (the pre-move indices) —
    /// [`UndoActionKind::MoveCommands`] only, empty otherwise.
    /// `rows` holds the moved rows' identities in pre-move order.
    pub move_to: Vec<usize>,
    /// Pre/post stored indents of every row the reorder affected
    /// — [`UndoActionKind::MoveCommands`] only, empty otherwise.
    pub move_indents: Vec<MoveIndent>,
    /// Post-edit serialization of the edited rows (`"\n"`-joined,
    /// parallel to `rows`; `commands_str` holds the pre-edit
    /// side) — [`UndoActionKind::EditCommands`] only, empty
    /// otherwise.
    pub edit_after: String,
    /// Edit-dialog field snapshot of each payload row, parallel
    /// to `rows` — add/delete/replace entries. The serialized
    /// payload alone does not round-trip every editor state:
    /// `to_line()` omits a DELAY's dormant randomize tail when
    /// randomize is off, and the parser normalizes a non-wheel
    /// MOUSE row's wheel delta to 0, so restoring from the
    /// payload text alone silently rewrote those rows. The
    /// snapshot is applied over the restored rows so they
    /// return exactly as logged.
    /// `None` for rows with no edit-dialog fields.
    pub row_fields: Vec<Option<EditDialogFields>>,
    /// Strong snapshot of the payload row objects themselves,
    /// parallel to `rows` — add/delete/replace entries. Neither
    /// the serialized payload nor the field snapshot above
    /// round-trips every row: rows with no edit-dialog fields
    /// (ELSE, ENDIF, BREAKPOINT, ...) have no field snapshot,
    /// so a neighbouring payload line that spans lines (a raw
    /// filename containing a newline) shifts their slots and
    /// invents rows; and a dormant field the dialog apply guard
    /// skips (a WAIT FOR USER chord kept while waiting for any
    /// input — the parser does not read it back either) is lost
    /// even though the snapshot carries it. Restoring the exact
    /// objects closes both: the field snapshot is still applied
    /// over them first, so a mutation while the row was out of
    /// the document (playback writing a prompted clipboard
    /// value) does not ride back in, while guard-skipped dormant
    /// state stays as logged. A snapshot row already in the
    /// document (the entry no longer describes it), or repeated
    /// inside the snapshot itself, is cloned slot-for-slot
    /// instead of restored as the exact object, so two rows
    /// never alias one command. The snapshot is the row-count
    /// authority at restore time: a field snapshot of a
    /// different length (no constructor produces one — both are
    /// derived from the same rows) applies only to the slots it
    /// covers, and an empty snapshot restores nothing rather
    /// than re-parsing the payload, whose joined lines cannot
    /// distinguish a raw operand spanning lines from extra
    /// rows.
    pub row_snapshot: Vec<SharedCommand>,
    /// Pre/post-edit field snapshots of the edited rows,
    /// parallel to `rows` — [`UndoActionKind::EditCommands`]
    /// only, empty otherwise. Bulk edits only touch DELAY/MOUSE
    /// rows, whose dialog fields are their complete state, so
    /// undo/redo apply the snapshot to the live row in place
    /// instead of swapping in a re-parsed row (which lost the
    /// dormant fields above).
    pub edit_before_fields: Vec<Option<EditDialogFields>>,
    pub edit_after_fields: Vec<Option<EditDialogFields>>,
}

/// History caps for `UndoEngine`. Entries are fine-grained (only the
/// affected rows, serialized), so a typical insert/delete entry is tens
/// to hundreds of bytes and 200 entries — in line with common editor
/// defaults — is far more history than a session normally walks back.
/// The entry count alone does not bound memory, though: a bulk
/// delete/paste/record entry serializes every affected row, and an
/// image command's line carries its base64 image payload, so a handful
/// of entries can hold megabytes each and a long session editing a
/// large macro would otherwise grow without limit. The byte budget
/// (estimated payload, see `UndoEngine::estimated_bytes`) is the real
/// memory bound; 32 MiB keeps many bulk operations undoable while
/// capping worst-case retention at a small fraction of a typical
/// machine's RAM. The newest entry is always kept, even if it alone
/// exceeds the budget: making e.g. a delete-all of a huge macro
/// silently non-undoable would be a data-loss surprise, and that one
/// entry is bounded by the document it came from.
const MAX_UNDO_ENTRIES: usize = 200;
const MAX_UNDO_PAYLOAD_BYTES: usize = 32 * 1024 * 1024;

/// Port of `UndoEngine`: an action list plus a cursor; logging truncates
/// the redo tail. Applying the actions to the collection lives in
/// [`AppState`] (the specified delegates to `MainForm.UndoBulkAdd`/`UndoDeleteAt`).
///
/// History is capped (see `MAX_UNDO_ENTRIES`/`MAX_UNDO_PAYLOAD_BYTES`):
/// logging past a cap evicts the oldest entries, which simply stop
/// being undoable — the cursor and the surviving entries' row
/// identities are unaffected.
#[derive(Default)]
pub struct UndoEngine {
    actions: Vec<UndoAction>,
    /// `_currentIndex` — actions before it are undoable, from it redoable.
    pos: usize,
    /// Running sum of `estimated_bytes` over `actions`, kept in step by
    /// `log`/`set_rows`/`reset` so the byte cap needs no rescan.
    payload_bytes: usize,
}

impl UndoEngine {
    /// Estimated heap retained by one entry: its serialized payload
    /// (the dominant term — base64 image lines included), its row
    /// identity vector, and the entry struct itself. The exact row
    /// objects in `row_snapshot` and their edit-dialog field
    /// snapshots each retain another payload-sized copy of a
    /// text/image row's content (the snapshot keeps the rows alive
    /// once they leave the document; the fields clone the same
    /// strings), so each present copy counts the payload length
    /// again — counting the serialized string alone let a history
    /// of large deletes retain roughly three times the byte
    /// budget. Bulk-edit field snapshots need no such term: they
    /// only cover numeric DELAY/MOUSE rows, already counted by
    /// their struct size below.
    fn estimated_bytes(action: &UndoAction) -> usize {
        let mut bytes = action
            .commands_str
            .len()
            .saturating_add(action.edit_after.len())
            .saturating_add(
                action
                    .rows
                    .len()
                    .saturating_mul(std::mem::size_of::<Weak<Mutex<dyn MacroCommand>>>()),
            )
            .saturating_add(action.indices.len().saturating_mul(size_of::<usize>()))
            .saturating_add(action.move_to.len().saturating_mul(size_of::<usize>()))
            .saturating_add(
                action
                    .move_indents
                    .len()
                    .saturating_mul(size_of::<MoveIndent>()),
            )
            .saturating_add(
                action
                    .row_snapshot
                    .len()
                    .saturating_mul(std::mem::size_of::<SharedCommand>()),
            )
            .saturating_add(
                action
                    .row_fields
                    .len()
                    .saturating_add(action.edit_before_fields.len())
                    .saturating_add(action.edit_after_fields.len())
                    .saturating_mul(size_of::<Option<EditDialogFields>>()),
            )
            .saturating_add(std::mem::size_of::<UndoAction>());
        if !action.row_snapshot.is_empty() {
            bytes = bytes.saturating_add(action.commands_str.len());
        }
        if !action.row_fields.is_empty() {
            bytes = bytes.saturating_add(action.commands_str.len());
        }
        if let Some(replaced) = &action.replaced {
            bytes = bytes
                .saturating_add(replaced.commands_str.len())
                .saturating_add(if replaced.snapshot.is_empty() {
                    0
                } else {
                    replaced.commands_str.len()
                })
                .saturating_add(if replaced.fields.is_empty() {
                    0
                } else {
                    replaced.commands_str.len()
                })
                .saturating_add(
                    replaced
                        .snapshot
                        .len()
                        .saturating_mul(std::mem::size_of::<SharedCommand>()),
                )
                .saturating_add(
                    replaced
                        .fields
                        .len()
                        .saturating_mul(size_of::<Option<EditDialogFields>>()),
                )
                .saturating_add(
                    replaced
                        .rows
                        .len()
                        .saturating_mul(std::mem::size_of::<Weak<Mutex<dyn MacroCommand>>>()),
                )
                .saturating_add(replaced.indices.len().saturating_mul(size_of::<usize>()))
                .saturating_add(std::mem::size_of::<ReplacedRows>());
        }
        bytes
    }

    /// Edit-dialog field snapshot of each row, parallel to `rows`
    /// (see [`UndoAction::row_fields`]).
    pub fn snapshot_fields(rows: &[SharedCommand]) -> Vec<Option<EditDialogFields>> {
        rows.iter()
            .map(|cmd| {
                cmd.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .edit_dialog_fields()
            })
            .collect()
    }

    /// `LogAction` — drops the redo tail, appends, moves the cursor,
    /// then evicts oldest-first until both history caps hold (the
    /// just-logged entry is never evicted; see the cap constants).
    pub fn log(
        &mut self,
        kind: UndoActionKind,
        index: usize,
        commands_str: String,
        rows: &[SharedCommand],
    ) {
        self.log_action(UndoAction {
            kind,
            index,
            commands_str,
            rows: rows.iter().map(Arc::downgrade).collect(),
            indices: Vec::new(),
            replaced: None,
            move_to: Vec::new(),
            move_indents: Vec::new(),
            edit_after: String::new(),
            row_fields: Self::snapshot_fields(rows),
            row_snapshot: rows.to_vec(),
            edit_before_fields: Vec::new(),
            edit_after_fields: Vec::new(),
        });
    }

    /// Log a delete with the original index of every deleted row,
    /// so undo restores a non-contiguous selection row-for-row at
    /// its original positions instead of as one block.
    pub fn log_delete(
        &mut self,
        indices: Vec<usize>,
        commands_str: String,
        rows: &[SharedCommand],
    ) {
        self.log_action(UndoAction {
            kind: UndoActionKind::DeleteCommands,
            index: indices.first().copied().unwrap_or(0),
            commands_str,
            rows: rows.iter().map(Arc::downgrade).collect(),
            indices,
            replaced: None,
            move_to: Vec::new(),
            move_indents: Vec::new(),
            edit_after: String::new(),
            row_fields: Self::snapshot_fields(rows),
            row_snapshot: rows.to_vec(),
            edit_before_fields: Vec::new(),
            edit_after_fields: Vec::new(),
        });
    }

    /// Log a paste-over-selection replace as ONE entry: the added
    /// rows plus the deleted selection they replaced.
    pub fn log_replace(
        &mut self,
        index: usize,
        commands_str: String,
        rows: &[SharedCommand],
        replaced: ReplacedRows,
    ) {
        self.log_action(UndoAction {
            kind: UndoActionKind::ReplaceCommands,
            index,
            commands_str,
            rows: rows.iter().map(Arc::downgrade).collect(),
            indices: Vec::new(),
            replaced: Some(replaced),
            move_to: Vec::new(),
            move_indents: Vec::new(),
            edit_after: String::new(),
            row_fields: Self::snapshot_fields(rows),
            row_snapshot: rows.to_vec(),
            edit_before_fields: Vec::new(),
            edit_after_fields: Vec::new(),
        });
    }

    /// Log an in-place reorder: the moved rows with the index each
    /// occupied before (`from`) and after (`to`) the move, both in
    /// pre-move order. Undo/redo re-place the rows by identity, so
    /// an edit-dialog `Arc` swap in between is followed via
    /// [`Self::replace_row`] like every other entry kind.
    pub fn log_move(
        &mut self,
        rows: &[SharedCommand],
        from: Vec<usize>,
        to: Vec<usize>,
        indents: Vec<MoveIndent>,
    ) {
        self.log_action(UndoAction {
            kind: UndoActionKind::MoveCommands,
            index: from.first().copied().unwrap_or(0),
            commands_str: String::new(),
            rows: rows.iter().map(Arc::downgrade).collect(),
            indices: from,
            replaced: None,
            move_to: to,
            move_indents: indents,
            edit_after: String::new(),
            row_fields: Vec::new(),
            row_snapshot: Vec::new(),
            edit_before_fields: Vec::new(),
            edit_after_fields: Vec::new(),
        });
    }

    /// Log an in-place bulk edit: the changed rows with their
    /// pre-edit (`before`) and post-edit (`after`) serializations,
    /// both `"\n"`-joined and parallel to `rows`, plus the
    /// matching field snapshots undo/redo apply in place.
    pub fn log_edit(
        &mut self,
        rows: &[SharedCommand],
        before: String,
        after: String,
        before_fields: Vec<Option<EditDialogFields>>,
        after_fields: Vec<Option<EditDialogFields>>,
    ) {
        self.log_action(UndoAction {
            kind: UndoActionKind::EditCommands,
            index: 0,
            commands_str: before,
            rows: rows.iter().map(Arc::downgrade).collect(),
            indices: Vec::new(),
            replaced: None,
            move_to: Vec::new(),
            move_indents: Vec::new(),
            edit_after: after,
            row_fields: Vec::new(),
            row_snapshot: Vec::new(),
            edit_before_fields: before_fields,
            edit_after_fields: after_fields,
        });
    }

    fn log_action(&mut self, action: UndoAction) {
        for dropped in self.actions.drain(self.pos..) {
            self.payload_bytes = self
                .payload_bytes
                .saturating_sub(Self::estimated_bytes(&dropped));
        }
        self.payload_bytes = self
            .payload_bytes
            .saturating_add(Self::estimated_bytes(&action));
        self.actions.push(action);
        self.pos += 1;
        while self.actions.len() > 1
            && (self.actions.len() > MAX_UNDO_ENTRIES
                || self.payload_bytes > MAX_UNDO_PAYLOAD_BYTES)
        {
            let evicted = self.actions.remove(0);
            self.payload_bytes = self
                .payload_bytes
                .saturating_sub(Self::estimated_bytes(&evicted));
            // Eviction happens right after logging, when the cursor
            // sits at the end; keep it glued to the same entry.
            self.pos = self.pos.saturating_sub(1);
        }
    }

    /// Re-point an action at the fresh rows its undo/redo just
    /// re-inserted, so the inverse removal finds them even after an
    /// edit or move.
    pub fn set_rows(&mut self, action_pos: usize, rows: &[SharedCommand]) {
        if let Some(action) = self.actions.get_mut(action_pos) {
            self.payload_bytes = self
                .payload_bytes
                .saturating_sub(Self::estimated_bytes(action));
            action.rows = rows.iter().map(Arc::downgrade).collect();
            self.payload_bytes = self
                .payload_bytes
                .saturating_add(Self::estimated_bytes(action));
        }
    }

    /// [`Self::set_rows`] for the deleted half of a replace entry:
    /// after its undo restored fresh rows, redo must remove those.
    pub fn set_replaced_rows(&mut self, action_pos: usize, rows: &[SharedCommand]) {
        if let Some(action) = self.actions.get_mut(action_pos) {
            if action.replaced.is_none() {
                return;
            }
            self.payload_bytes = self
                .payload_bytes
                .saturating_sub(Self::estimated_bytes(action));
            if let Some(replaced) = &mut action.replaced {
                replaced.rows = rows.iter().map(Arc::downgrade).collect();
            }
            self.payload_bytes = self
                .payload_bytes
                .saturating_add(Self::estimated_bytes(action));
        }
    }

    /// Refresh an entry's snapshot/fields/payload from the rows
    /// as they are at removal time. A single-row dialog edit
    /// logs no entry of its own, so the logged snapshot can lag
    /// the live row: undoing a paste removed the edited row but
    /// redoing it restored the pasted value, silently losing
    /// the edit (and symmetrically for a delete's redo/undo and
    /// both halves of a paste-replace). Capturing the removal-
    /// time state makes undo+redo an exact round-trip.
    pub fn capture_snapshot(
        &mut self,
        action_pos: usize,
        replaced_half: bool,
        snapshot: Vec<SharedCommand>,
        fields: Vec<Option<EditDialogFields>>,
        payload: String,
    ) {
        if let Some(action) = self.actions.get_mut(action_pos) {
            self.payload_bytes = self
                .payload_bytes
                .saturating_sub(Self::estimated_bytes(action));
            if replaced_half {
                if let Some(replaced) = &mut action.replaced {
                    replaced.snapshot = snapshot;
                    replaced.fields = fields;
                    replaced.commands_str = payload;
                }
            } else {
                action.row_snapshot = snapshot;
                action.row_fields = fields;
                action.commands_str = payload;
            }
            self.payload_bytes = self
                .payload_bytes
                .saturating_add(Self::estimated_bytes(action));
        }
    }

    /// [`Self::capture_snapshot`] for a bulk-edit entry: refresh
    /// the side being left (`after` on undo, the pre-edit side
    /// on redo) from the rows as they are now, so a dialog edit
    /// made after the bulk edit survives the undo+redo cycle
    /// instead of reverting to the bulk value.
    pub fn capture_edit_side(
        &mut self,
        action_pos: usize,
        after: bool,
        payload: String,
        fields: Vec<Option<EditDialogFields>>,
    ) {
        if let Some(action) = self.actions.get_mut(action_pos) {
            self.payload_bytes = self
                .payload_bytes
                .saturating_sub(Self::estimated_bytes(action));
            if after {
                action.edit_after = payload;
                action.edit_after_fields = fields;
            } else {
                action.commands_str = payload;
                action.edit_before_fields = fields;
            }
            self.payload_bytes = self
                .payload_bytes
                .saturating_add(Self::estimated_bytes(action));
        }
    }

    /// An undo/redo re-inserted fresh row objects (`restored`)
    /// for the rows the applied action previously pointed at
    /// (`previous`, in payload order). Other entries logged
    /// against those same row objects (an earlier `AddCommands`
    /// for a row later deleted and restored, a later
    /// `DeleteCommands` for a row re-added by redo) still hold
    /// the old identities: their inverse removal then finds
    /// nothing in the document — leaving the restored row
    /// behind, and the next redo duplicates it. Re-point exactly
    /// those identities, matched by allocation identity against
    /// `previous`, at the corresponding restored row.
    ///
    /// Matching by serialized text instead is wrong with
    /// duplicate rows (identical DELAY/ELSE/... lines are the
    /// norm in a macro): two Add entries for two identical rows
    /// both grabbed the first restored copy, so undoing both
    /// removed one row and stranded the other; and redoing an
    /// unrelated identical add hijacked earlier entries whose
    /// row was long gone. Allocation identity is exact — a
    /// `Weak` keeps its allocation unique for as long as the
    /// entry holds it — and it also follows rows whose old
    /// `Arc` is still alive outside the document (the playback
    /// engine retains its loaded snapshot), which a
    /// dead-only check missed.
    pub fn repoint_restored_rows(
        &mut self,
        except: usize,
        previous: &[Weak<Mutex<dyn MacroCommand>>],
        payload: &str,
        restored: &[SharedCommand],
    ) {
        if restored.is_empty() || previous.is_empty() {
            return;
        }
        // Previous slot -> restored slot. Rows, payload lines and
        // restored rows are all in the same order, so equal
        // counts map slot-for-slot (also covering payload lines
        // whose re-serialization normalizes). A count mismatch
        // means a payload line failed to re-parse and dropped
        // out: align the survivors by line, in order, so slots
        // after the drop still land on their own row.
        let mut slot_map: Vec<Option<usize>> = vec![None; previous.len()];
        if previous.len() == restored.len() {
            for (slot, mapped) in slot_map.iter_mut().enumerate() {
                *mapped = Some(slot);
            }
        } else {
            let lines: Vec<&str> = payload.split('\n').filter(|l| !l.is_empty()).collect();
            if lines.len() != previous.len() {
                return;
            }
            let restored_lines: Vec<String> = restored
                .iter()
                .map(|cmd| cmd.lock().unwrap_or_else(|e| e.into_inner()).to_line())
                .collect();
            let mut next = 0;
            for (slot, line) in lines.iter().enumerate() {
                if let Some(i) = (next..restored.len()).find(|&i| restored_lines[i] == *line) {
                    slot_map[slot] = Some(i);
                    next = i + 1;
                }
            }
        }
        let mut by_ptr: std::collections::HashMap<usize, usize> =
            std::collections::HashMap::with_capacity(previous.len());
        for (slot, row) in previous.iter().enumerate() {
            if let Some(restored_slot) = slot_map[slot] {
                by_ptr
                    .entry(row.as_ptr() as *const () as usize)
                    .or_insert(restored_slot);
            }
        }
        if by_ptr.is_empty() {
            return;
        }
        for (pos, action) in self.actions.iter_mut().enumerate() {
            if pos == except {
                continue;
            }
            let replaced_rows = action.replaced.as_mut().map(|replaced| &mut replaced.rows);
            for row in action
                .rows
                .iter_mut()
                .chain(replaced_rows.into_iter().flatten())
                .chain(action.move_indents.iter_mut().map(|entry| &mut entry.row))
            {
                if let Some(&restored_slot) = by_ptr.get(&(row.as_ptr() as *const () as usize)) {
                    *row = Arc::downgrade(&restored[restored_slot]);
                }
            }
        }
    }

    /// An edit dialog replaced a row's `Arc` in place
    /// (`replace_command`): keep every logged identity pointing at
    /// the live row.
    pub fn replace_row(&mut self, old: &SharedCommand, new: &SharedCommand) {
        let old_ptr = Arc::as_ptr(old) as *const () as usize;
        for action in &mut self.actions {
            let replaced_rows = action.replaced.as_mut().map(|replaced| &mut replaced.rows);
            for row in action
                .rows
                .iter_mut()
                .chain(replaced_rows.into_iter().flatten())
                .chain(action.move_indents.iter_mut().map(|entry| &mut entry.row))
            {
                if row.as_ptr() as *const () as usize == old_ptr {
                    *row = Arc::downgrade(new);
                }
            }
        }
    }

    pub fn undo_enabled(&self) -> bool {
        self.pos > 0
    }

    pub fn redo_enabled(&self) -> bool {
        self.pos < self.actions.len()
    }

    /// Next action to undo (`_actionsList[_currentIndex - 1]`), cursor
    /// already moved past it. The returned position lets the caller
    /// re-point the action at re-inserted rows via `set_rows`.
    pub fn undo(&mut self) -> Option<(usize, UndoAction)> {
        if self.pos == 0 {
            return None;
        }
        self.pos -= 1;
        self.actions.get(self.pos).cloned().map(|a| (self.pos, a))
    }

    /// Next action to redo (`_actionsList[_currentIndex]`).
    pub fn redo(&mut self) -> Option<(usize, UndoAction)> {
        let action = self.actions.get(self.pos)?.clone();
        let at = self.pos;
        self.pos += 1;
        Some((at, action))
    }

    /// `Reset` — clears state only; enabled flags are derived anyway.
    pub fn reset(&mut self) {
        self.actions.clear();
        self.pos = 0;
        self.payload_bytes = 0;
    }
}

// ---------------------------------------------------------------------------
// Outcomes returned to the app shell
// ---------------------------------------------------------------------------

/// Which integer prompt is pending (`PromptForm` integer mode).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum IntegerPrompt {
    /// Bulk edit X/Y coordinate delta (-2000..=2000).
    BulkCoordDelta { is_x: bool },
    /// "Play X times..." playback count.
    PlayCount,
}

/// Misc (non-command) dialogs owned by other work items.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MiscDialog {
    Settings,
    Schedule,
    HotkeyBind,
    About,
    /// `help.register` — TrialForm with evaluate disabled.
    Register,
    /// `help.check-updates` — sets `Settings.CheckForUpdates` first.
    CheckUpdates,
}

/// What `PlaybackEngine::load_commands` + `start` needs — the specified `Replay`
/// arguments. The app shell owns the engine and the playback bar.
#[derive(Clone)]
pub struct PlayRequest {
    pub commands: Vec<SharedCommand>,
    /// First selected index (or variant-specific base) used by
    /// [`AppState::playback_finished`] to restore the selection.
    pub start_index: usize,
    /// Step-by-step (`PlayAtCursorStep`) — `isCurrent` in C#.
    pub is_current: bool,
    /// `PlayThenRecord` — the shell plays via
    /// `RecorderApp::play_all_then_record` (`PlayMode::PlayAllThenRecord`,
    /// which chains into Append recording on finish) instead of Play All.
    pub play_then_record: bool,
}

/// Result of [`AppState::playback_finished`] — the specified `OnPlaybackBarClosed`
/// tail: the selection restore.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlaybackFinished {
    /// Row to select/focus/ensure-visible after playback, if any.
    pub selected: Option<usize>,
}

/// Result of [`AppState::open_file`]/[`AppState::import_file`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileOutcome {
    /// Commands loaded/inserted; carries the parsed command count.
    Loaded { count: usize },
    /// Missing file — `LoadFile` returns silently on `!File.Exists`.
    NotFound,
    /// Non-NotFound read failure (permissions etc.) — `File.ReadLines`
    /// throws out of `LoadFile` like a parse error.
    ReadError(String),
    /// `.mcr` parse failure (first malformed line).
    ParseError(String),
}

/// `MessageBoxIcon` for a [`NotifyMsg`] — the exact values the
/// routed call sites pass (None / 48 Exclamation / 64 Asterisk).
/// Kept distinct because rfd collapsed None and Asterisk onto the
/// same Info level (UI-10/H13); the shell maps this onto
/// `NativeMessageIcon` for the exact Windows icon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotifyIcon {
    None,
    Warning,
    Information,
}

/// A `MessageBox.Show(text[, caption][, buttons][, icon])` info box.
/// `title: None` is the single-arg overload (empty caption).
#[derive(Clone, Debug)]
pub struct NotifyMsg {
    pub text: String,
    pub title: Option<String>,
    pub icon: NotifyIcon,
}

impl NotifyMsg {
    /// `MessageBox.Show(text)` — the single-arg overload passes
    /// `String.Empty` as the caption and `MessageBoxIcon.None`.
    pub fn plain(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            title: None,
            icon: NotifyIcon::None,
        }
    }

    /// `MessageBox.Show(text, caption, OK, icon)`.
    pub fn boxed(text: impl Into<String>, title: &str, icon: NotifyIcon) -> Self {
        Self {
            text: text.into(),
            title: Some(title.to_string()),
            icon,
        }
    }
}

/// Everything `menu_action`/`insert_command`/dialog callbacks can ask the
/// app shell to do. `Handled` means state changed and the UI should
/// refresh rows + [`AppState::menu_state`]; `Unhandled` means the id is
/// unknown or belongs to a bead that hasn't landed.
/// (`Debug` is intentionally not derived: [`PlayRequest`] holds
/// `SharedCommand`s, which are not `Debug`.)
pub enum MenuOutcome {
    Handled,
    Unhandled,
    /// Dirty gate (`ConfirmDiscard`): the shell shows
    /// "Are you sure? Changes are not saved!" and on Yes re-dispatches via
    /// [`AppState::menu_action_confirmed`] (or calls the operation
    /// directly — the payload is the specified behaviour action id / recent path).
    ConfirmDiscard(String),
    /// Show the `.mcr` open dialog; the shell then prompts about
    /// discarding unsaved changes only if the picked file can
    /// actually load, and calls `open_file(path)`.
    PickOpenFile,
    /// A file open (recent list / welcome screen) failed to read or
    /// parse — the shell shows the same error dialog as `PickOpenFile`.
    FileOpenFailed {
        path: String,
        error: String,
    },
    /// Show the save dialog, then call `save_file(path)`.
    PickSaveFile,
    /// `ImportMacro` — show the open dialog, then `import_file(path)`.
    PickImportFile,
    /// Instantiate the given edit dialog for the command at `index`, then
    /// call `confirm_dialog`/`cancel_dialog` with its result.
    ShowEditDialog {
        index: usize,
        kind: DialogKind,
        dialog_id: u64,
    },
    /// `edit.find` — show the find prompt, then call `find(text)`.
    PromptFind,
    /// `edit.bulk-delays` — show BulkEditTimeoutsForm, then
    /// `bulk_set_delays(mode, value)`.
    ShowBulkTimeouts,
    /// Show an integer prompt, then call the matching method
    /// (`bulk_shift_coords` / `play_x_times`).
    PromptInteger(IntegerPrompt),
    /// Status-bar/message-box text (CalcDuration, guard errors, ...).
    /// Carries the specified `MessageBox.Show` caption/icon — see [`NotifyMsg`].
    Notify(NotifyMsg),
    /// Load `commands` into a `PlaybackEngine` and start it.
    Play(PlayRequest),
    /// Step-by-step (`ReplayCurrent`) — plays ONLY the first selected
    /// command; empty selection plays nothing (`SelectedItems.Count==0`
    /// leaves the playback collection empty). Routed through
    /// `RecorderApp::play_at_cursor` like the hotkey path.
    PlayStep,
    /// Start the input recorder with this merge mode (recorder wiring is
    /// the record/play bead); on stop call `finish_recording`.
    Record(RecordMergeMode),
    /// C# "recording will overwrite your existing macro!" confirm —
    /// on Yes call `begin_record_confirmed(mode)`.
    ConfirmRecordOverwrite(RecordMergeMode),
    ShowMiscDialog(MiscDialog),
    /// `Process.Start(url)` — help.contents / help.online-support.
    OpenUrl(String),
    /// `Process.Start(file)` — edit.in-notepad (path included).
    OpenExternal(PathBuf),
    /// `tools.restart-admin` — relaunch elevated (app concern).
    RestartAsAdmin,
    /// `tools.bind-hotkeys` — `ShowHotkeyBind`: launch the sibling
    /// launcher binary with `nominimize` and exit; the shell falls back
    /// to `MiscDialog::HotkeyBind` when the binary is absent.
    LaunchHotkeyLauncher,
    /// `file.compile-exe` — compile-to-EXE bead.
    CompileExe,
    /// `file.exit` — the app runs the dirty-close prompt itself
    /// (`state.dirty()`), then quits.
    Exit,
}

/// ResetDelaysMode of `BulkEditTimeoutsForm`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DelayResetMode {
    All,
    /// Only delays GREATER than the value are reset.
    NotGreater,
    /// Only delays LESS than the value are reset.
    NotLess,
}

// ---------------------------------------------------------------------------
// AppState
// ---------------------------------------------------------------------------

/// A dialog currently open against a command row.
#[derive(Clone)]
enum PendingDialog {
    /// InsertCommand flow: the row was inserted with default values; OK
    /// selects + undo-logs, Cancel removes the row and restores dirty.
    Insert {
        id: u64,
        command: SharedCommand,
        was_dirty: bool,
        /// `AddNewCommandToList`'s `num` — `FocusedItem.Index + 1`,
        /// or -1 when nothing was focused (append). Drives the
        /// `IndentCount` rule + `RedrawListViewIndent` start index.
        num: i64,
    },
    /// EditSelected/EditCommandAt flow: OK marks dirty + selects; Cancel
    /// is a no-op for the draft — but a Test button's `SaveCommand`
    /// commits onto the live command before Cancel can happen, so the
    /// content at open is kept to tell that leak apart from an
    /// untouched cancel (see `cancel_dialog`). No dialog-open index is
    /// kept: OK resolves the row by `command` identity, since rows can
    /// shift or vanish under the modeless dialog (record merge).
    Edit {
        id: u64,
        command: SharedCommand,
        content_at_open: String,
    },
}

/// Pre-clear document state for a Replace record start — see
/// `AppState::record_replace_rollback`.
struct RecordReplaceRollback {
    commands: Vec<SharedCommand>,
    selection: Vec<usize>,
    selection_anchor: Option<usize>,
    current: Option<usize>,
    dirty: bool,
}

/// Orchestration state for the recorder main window — the Rust counterpart
/// of `MainForm`'s `_commands`/`_dirty`/`_currentFile`/`_undoEngine`/
/// selection/clipboard fields.
pub struct AppState {
    collection: MacroCommandsCollection,
    settings: Settings,
    /// Selected row indices, sorted ascending (`SelectedIndices`).
    selection: Vec<usize>,
    /// the desktop UI `FocusedItem` analogue — `command-current-index` in Slint.
    current: Option<usize>,
    /// Anchor for Shift+click range selection (`click_selection`).
    selection_anchor: Option<usize>,
    /// Pre-drag `(selection, anchor, current)` snapshot for a ListView
    /// marquee (selection-rectangle) drag from the empty client area:
    /// Ctrl-marquee unions against it and Escape restores it. Taken on
    /// the empty-area mouse-down, BEFORE the plain-click sentinel
    /// clears the selection. Rows are held by `Arc` identity, not
    /// index: the document can be replaced under the drag (file-watch
    /// reload, record merge via the global hotkey), and restoring
    /// stale indices would select — and let Delete/Move act on —
    /// innocent rows of the new document.
    marquee_snapshot: Option<(
        Vec<SharedCommand>,
        Option<SharedCommand>,
        Option<SharedCommand>,
    )>,
    undo: UndoEngine,
    /// Current document path, byte-exact: a non-UTF-8 name from
    /// argv (legal on Unix) must save back to the same file, not
    /// to a U+FFFD-mangled namesake. Display surfaces lossy-render
    /// it; Recent/scheduler stores are `String`-typed and skip /
    /// refuse non-UTF-8 instead of recording a wrong path.
    file_path: Option<PathBuf>,
    /// Whether the window title was explicitly set — C# starts at the
    /// designer text `"Macro Recorder"` and only `NewFile`/`LoadFile`/
    /// `SaveAs` rewrite it to `"OpenMacroRecorder - …"`.
    title_set: bool,
    /// `Text += _titleSuffix` runs ONCE in `MainForm` Load, AFTER the
    /// argv `LoadFile` — so the startup file title keeps the suffix, and
    /// every later `NewFile`/`LoadFile`/`SaveAs` `Text =` rewrite drops
    /// it permanently.
    title_license_suffix: bool,
    dirty: bool,
    /// Canonical serialization of the document as last loaded/saved
    /// (empty for a fresh document). Content mutators compare against it so
    /// `dirty` tracks whether the content actually differs from disk:
    /// undoing back to the saved state is clean, undoing PAST a save
    /// (removing rows the file now contains) is dirty — the C#
    /// `DeleteAt`-never-dirties asymmetry lost that prompt and the
    /// change with it. `None` when the snapshot no longer describes
    /// the current file at all — a Save-As to a new path whose write
    /// failed re-points `file_path` before writing, so the old
    /// snapshot must never read as "saved" for the new path; the
    /// document stays dirty until a save/open/new re-anchors it.
    saved_text: Option<String>,
    /// `InitFileSystemWatcher` — armed on the last real `.mcr` path;
    /// `New` leaves it running (C# quirk).
    file_watch: Option<crate::file_watch::FileWatch>,
    /// Fallback clipboard buffer for cut/copy/paste when no OS clipboard
    /// host is installed (tests). The C# uses the OS clipboard via
    /// `ClipboardHelper`; production installs `clipboard_host`.
    clipboard_text: String,
    /// Exact clones of the rows the last successful copy/cut put
    /// on the clipboard, parallel to nothing — `clipboard_text`
    /// is their serialization. The text alone does not always
    /// round-trip: a raw operand containing a newline (a legal
    /// filename) spans clipboard lines, so re-parsing the text
    /// truncates that row and invents extra ones, and dormant
    /// editor state the line omits is lost. Paste uses these
    /// clones while the clipboard still holds that copy's text;
    /// any other clipboard content parses as text as before.
    /// Empty when no copy has landed or a row could not be
    /// cloned exactly (paste then falls back to parsing).
    clipboard_rows: Vec<SharedCommand>,
    /// OS clipboard backing for cut/copy/paste — `Clipboard.Clear()` /
    /// `ClipboardHelper.SetClipboardValue` / `Clipboard.GetText()`. `None`
    /// in tests, where the internal `clipboard_text` buffer stands in.
    clipboard_host: Option<Arc<dyn PlatformHost>>,
    recent_files: Vec<PathBuf>,
    /// Whether recent-file changes are written through to
    /// `settings_store::save_recent_files` (off in tests).
    persist_recent: bool,
    /// Whether `Settings` mutations are written through to
    /// `settings_store::save_settings` — the specified static setters hit the
    /// registry on every assignment (off in tests).
    persist_settings: bool,
    // ---- main_window.slint in-properties ---------------------------------
    standard_toolbar_visible: bool,
    insert_toolbar_visible: bool,
    /// `is-admin` / `is-licensed` — set by the app (licensing bead).
    pub is_admin: bool,
    pub is_licensed: bool,
    /// `_titleSuffix` text — `" (licensed to {user})"` or
    /// `" (UNLICENSED)"`, set by the app from `LicenseState`.
    pub license_title_suffix: String,
    // ---- deferred-flow state ----------------------------------------------
    pending_dialog: Option<PendingDialog>,
    /// `ShowEditDialog` reached the shell — stays `false` for a pending
    /// set whose dispatch never ran (a panic in the `menu_action` ->
    /// `handle_menu_outcome` window, caught only by `guard_ui_action`).
    /// [`AppState::pending_dialog_blocks`] treats such a stale pending
    /// as absent so the modality guards self-heal.
    pending_dialog_presented: bool,
    /// Shell-armed stale-pending self-heal — enabled once by
    /// `ShellCtx::new`. Off by default so tests driving
    /// `insert_command`/`confirm_dialog` directly keep the raw
    /// modal-guard semantics (a pending with no shell is NOT stale
    /// there).
    pending_heal_enabled: bool,
    next_dialog_id: u64,
    pending_record_mode: Option<RecordMergeMode>,
    /// `_pendingRecordAt` — the first selected index captured when
    /// recording STARTED (`RecordAt` anchor). The live path keeps it
    /// in `record_play.rs`; this mirrors it for the test-only
    /// [`AppState::finish_recording`] merge so a selection change while
    /// recording can't move the InsertAtCursor merge point.
    pending_record_at: Option<usize>,
    /// Document snapshot taken when a menu/toolbar Replace clears the
    /// list up front in `begin_record_confirmed` — before the tap
    /// install outcome is known. The shell drops it via
    /// `commit_record_start` once the session actually starts, or
    /// restores it via `rollback_failed_record_start` when the start
    /// is refused (the hotkey path never clears before the tap
    /// succeeds; without this a refused tap lost the macro with
    /// dirty=false and no undo entry).
    record_replace_rollback: Option<RecordReplaceRollback>,
    /// the desktop UI `EnsureVisible` target — bulk ops (paste / import /
    /// open / record-adopt) clear the selection, so the row to scroll
    /// into view travels explicitly. Selection-driven reveals (nav /
    /// type-ahead / Find / playback) share the same slot. The shell
    /// tick forwards it to the list's `scroll-request`.
    pending_ensure_visible: Option<usize>,
    /// Pre-removal indices a removal-only undo/redo just took
    /// out, for the shell tick's reveal: surviving rows below
    /// them shifted up under a fixed scroll offset and a
    /// surviving selection near the viewport top can slide
    /// above it. The tick judges that against the live scroll
    /// offset/viewport (which this state does not track) and
    /// reveals only a row the removal itself hid, so a row the
    /// user scrolled away from is left alone. An explicit queued
    /// `EnsureVisible` the same tick still wins.
    pending_removal_positions: Option<Vec<usize>>,
    /// Row identities in document order before the first
    /// reorder (move up/down, or undo/redo of a move/drag) since
    /// the last shell tick, for the tick's reveal: the moved
    /// rows stay/become the selection at indices that can land
    /// outside the viewport with no reveal queued (a block moved
    /// past the viewport edge, rows restored across a long
    /// macro). The tick resolves the selection/anchor/focus
    /// against this order to learn where each row sat before
    /// the reorder and reveals only a row the reorder itself
    /// hid, so a row the user scrolled away from is left alone.
    /// Keeping the first snapshot composes rapid repeats between
    /// ticks exactly (move then undo, undo then redo resolve
    /// back to where the row started); an explicit queued
    /// `EnsureVisible` the same tick still wins. Rows are held
    /// by `Arc`, not `Weak`: a row deleted before the tick must
    /// not free its address for a different row to reuse and
    /// inherit its before-index.
    pending_reorder_origin: Option<Vec<SharedCommand>>,
    /// `_tmpXTimesPlayback` — restores `NumberOfPlaybacks` on finish.
    x_times_restore: Option<i32>,
    /// ListView incremental-search buffer + last keystroke (type-ahead).
    /// Cleared by the 1s timeout in `type_ahead` and by any
    /// intervening user action that moves the selection or changes
    /// the rows (click, arrow/Space keys, delete, move/reorder,
    /// undo/redo, paste, Find hit, dialog, menu selection ops,
    /// insert/import, bulk edit, command replace, marquee drag,
    /// programmatic selection/collection access, new/open,
    /// playback/record finish) via
    /// `reset_type_ahead` — typing "de", clicking another row, then
    /// typing "c" must search "c" from the clicked row, not "dec".
    /// Actions that leave selection and rows untouched (copy,
    /// Backspace, a no-op paste/Find, minimise/restore) keep the
    /// buffer: the search anchor is unchanged, so the next char
    /// legitimately extends the same prefix.
    type_buf: String,
    type_at: std::time::Instant,
    /// Set by the app tick while recording or playback is live — the
    /// C# owner window is hidden and its hotkeys unregistered, so menu
    /// edits are unreachable; this guards the programmatic path too.
    transport_live: bool,
    /// Live modal-dialog count — `ShowDialog(owner)` disables the
    /// owner for the dialog's whole lifetime, so while ANY modal sheet
    /// (Settings, Schedule, About, Register, HotkeyBind, bulk-timeouts,
    /// prompts, …) is up NO menu/toolbar/list action may run. The
    /// Slint dialogs are modeless; the shell increments on show and
    /// decrements on every close path, and
    /// [`AppState::pending_dialog_blocks`] folds this into the single
    /// dispatch guard alongside `pending_dialog`.
    modal_dialogs_open: u32,
    /// Last successful Find: (query, match byte offset in its
    /// search document, selected row, match index in the
    /// search-char sequence, whether that document is the display
    /// text rather than the `.mcr` serialization, and the match's
    /// ordinal among the row's visits). The index matters when a
    /// match starts inside one precomposed char's decomposition,
    /// whose pieces all carry that char's byte offset, so the
    /// offset alone cannot say which piece matched. Repeating the
    /// same query while that row is still the sole selection
    /// advances to the next match (wrapping); any other state
    /// searches from the start.
    last_find: Option<(String, usize, usize, usize, bool, usize)>,
    /// Last non-empty Find query, kept even when it matched nothing,
    /// so reopening the Find prompt prefills it (Enter then repeats
    /// the search / advances to the next match instead of forcing a
    /// retype). An empty submitted query leaves it untouched.
    find_query: String,
}

impl Default for AppState {
    fn default() -> Self {
        Self::new()
    }
}

/// Does a clipboard read-back prove the copied command text landed?
///
/// The comparison is exact on every command line — including
/// payload-significant trailing spaces/tabs (`LABEL : ` must not
/// read back as `LABEL :`, which paste cannot parse) — but tolerant
/// of the rewrites a clipboard owner/manager legitimately applies
/// when it takes over the selection, none of which change what
/// paste would insert:
/// - line endings normalized CRLF -> LF or -> lone CR;
/// - the final line break stripped (managers with a trim option)
///   or extra blank lines appended — copy always ends each row
///   with CRLF and paste splits on lines and skips whitespace-only
///   ones, so trailing blank/whitespace-only lines carry no
///   payload (a whitespace-only line BETWEEN rows is still a
///   mismatch, as is trailing space/tab on a content line);
/// - trailing NUL terminators included by some owners
///   (the Wayland portal reader strips the same);
/// - one leading BOM, added by managers that store/restore the
///   text as a UTF-8 file (paste strips it too — see
///   [`AppState::paste`] — so the rows still insert identically).
/// Lazy form of the file reader's line splitting (CRLF, lone CR
/// and LF are all terminators; empty segments between consecutive
/// terminators are yielded so line numbers match the physical
/// count) for paste: yields each segment without materializing a
/// slice per line, so a clipboard of nothing but line breaks
/// cannot force an allocation many times its byte size before the
/// paste caps trip.
fn clipboard_lines(text: &str) -> impl Iterator<Item = &str> {
    let bytes = text.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    std::iter::from_fn(move || {
        if start >= bytes.len() {
            return None;
        }
        while i < bytes.len() {
            if bytes[i] == b'\r' || bytes[i] == b'\n' {
                let line = &text[start..i];
                if bytes[i] == b'\r' && i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                    i += 1;
                }
                i += 1;
                start = i;
                return Some(line);
            }
            i += 1;
        }
        let line = &text[start..];
        start = bytes.len();
        Some(line)
    })
}

fn clipboard_copy_landed(got: &str, want: &str) -> bool {
    fn normalize(s: &str) -> String {
        let s = s.strip_prefix('\u{feff}').unwrap_or(s);
        let s = s.trim_end_matches('\0');
        let s = s.replace("\r\n", "\n").replace('\r', "\n");
        let mut lines: Vec<&str> = s.split('\n').collect();
        while lines
            .last()
            .is_some_and(|line| line.trim_matches([' ', '\t']).is_empty())
        {
            lines.pop();
        }
        lines.join("\n")
    }
    normalize(got) == normalize(want)
}

/// Read-back verify for [`AppState::copy`], with a bounded re-read
/// poll. Ownership transfer is asynchronous on X11/Wayland: a
/// clipboard manager taking over the selection (or the X11
/// serve-helper re-owning it) can make an immediate read return
/// the previous owner's text, empty, or unreadable even though
/// the copy landed a moment later — a single read reported that
/// as a failed copy and `cut` kept rows that were in fact
/// pasteable. Polling briefly absorbs the handover; a clipboard
/// that still does not hold the text after the budget (contended
/// write, concurrent overwrite by another app) is a true
/// negative and still reports not-landed.
fn clipboard_read_back_landed(host: &dyn PlatformHost, want: &str) -> bool {
    // First read is immediate (the common path pays nothing);
    // then up to ~250 ms of handover grace.
    for attempt in 0..=10 {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        // Bounded read: the copy just written is `want`, so a
        // read-back past it (plus slack for a manager's BOM /
        // trailing blank lines / NULs) is a concurrent overwrite,
        // not the copy — refuse it instead of allocating an
        // unbounded clipboard on every poll.
        let read = host.clipboard_get_text_capped(want.len() + 64 * 1024);
        let landed = matches!(
            &read,
            ClipboardTextRead::Text(Some(got)) if clipboard_copy_landed(got, want)
        );
        // Every poll outcome is a clipboard read through the
        // playback host: re-arm the playback read warnings it
        // proves recovered, like the engine's internal reads.
        // The landed copy is our own text (`own_contents`), so
        // it cannot re-arm the not-integer warnings; a handover
        // read still seeing the user's previous contents can.
        clipboard::rearm_clipboard_warnings_after_read(host, &read, landed);
        if landed {
            return true;
        }
    }
    false
}

/// Chars that read as a plain space in the command list, other
/// than the plain space itself: the Unicode space separators
/// (NBSP, the Ogham space mark, the en/em/thin/... spaces, narrow
/// NBSP, the medium mathematical space, the ideographic space),
/// tab, and the line/paragraph separators. A query pasted from a
/// web page, PDF or another app routinely carries one where the
/// row has a plain space (or the row carries one where the query,
/// typed on the keyboard, has a plain space), so Find matches
/// them all as the plain space on both sides. Tab belongs here
/// even though its advance differs from a space: the list row is
/// one fixed-height line and its detail text flattens control
/// chars, tab included, to a space, and the Find prompt is a
/// single line where tab cannot even be typed (it moves focus),
/// so a tab on either side can only have arrived by paste and
/// reads as the gap the row shows. The line/paragraph separators
/// are likewise breaks that a single-line row and prompt can only
/// show as a gap. Every other control char joins them in
/// [`find_search_chars`]: the row detail flattens all of them to
/// a space, so a vertical tab / form feed / NEL (the remaining
/// Unicode whitespace) or any other C0/C1/DEL control on either
/// side reads as that gap too. The serialization's own newline
/// is NOT folded on the document side: it is the row boundary,
/// and folding it would let a query match across rows. A newline
/// in the query (pasted, since the prompt is one line) does fold
/// to the space, a CRLF pair to one space like the row shows, so
/// a pasted two-line query reads as its space spelling and still
/// cannot match across rows.
fn is_space_lookalike(c: char) -> bool {
    matches!(
        c,
        '\t' | '\u{2028}' | '\u{2029}' | '\u{00a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}'
    )
}

/// Blank placeholders with real advance width: the Hangul fillers
/// and the braille blank. Outside their script context (where
/// [`openrecorder_engine::display_text::escapes_in_context`]
/// reports them) each renders as a blank gap the width of a
/// character, so it reads as a space, not as nothing: Find maps
/// it to the plain space on both sides instead of dropping it —
/// dropping made a row reading "alpha beta" unreachable by that
/// spelling, and let a query reading "alpha beta" match a row
/// reading "alphabeta".
fn is_blank_placeholder(c: char) -> bool {
    matches!(
        c,
        '\u{115f}' | '\u{1160}' | '\u{3164}' | '\u{ffa0}' | '\u{2800}'
    )
}

/// Push `c` (at byte offset `off` in the original text) onto
/// `out` in canonical decomposition (NFD), simple-folded: a
/// precomposed char expands to its base and combining marks, each
/// piece carrying the original char's offset, and a piece that
/// simple-folds to a different char (a singleton decomposition
/// landing on an uppercase letter, say) is decomposed again after
/// folding so both sides land on the same sequence however they
/// were spelled. Decomposition chains in the Unicode data are a
/// few steps at most; the depth bound only guards against a data
/// cycle turning into unbounded recursion.
fn push_canonical(
    decomp: &icu_normalizer::properties::CanonicalDecompositionBorrowed<'_>,
    c: char,
    off: usize,
    out: &mut Vec<(char, usize)>,
    depth: u32,
) {
    use icu_normalizer::properties::Decomposed;
    if c == '\u{130}' {
        // The one decomposition that crosses the case-fold
        // boundary: U+0130 canonically decomposes to 'i' plus a
        // combining dot, so decomposing it would let a plain "i"
        // query match it — the full-folding behaviour the simple
        // fold deliberately rejects (see
        // `find_case_fold_is_simple_and_repeat_ignores_query_case`).
        // It stays verbatim, and a decomposed i-plus-dot query
        // likewise does not match it, as before.
        out.push((c, off));
        return;
    }
    if depth > 16 {
        out.push((simple_fold_char(c), off));
        return;
    }
    match decomp.decompose(c) {
        Decomposed::Default => {
            let folded = simple_fold_char(c);
            if folded == c {
                out.push((c, off));
            } else {
                push_canonical(decomp, folded, off, out, depth + 1);
            }
        }
        Decomposed::Singleton(single) => push_canonical(decomp, single, off, out, depth + 1),
        Decomposed::Expansion(first, second) => {
            push_canonical(decomp, first, off, out, depth + 1);
            push_canonical(decomp, second, off, out, depth + 1);
        }
    }
}

/// Chars of `text` that take part in a Find match, simple-folded
/// and canonically decomposed, each with its byte offset in
/// `text`. The shared invisible set (soft hyphen, bidi
/// marks/controls, zero-width format chars, tag chars, stray
/// variation selectors, ...) drops out on BOTH sides of the
/// search: a query pasted from a web page or email carrying one
/// looks exactly like the visible text, so keeping it verbatim
/// poisoned the needle — it could never match, with no visible
/// reason — and a row whose own text carries one was likewise
/// unreachable by its visible spelling. Chars that read as a
/// space instead match as one (see [`is_space_lookalike`] and
/// [`is_blank_placeholder`]). Script-context spelling stays
/// significant, mirroring the display renderings: a joining
/// ZWNJ/ZWJ, a variation selector after its base, a filler/braille
/// blank beside its script and a well-formed flag tag sequence
/// all keep matching verbatim, so rows differing only by those
/// stay distinct.
///
/// Decomposition runs on the filtered sequence, so a dropped
/// invisible char between a base letter and its combining mark
/// does not block the match, and it finishes with canonical
/// ordering (each run of combining marks stable-sorted by
/// combining class): text pasted from another platform routinely
/// spells the same visible word decomposed where the row is
/// precomposed or the reverse — macOS paste and Vietnamese text
/// with stacked marks are the everyday cases — and marks typed
/// in a non-canonical order (dot below after the circumflex it
/// canonically precedes) are the same word too. Compatibility
/// spellings are NOT folded: a ligature stays itself, so "file"
/// does not match a row spelled with the ﬁ ligature.
///
/// `is_query` distinguishes the two sides only for the newline:
/// in the document it is the row boundary and stays verbatim,
/// in the query it is a pasted line break and folds to the
/// space (a CRLF pair to one space, as the row shows it).
fn find_search_chars(text: &str, is_query: bool) -> Vec<(char, usize)> {
    let chars: Vec<(char, usize)> = text.char_indices().map(|(i, c)| (c, i)).collect();
    let plain: Vec<char> = chars.iter().map(|&(c, _)| c).collect();
    let keep_tag = openrecorder_engine::display_text::flag_tag_keep_mask(&plain);
    let decomp = icu_normalizer::properties::CanonicalDecompositionBorrowed::new();
    let mut out: Vec<(char, usize)> = Vec::with_capacity(chars.len());
    for (i, &(c, off)) in chars.iter().enumerate() {
        if keep_tag[i] {
            push_canonical(&decomp, c, off, &mut out, 0);
        } else if is_space_lookalike(c) {
            out.push((' ', off));
        } else if c.is_control() {
            // The row detail flattens every control char to a
            // space, so each one matches as the gap it shows
            // as — except the document newline, which is the
            // row boundary. A query CRLF is one pasted line
            // break, hence one space, not two.
            if c == '\n' && !is_query {
                out.push(('\n', off));
            } else if !(is_query && c == '\n' && i > 0 && plain[i - 1] == '\r') {
                out.push((' ', off));
            }
        } else if openrecorder_engine::display_text::escapes_in_context(
            c,
            i.checked_sub(1).map(|j| plain[j]),
            plain.get(i + 1).copied(),
            true,
        ) {
            // Truly invisible: drop. A width-bearing blank
            // placeholder outside its script reads as a
            // space, so it matches as one.
            if is_blank_placeholder(c) {
                out.push((' ', off));
            }
        } else {
            push_canonical(&decomp, c, off, &mut out, 0);
        }
    }
    // Canonical ordering: stable-sort each maximal run of
    // combining marks (non-zero combining class) by class. A
    // starter (class 0) blocks reordering across it, exactly as
    // in NFD. `sort_by_key` is the stable sort.
    let ccc = icu_normalizer::properties::CanonicalCombiningClassMapBorrowed::new();
    let mut i = 0;
    while i < out.len() {
        if ccc.get_u8(out[i].0) == 0 {
            i += 1;
            continue;
        }
        let start = i;
        while i < out.len() && ccc.get_u8(out[i].0) != 0 {
            i += 1;
        }
        out[start..i].sort_by_key(|&(c, _)| ccc.get_u8(c));
    }
    out
}

/// One Find match (or merged visit) in a search document: the row
/// it selects, its ordinal among that row's matches/visits, the
/// byte offset and search-char index of its start in the document,
/// and whether the document is the rows' display text (`true`) or
/// their `.mcr` serialization (`false`).
#[derive(Clone, Copy)]
struct FindMatch {
    row: usize,
    ordinal: usize,
    pos: usize,
    at: usize,
    display: bool,
}

/// A Find search document: one segment per command row, joined by
/// `'\n'` row boundaries, with each segment's byte range so a
/// match maps back to its row even when a segment itself contains
/// a newline (a raw multi-line comment in the serialization).
struct FindDocument {
    text: String,
    haystack: Vec<(char, usize)>,
    segment_ranges: Vec<(usize, usize)>,
}

impl FindDocument {
    fn new(segments: &[String]) -> Self {
        let mut text = String::new();
        let mut segment_ranges = Vec::with_capacity(segments.len());
        for segment in segments {
            let start = text.len();
            text.push_str(segment);
            segment_ranges.push((start, text.len()));
            text.push('\n');
        }
        let haystack = find_search_chars(&text, false);
        Self {
            text,
            haystack,
            segment_ranges,
        }
    }

    /// Every (possibly overlapping) match of `needle`, in document
    /// order, via Knuth-Morris-Pratt over the folded chars: a
    /// pasted over-long query against a large document must not
    /// turn into a quadratic rescan at every position. The needle
    /// never contains `'\n'` (a query line break folds to the
    /// space), so no match spans a row boundary.
    fn matches(&self, needle: &[char], fallback: &[usize], display: bool) -> Vec<FindMatch> {
        let mut out = Vec::new();
        if needle.len() > self.haystack.len() {
            return out;
        }
        let mut matched = 0_usize;
        let mut row = 0_usize;
        let mut ordinal = 0_usize;
        for (i, &(c, _)) in self.haystack.iter().enumerate() {
            while matched > 0 && c != needle[matched] {
                matched = fallback[matched - 1];
            }
            if c == needle[matched] {
                matched += 1;
            }
            if matched == needle.len() {
                let at = i + 1 - needle.len();
                let pos = self.haystack[at].1;
                while row + 1 < self.segment_ranges.len() && pos >= self.segment_ranges[row + 1].0 {
                    row += 1;
                    ordinal = 0;
                }
                out.push(FindMatch {
                    row,
                    ordinal,
                    pos,
                    at,
                    display,
                });
                ordinal += 1;
                matched = fallback[matched - 1];
            }
        }
        out
    }

    /// Does the recorded match still hold in this document — same
    /// row segment, same byte offset at the recorded search-char
    /// index, and the needle still there? Guards a repeat Find
    /// against resuming from a stale offset after the document
    /// was replaced/edited (see `AppState::find`).
    fn still_matches(&self, needle: &[char], row: usize, pos: usize, at: usize) -> bool {
        let Some(&(start, end)) = self.segment_ranges.get(row) else {
            return false;
        };
        pos >= start
            && pos < end.max(start + 1)
            && pos < self.text.len()
            && self.haystack.get(at).is_some_and(|&(_, off)| off == pos)
            && self.haystack[at..]
                .iter()
                .take(needle.len())
                .map(|&(c, _)| c)
                .eq(needle.iter().copied())
    }
}

/// The two Find search documents' per-row segments: what each row
/// shows (command name plus the detail columns, flattened to one
/// line exactly as the list renders them) and the row's `.mcr`
/// serialization. The display text is what the user reads and
/// types back — `END IF`, `DIAL-UP/VPN`, a hex colour, `Rel X =
/// 10`, an unescaped caption — while the serialization keeps the
/// spellings only the file knows (`ENDIF`, `RASCONNECT`, the
/// decimal colour, flag fields, an escaped payload), so Find
/// searches both.
fn find_row_segments(collection: &MacroCommandsCollection) -> (Vec<String>, Vec<String>) {
    let mut display = Vec::with_capacity(collection.len());
    let mut serialized = Vec::with_capacity(collection.len());
    for shared in collection.commands() {
        // Recover a poisoned lock like the serialization does —
        // skipping would silently drop the row from the search.
        let command = shared.lock().unwrap_or_else(|e| e.into_inner());
        let describe = command.describe();
        let mut columns: Vec<String> = vec![command.command_name().to_string()];
        for detail in describe.iter().skip(1).take(3) {
            // An empty detail column still leaves the later
            // columns on show (a wait with no caption, an
            // open/copy with only the second path filled in), and
            // a detail starting or ending with a blank shows that
            // blank as part of the column gap. Joining either
            // verbatim put two spaces between the name and the
            // visible text, so typing the row as it reads — one
            // space — matched nothing. Trim each column's blank
            // edges and skip columns left empty; blanks inside a
            // column stay significant.
            let detail = single_line_detail(detail.clone());
            let detail = detail.trim_matches(|c| c == ' ' || is_space_lookalike(c));
            if !detail.is_empty() {
                columns.push(detail.to_string());
            }
        }
        display.push(columns.join(" "));
        serialized.push(command.to_line());
    }
    (display, serialized)
}

/// Merge the display and serialization matches into the visit
/// sequence a repeated Find walks: rows in order, and within a
/// row as many visits as the richer of the two spellings has
/// matches. A word visible in the row and present in its
/// serialization is one visit, not two — otherwise every repeat
/// would appear to stick on the same row — while a match only
/// one spelling carries (a display label, a serialized flag)
/// still gets its own visit.
fn find_visits(display: Vec<FindMatch>, serialized: Vec<FindMatch>) -> Vec<FindMatch> {
    let mut visits = Vec::new();
    let (mut d, mut s) = (0_usize, 0_usize);
    while d < display.len() || s < serialized.len() {
        let row = match (display.get(d), serialized.get(s)) {
            (Some(a), Some(b)) => a.row.min(b.row),
            (Some(a), None) => a.row,
            (None, Some(b)) => b.row,
            (None, None) => break,
        };
        let d_start = d;
        while d < display.len() && display[d].row == row {
            d += 1;
        }
        let s_start = s;
        while s < serialized.len() && serialized[s].row == row {
            s += 1;
        }
        let (d_group, s_group) = (&display[d_start..d], &serialized[s_start..s]);
        for ordinal in 0..d_group.len().max(s_group.len()) {
            visits.push(
                d_group
                    .get(ordinal)
                    .copied()
                    .unwrap_or_else(|| s_group[ordinal]),
            );
        }
    }
    visits
}

impl AppState {
    /// Fresh state: default settings, empty recent list, no persistence —
    /// the test-friendly constructor. Use [`AppState::load`] in the app.
    pub fn new() -> Self {
        let mut collection = MacroCommandsCollection::new();
        // Document model = `listCommands.Items`: PLAY MACRO stays a
        // single row; inlining only happens in the per-play collection
        // (`playback_collection`). The parser is still installed so the
        // playback view can expand children.
        collection.set_inline_play_macro(false);
        // `PlayMacroCommand.GetCommandsCollection` ->
        // `ReadCommandsFromFile` throws on the first bad child line and the
        // whole child contributes NOTHING (the exception propagates out of
        // `Add`). `parse_commands(..).unwrap_or_default()` mirrors that:
        // strict all-or-nothing, empty on error — no partial child.
        collection.set_parser(FileMacroParser::new(|text: &str| {
            mcr::parse_commands(text).unwrap_or_default()
        }));
        // `_commands` is a plain `List<MacroCommand>` — the document
        // collection has NO `MacroCommandsCollection` message handler, so
        // duplicate LABELs never warn on open/import/record/paste. The
        // warning exists only inside the per-play `playback_collection`
        // (wired in `record_play::start_playback`).
        let settings = Settings::default();
        Self {
            collection,
            standard_toolbar_visible: settings.standart_toolbar,
            insert_toolbar_visible: settings.insert_toolbar,
            settings,
            selection: Vec::new(),
            current: None,
            selection_anchor: None,
            marquee_snapshot: None,
            undo: UndoEngine::default(),
            file_path: None,
            title_set: false,
            title_license_suffix: true,
            dirty: false,
            saved_text: Some(String::new()),
            file_watch: None,
            clipboard_text: String::new(),
            clipboard_rows: Vec::new(),
            clipboard_host: None,
            recent_files: Vec::new(),
            persist_recent: false,
            persist_settings: false,
            is_admin: false,
            is_licensed: false,
            license_title_suffix: " (UNLICENSED)".to_string(),
            pending_dialog: None,
            pending_dialog_presented: false,
            pending_heal_enabled: false,
            next_dialog_id: 1,
            pending_record_mode: None,
            pending_record_at: None,
            record_replace_rollback: None,
            pending_ensure_visible: None,
            pending_removal_positions: None,
            pending_reorder_origin: None,
            x_times_restore: None,
            type_buf: String::new(),
            type_at: std::time::Instant::now() - std::time::Duration::from_secs(60),
            transport_live: false,
            modal_dialogs_open: 0,
            last_find: None,
            find_query: String::new(),
        }
    }

    /// App constructor: loads settings + recent files from
    /// `settings_store` and persists recent-file updates.
    pub fn load() -> Self {
        let mut state = Self::new();
        state.settings = settings_store::load_settings();
        state.standard_toolbar_visible = state.settings.standart_toolbar;
        state.insert_toolbar_visible = state.settings.insert_toolbar;
        state.recent_files = settings_store::load_recent_files();
        state.persist_recent = true;
        state.persist_settings = true;
        state
    }

    // ---------- accessors ---------------------------------------------------

    pub fn collection(&self) -> &MacroCommandsCollection {
        &self.collection
    }

    /// Direct collection access for the dialog layer — mutations through
    /// it bypass dirty tracking, so call [`AppState::touch`] afterwards
    /// (C# marks `WasChanged` inside the edit-form save path). Taking
    /// the mutable handle ends any live type-ahead search: the rows may
    /// change under the anchor, and there is no later hook to notice.
    /// (Read-only access goes through [`AppState::collection`] and
    /// keeps the buffer.)
    pub fn collection_mut(&mut self) -> &mut MacroCommandsCollection {
        self.reset_type_ahead();
        &mut self.collection
    }

    /// Mark the document dirty (dialog OK path, external edits).
    pub fn touch(&mut self) {
        self.dirty = true;
    }

    /// `BaseEditForm.btnOk_Click` sets `mainForm.WasChanged = true`
    /// BEFORE `SaveCommand()` runs — so a rejected validation still
    /// dirties the document, and the flag survives a later Cancel.
    /// For the insert flow the pending row's `was_dirty` snapshot is
    /// advanced too, so insert-Cancel's restore keeps the dirty flag
    /// exactly like the specified (which never resets `WasChanged`).
    pub fn note_dialog_ok_attempt(&mut self) {
        self.dirty = true;
        if let Some(PendingDialog::Insert { was_dirty, .. }) = &mut self.pending_dialog {
            *was_dirty = true;
        }
    }

    /// Dirty-mark for mutations that can legally run while an insert
    /// dialog is pending (the record merge). Bumps the pending row's
    /// `was_dirty` snapshot too, so insert-Cancel's restore keeps the
    /// flag — `WasChanged` is never reset by the cancel path.
    fn note_pending_safe_dirty(&mut self) {
        self.dirty = true;
        if let Some(PendingDialog::Insert { was_dirty, .. }) = &mut self.pending_dialog {
            *was_dirty = true;
        }
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    pub fn settings_mut(&mut self) -> &mut Settings {
        &mut self.settings
    }

    pub fn file_path(&self) -> Option<&Path> {
        self.file_path.as_deref()
    }

    pub fn dirty(&self) -> bool {
        self.dirty
    }

    /// App tick reports recording/playback liveness so `dispatch` can
    /// refuse undo/redo while the specified owner would be hidden.
    pub fn set_transport_live(&mut self, live: bool) {
        self.transport_live = live;
    }

    /// `_dirty && !ConfirmDiscard()` gate — true when the next
    /// destructive op needs the "Changes are not saved!" prompt.
    pub fn needs_discard_confirm(&self) -> bool {
        self.dirty
    }

    pub fn selection(&self) -> &[usize] {
        &self.selection
    }

    /// Replace the selection (sorted, deduped, clamped to the list).
    /// An external selection move ends any live type-ahead search
    /// (the search's own move writes the fields directly, so prefix
    /// extension is unaffected).
    pub fn set_selection(&mut self, indices: &[usize]) {
        self.reset_type_ahead();
        let len = self.collection.len();
        self.selection = indices.iter().copied().filter(|&i| i < len).collect();
        self.selection.sort_unstable();
        self.selection.dedup();
    }

    /// Row a Shift-extend (Shift+arrow/Space/click) ranges from:
    /// the recorded anchor, else the focused row (anchor gone but
    /// focus survives — insert-Cancel clears it, deleting the
    /// anchor row drops it), else the head of the current
    /// selection. The last step matters after the menu selection
    /// ops (Select all / by type / Invert), which set the
    /// selection without touching focus or anchor: from a
    /// no-focus state (fresh open, empty-area click) there is
    /// neither, and ranging from the extend target instead
    /// collapsed the whole selection onto that single row.
    /// Out-of-range candidates are skipped so a stale anchor can
    /// never range in phantom rows past the end of the list.
    fn shift_anchor(&self, fallback: usize) -> usize {
        let len = self.collection.len();
        [
            self.selection_anchor,
            self.current,
            self.selection.first().copied(),
        ]
        .into_iter()
        .flatten()
        .find(|&i| i < len)
        .unwrap_or(fallback)
    }

    /// Native `ListView` keyboard navigation (`listCommands` Details
    /// view): Up/Down/PageUp/PageDown/Home/End move the focused item.
    /// `key` codes match `command_list.slint` (0=Up 1=Down 2=PageUp
    /// 3=PageDown 4=Home 5=End), `mods` bits 1=Ctrl 2=Shift (3=Ctrl+Shift).
    /// Plain arrows collapse the selection to the target (the desktop UI
    /// moves focus and selection follows), Ctrl moves focus only,
    /// Shift extends the range from `selection_anchor`. Ctrl+Shift
    /// behaves like Shift — Shift wins over Ctrl, matching comctl32
    /// `LISTVIEW_KeySelection` (Explorer semantics) and `space_key`
    /// below; the old order (Ctrl first) silently gave mods=3 the
    /// focus-only behaviour instead of extending the selection.
    ///
    /// PageUp/PageDown follow Wine comctl32 `LISTVIEW_KeySelection`:
    /// they anchor on the topmost *visible* row (`topidx`), not the
    /// focused one — PageUp jumps to `topidx` (or one page above it
    /// when already there), PageDown to `topidx + cnt - 1` (or one
    /// more page when the focus sits on that last visible row).
    pub fn navigate_key(&mut self, key: i32, mods: i32, page: f32, top: i32) {
        // `ShowDialog` disables the owner — arrow/Page/Home/End keys
        // can't move focus/selection while a dialog is open (DOC-7/UI-1:
        // the Slint list stays clickable otherwise). Same guard as the
        // mutation paths (`delete_selected`, `reorder_drag`).
        if self.pending_dialog_blocks() || self.transport_live {
            return;
        }
        // Arrow/Page/Home/End ends any live search, even clamped
        // at the edge with no visible move.
        self.reset_type_ahead();
        let len = self.collection.len();
        if len == 0 {
            return;
        }
        let page = (page.max(1.0)) as i64;
        let top = (top.max(0)) as i64;
        // Nothing focused yet: the desktop UI picks an edge item — Down-ish
        // keys land on the first row, Up-ish on the last.
        let cur = match self.current.or_else(|| self.selection.first().copied()) {
            Some(c) => c as i64,
            None => match key {
                0 | 2 => len as i64,
                _ => -1,
            },
        };
        let target = match key {
            0 => cur - 1, // Up
            1 => cur + 1, // Down
            2 => {
                // PageUp (comctl32 LISTVIEW_KeySelection)
                if cur == top {
                    top - page + 1
                } else {
                    top
                }
            }
            3 => {
                // PageDown
                if cur == top + page - 1 {
                    cur + page - 1
                } else {
                    top + page - 1
                }
            }
            4 => 0,              // Home
            _ => len as i64 - 1, // End
        }
        .clamp(0, len as i64 - 1) as usize;
        if mods & 2 != 0 {
            // Shift (and Ctrl+Shift — Shift wins over Ctrl, comctl32):
            // extend from the anchor through the target.
            // Anchor can be gone while focus survives (insert-Cancel
            // clears it, deleting the anchor row drops it), and a
            // menu selection op can leave a selection with neither:
            // extend from the focused row / selection head like
            // comctl32, not collapse onto the target.
            let anchor = self.shift_anchor(target) as i64;
            // Record the resolved anchor: when it came from the
            // focused row / selection head, leaving it unset made
            // the next Shift+arrow re-resolve from the row focus
            // just moved to, sliding the range instead of
            // extending it.
            self.selection_anchor = Some(anchor as usize);
            let (lo, hi) = (anchor.min(target as i64), anchor.max(target as i64));
            self.selection = (lo..=hi).map(|i| i as usize).collect();
            self.current = Some(target);
            return;
        }
        if mods & 1 != 0 {
            // Ctrl: focus moves, selection untouched.
            self.current = Some(target);
            return;
        }
        self.selection = vec![target];
        self.selection_anchor = Some(target);
        self.current = Some(target);
    }

    /// `listCommands` VK_SPACE — Wine comctl32 `LISTVIEW_KeySelection`
    /// with `nItem` = the focused row. No modifiers collapse the
    /// selection to it (anchor follows); Ctrl+Space toggles the row in
    /// the selection (anchor follows only when it becomes selected);
    /// Shift+Space range-selects `anchor..=focused` — Shift wins over
    /// Ctrl, matching comctl32. No-op when nothing is focused.
    /// `mods` bits match `navigate_key` (1=Ctrl 2=Shift).
    pub fn space_key(&mut self, mods: i32) {
        // Owner-disabled while a dialog is open (DOC-7/UI-1) — same guard
        // as `navigate_key`; without it Space toggles the selection under
        // an open edit dialog.
        if self.pending_dialog_blocks() || self.transport_live {
            return;
        }
        // Mid-search, plain Space is a search character, not a
        // selection collapse: command names contain spaces ("IF
        // WINDOW EXISTS"), and Slint's Space KeyBinding wins over
        // the list's key-pressed handler, so the space never reaches
        // `type_ahead` on its own. A standalone Space (no live
        // buffer) keeps the comctl32 collapse below.
        if mods == 0 && self.type_ahead_active() {
            self.type_ahead(" ");
            return;
        }
        // Space as a selection key (not a search character) ends
        // any live/expired-but-uncleared search.
        self.reset_type_ahead();
        let len = self.collection.len();
        let Some(cur) = self.current else {
            return;
        };
        if cur >= len {
            return;
        }
        if mods & 2 != 0 {
            // Shift+Space: extend the range from the anchor through
            // the focused row (same semantics as Shift+arrow).
            let anchor = self.shift_anchor(cur) as i64;
            self.selection_anchor = Some(anchor as usize);
            let (lo, hi) = (anchor.min(cur as i64), anchor.max(cur as i64));
            self.selection = (lo..=hi).map(|i| i as usize).collect();
            return;
        }
        if mods & 1 != 0 {
            // Ctrl+Space: toggle the focused row in the selection.
            if self.selection.contains(&cur) {
                self.selection.retain(|&i| i != cur);
            } else {
                self.selection.push(cur);
                self.selection.sort_unstable();
                self.selection_anchor = Some(cur);
            }
            return;
        }
        // Plain Space: collapse the selection to the focused row.
        self.selection = vec![cur];
        self.selection_anchor = Some(cur);
    }

    /// Drop the incremental-search buffer after an intervening
    /// user action (see the `type_buf` field doc). The next typed
    /// char starts a fresh search from wherever the action left
    /// the focus. NOT called from `type_ahead`'s own selection
    /// move or the mid-search Space extension — those are the
    /// search itself, not an intervention.
    fn reset_type_ahead(&mut self) {
        self.type_buf.clear();
    }

    /// Whether a type-ahead buffer is live (non-empty, within the
    /// 1s incremental-search window).
    fn type_ahead_active(&self) -> bool {
        !self.type_buf.is_empty()
            && self.type_at.elapsed() <= std::time::Duration::from_millis(1000)
    }

    /// `listCommands` ListView incremental search (type-ahead): printable
    /// chars build a prefix buffer (1s reset; a repeated final char
    /// restarts so "mmm" cycles M-commands). Each keystroke moves
    /// focus+selection to the next row — wrapping, searched after the
    /// current item — whose CommandName starts with the buffer,
    /// case-insensitively. Returns true when the key text was printable.
    pub fn type_ahead(&mut self, text: &str) -> bool {
        // Owner-disabled while a dialog is open (DOC-7/UI-1) — the key
        // must reach the dialog, not jump the list focus underneath it.
        // `false` so Slint doesn't swallow the keystroke, and the
        // type-ahead buffer/timer are left untouched.
        if self.pending_dialog_blocks() || self.transport_live {
            return false;
        }
        // Space joins the buffer only mid-search (multi-word command
        // names); a leading/standalone space is the selection key
        // and must fall through unconsumed. A space separator (NBSP
        // and the other Unicode spaces) folds to that same Space:
        // command names spell their blanks with a plain Space, and
        // a typed separator (Shift+Space on typographic layouts, an
        // IME commit) is the user spelling the blank — dropping it
        // left a needle with the blank missing ("ifc" for
        // "IF CLIPBOARD...") that could never match until the
        // timeout. It obeys the same mid-search-only rule below.
        // Command names are plain ASCII, so the ASCII-graphic
        // filter also drops the whole shared invisible set (soft
        // hyphen, bidi marks, zero-width format chars, tag chars,
        // Hangul fillers, the braille blank, variation selectors,
        // private-use named-key text) instead of letting a typed
        // one poison the prefix until the timeout — script-context
        // spellings drop too, since no command name contains them.
        // An event with nothing typeable falls through below
        // without touching the buffer or its timer.
        let chars: Vec<char> = text
            .chars()
            .filter_map(|c| {
                if c.is_ascii_graphic() || c == ' ' {
                    Some(c)
                } else if crate::menu_nav::is_space_separator(c) {
                    Some(' ')
                } else {
                    None
                }
            })
            .collect();
        if chars.is_empty() || (chars.iter().all(|c| *c == ' ') && !self.type_ahead_active()) {
            return false;
        }
        let len = self.collection.len();
        if len == 0 {
            return true;
        }
        if self.type_at.elapsed() > std::time::Duration::from_millis(1000) {
            self.type_buf.clear();
        }
        self.type_at = std::time::Instant::now();
        for c in chars {
            if c == ' ' && self.type_buf.is_empty() {
                continue;
            }
            let lc = c.to_ascii_lowercase();
            // A run of the same char restarts the search so repeats
            // cycle through matches ("ddd" -> next D* row each time).
            if self.type_buf.chars().all(|b| b == lc) {
                self.type_buf.clear();
            }
            self.type_buf.push(lc);
        }
        let needle = self.type_buf.clone();
        // Nothing focused/selected (fresh open/new): the search
        // starts at the first row, like `navigate_key`'s edge
        // handling — defaulting to row 0 and searching *after* it
        // skipped a matching first row until wrap-around.
        let focused = self.current.or_else(|| self.selection.first().copied());
        let cur = focused.unwrap_or(len - 1);
        // Extending the buffer ("d" -> "de" -> "del") must stay on
        // the row the shorter prefix already landed on while it still
        // matches — searching after it on every keystroke ping-pongs
        // between same-prefix rows and never settles. A fresh or
        // same-char-restarted buffer (length 1) still cycles to the
        // next match like the native incremental search.
        if needle.len() > 1 && focused.is_some() && cur < len {
            let name = self.collection.get(cur).map(|c| {
                c.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .command_name()
                    .to_lowercase()
            });
            if name.is_some_and(|n| n.starts_with(&needle)) {
                self.selection = vec![cur];
                self.selection_anchor = Some(cur);
                self.current = Some(cur);
                return true;
            }
        }
        for off in 1..=len {
            let i = (cur + off) % len;
            let name = self.collection.get(i).map(|c| {
                c.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .command_name()
                    .to_lowercase()
            });
            if name.is_some_and(|n| n.starts_with(&needle)) {
                self.selection = vec![i];
                self.selection_anchor = Some(i);
                self.current = Some(i);
                return true;
            }
        }
        true
    }

    /// `command-current-index` — the focused row (Enter/Backspace target).
    pub fn current_index(&self) -> Option<usize> {
        self.current
    }

    /// Queue a the desktop UI `EnsureVisible(index)` — consumed by the shell
    /// tick once the refreshed rows are published.
    pub fn request_ensure_visible(&mut self, index: usize) {
        self.pending_ensure_visible = Some(index);
    }

    /// Take the pending `EnsureVisible` target, if any.
    pub fn take_ensure_visible(&mut self) -> Option<usize> {
        self.pending_ensure_visible.take()
    }

    /// Take the pre-removal indices recorded by the last
    /// removal-only undo/redo, if any (see
    /// `pending_removal_positions`).
    pub fn take_pending_removal_positions(&mut self) -> Option<Vec<usize>> {
        self.pending_removal_positions.take()
    }

    /// Record the pre-reorder document order for the shell
    /// tick's reveal (see `pending_reorder_origin`), unless an
    /// earlier reorder since the last tick already recorded it
    /// — composing against that order is what makes a rapid
    /// move+undo or undo+redo resolve back to the starting row.
    fn note_reorder_origin(&mut self) {
        if self.pending_reorder_origin.is_none() {
            self.pending_reorder_origin = Some(self.collection.commands().to_vec());
        }
    }

    /// Take the reorder reveal candidates recorded by the last
    /// reorder, if any (see `pending_reorder_origin`):
    /// `(before, after)` index pairs for every selected row
    /// plus the anchor and focused rows (either can sit outside
    /// the selection), and the priority row's after-index —
    /// the anchor, falling back to the focus. When the span is
    /// taller than the viewport the anchor is the reference the
    /// reveal keeps in view; after a reorder undo/redo the
    /// anchor, focus and selection head coincide. Rows inserted
    /// since the snapshot have no before-index and are not
    /// candidates; a rebuilt list drops the snapshot (see
    /// `clear_list_view_state`).
    pub fn take_pending_reorder_candidates(
        &mut self,
    ) -> Option<(Vec<(usize, usize)>, Option<usize>)> {
        let origin = self.pending_reorder_origin.take()?;
        let before: std::collections::HashMap<usize, usize> = origin
            .iter()
            .enumerate()
            .map(|(i, row)| (Arc::as_ptr(row) as *const () as usize, i))
            .collect();
        let mut candidates: Vec<(usize, usize)> = Vec::new();
        for after in self
            .selection
            .iter()
            .copied()
            .chain(self.selection_anchor)
            .chain(self.current)
        {
            if candidates.iter().any(|&(_, seen)| seen == after) {
                continue;
            }
            if let Some(cmd) = self.collection.get(after) {
                let ptr = Arc::as_ptr(cmd) as *const () as usize;
                if let Some(&before_idx) = before.get(&ptr) {
                    candidates.push((before_idx, after));
                }
            }
        }
        Some((candidates, self.selection_anchor.or(self.current)))
    }

    /// Move the focused row from outside the list's own input paths —
    /// ends any live type-ahead search, like [`AppState::set_selection`].
    pub fn set_current_index(&mut self, index: Option<usize>) {
        self.reset_type_ahead();
        self.current = index.filter(|&i| i < self.collection.len());
    }

    pub fn undo_engine(&self) -> &UndoEngine {
        &self.undo
    }

    pub fn clipboard_text(&self) -> &str {
        &self.clipboard_text
    }

    /// Seed the internal clipboard buffer (test fallback only — the OS
    /// clipboard host takes precedence when installed).
    pub fn set_clipboard_text(&mut self, text: impl Into<String>) {
        self.clipboard_text = text.into();
        // Seeded text is not this app's copy — no remembered rows
        // describe it, so paste parses it as text.
        self.clipboard_rows.clear();
    }

    /// Install the OS clipboard backing used by cut/copy/paste — the app
    /// passes `RecorderApp::host()`; tests leave it `None`.
    pub fn set_clipboard_host(&mut self, host: Arc<dyn PlatformHost>) {
        self.clipboard_host = Some(host);
    }

    pub fn recent_files(&self) -> &[PathBuf] {
        &self.recent_files
    }

    pub fn standard_toolbar_visible(&self) -> bool {
        self.standard_toolbar_visible
    }

    pub fn insert_toolbar_visible(&self) -> bool {
        self.insert_toolbar_visible
    }

    /// `UpdateNeedsCommands` + title/file-path/recent-files — the
    /// `main_window.slint` in-properties bundle.
    pub fn menu_state(&self) -> MenuState {
        MenuState {
            undo_enabled: self.undo.undo_enabled(),
            redo_enabled: self.undo.redo_enabled(),
            has_commands: !self.collection.is_empty(),
            standard_toolbar_visible: self.standard_toolbar_visible,
            insert_toolbar_visible: self.insert_toolbar_visible,
            is_admin: self.is_admin,
            is_licensed: self.is_licensed,
            recent_files: self.recent_files.clone(),
            // Display only: the title (OS title + custom caption)
            // gets one bounded escaped line, so a newline/control/
            // bidi/zero-width char in the name cannot forge or
            // reorder it and an extreme-length path cannot hand
            // the titlebar an unbounded string. The stored path
            // stays verbatim for open/save/scheduler use, and an
            // ordinary path renders exactly as before.
            file_path: self
                .file_path
                .as_ref()
                .map(|p| crate::dialog_text::bounded_title_path_line(&p.to_string_lossy()))
                .unwrap_or_default(),
            title_set: self.title_set,
            title_license_suffix: self.title_license_suffix,
            title_suffix: self.license_title_suffix.clone(),
            hk_record: crate::hotkey::menu_label(
                self.settings.record_key,
                self.settings.record_key_mod.0,
            ),
            hk_play: crate::hotkey::menu_label(
                self.settings.pause_play_key,
                self.settings.pause_play_key_mod.0,
            ),
            hk_step: crate::hotkey::menu_label(
                self.settings.step_by_step_play_key,
                self.settings.step_by_step_play_key_mod.0,
            ),
        }
    }

    // ---------- serialization helpers (C# SerializeCommands) ---------------

    /// `SerializeCommands`: `ToString()` + `'\n'` per command.
    fn serialize_commands(cmds: &[SharedCommand]) -> String {
        let mut out = String::new();
        for cmd in cmds {
            let c = cmd.lock().unwrap_or_else(|e| e.into_inner());
            out.push_str(&c.to_line());
            out.push('\n');
        }
        out
    }

    /// C# delete payload: `string.Join("\n", ToString())` — NO trailing
    /// newline (asymmetric with the add payload, kept verbatim).
    fn serialize_joined(cmds: &[SharedCommand]) -> String {
        cmds.iter()
            .map(|cmd| cmd.lock().unwrap_or_else(|e| e.into_inner()).to_line())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Re-parse an undo payload — `ReadCommandsFromMultilineString`
    /// (no `<int> : ` delay prefix). Falls back to per-line lenient parsing
    /// so one bad line can't nuke the whole undo.
    fn deserialize_commands(text: &str) -> Vec<SharedCommand> {
        if let Ok(cmds) = mcr::parse_multiline(text) {
            return cmds;
        }
        text.split('\n')
            .map(|l| l.trim_end_matches('\r'))
            .filter(|l| !l.trim().is_empty())
            .filter_map(|line| {
                mcr::parse_multiline(line).ok().and_then(|mut v| {
                    if v.len() == 1 {
                        Some(v.remove(0))
                    } else {
                        None
                    }
                })
            })
            .collect()
    }

    /// Locate a `SharedCommand`'s current index by `Arc` identity — used
    /// after dialog OK/Cancel where the row may have shifted.
    fn index_of_command(&self, command: &SharedCommand) -> Option<usize> {
        self.collection
            .commands()
            .iter()
            .position(|c| Arc::ptr_eq(c, command))
    }

    // ---------- undo/redo ----------------------------------------------------

    /// `UndoDeleteAt` removal (undo of an add / redo of a delete).
    /// The logged index goes stale when a non-undoable move/drag
    /// reorders rows between the log and the undo — removing
    /// `index..index+count` blindly then deletes an innocent
    /// neighbour and leaves the added/restored rows behind. Only
    /// remove rows whose serialization still matches the logged
    /// payload: prefer the logged index, else the first contiguous
    /// exact match; no match (rows edited/moved apart since) is a
    /// no-op like the shrunk-list case, never a wrong-row delete.
    /// Returns the first removed index (for neighbour selection
    /// after a removal-only undo/redo), `None` when nothing left.
    /// Record pre-removal indices for the shell tick's reveal,
    /// composing with any not yet consumed (rapid repeated
    /// undo/redo between ticks): the new positions index the
    /// document after the earlier removal, so map them back to
    /// the original indices before unioning.
    fn note_removal_positions(&mut self, positions: &[usize]) {
        match &mut self.pending_removal_positions {
            None => self.pending_removal_positions = Some(positions.to_vec()),
            Some(existing) => {
                let mut merged = existing.clone();
                for &pos in positions {
                    let mut orig = pos;
                    for &earlier in existing.iter() {
                        if earlier <= orig {
                            orig += 1;
                        }
                    }
                    merged.push(orig);
                }
                merged.sort_unstable();
                merged.dedup();
                *existing = merged;
            }
        }
    }

    fn remove_payload_rows(&mut self, action: &UndoAction) -> Option<usize> {
        self.remove_logged_rows(&action.rows, &action.commands_str, action.index)
    }

    /// [`Self::remove_payload_rows`] for an explicit row set — the
    /// deleted half of a replace entry on redo.
    fn remove_logged_rows(
        &mut self,
        rows: &[Weak<Mutex<dyn MacroCommand>>],
        commands_str: &str,
        index: usize,
    ) -> Option<usize> {
        // Identity first: the exact rows this action added/restored,
        // wherever they now sit and however they were edited since.
        // None resolving (document replaced under the entry) is a
        // no-op, never a neighbour delete.
        if !rows.is_empty() {
            // One pass over the document with a pointer set —
            // resolving each logged row with `position_of` made
            // undoing a large paste/import/record (or redoing a
            // large delete) quadratic in the macro size. Only the
            // first occurrence of each logged identity is removed,
            // matching the old per-row lookup.
            let wanted: std::collections::HashSet<usize> = rows
                .iter()
                .map(|row| row.as_ptr() as *const () as usize)
                .collect();
            let mut seen: std::collections::HashSet<usize> =
                std::collections::HashSet::with_capacity(wanted.len());
            let indices: Vec<usize> = self
                .collection
                .commands()
                .iter()
                .enumerate()
                .filter_map(|(i, cmd)| {
                    let ptr = Arc::as_ptr(cmd) as *const () as usize;
                    (wanted.contains(&ptr) && seen.insert(ptr)).then_some(i)
                })
                .collect();
            if indices.is_empty() {
                return None;
            }
            let removed: Vec<SharedCommand> = indices
                .iter()
                .filter_map(|&i| self.collection.get(i).cloned())
                .collect();
            indent_note_remove_indices(&self.collection, &indices, &removed);
            self.collection.remove_indices(&indices);
            self.remap_after_remove_indices(&indices);
            self.note_removal_positions(&indices);
            indent_redraw_from(&self.collection, indices[0]);
            return Some(indices[0]);
        }
        let payload: Vec<&str> = commands_str.split('\n').filter(|l| !l.is_empty()).collect();
        let count = payload.len();
        if count == 0 || count > self.collection.len() {
            return None;
        }
        let matches_at = |at: usize| {
            at + count <= self.collection.len()
                && payload.iter().enumerate().all(|(offset, line)| {
                    self.collection.get(at + offset).is_some_and(|cmd| {
                        cmd.lock().unwrap_or_else(|e| e.into_inner()).to_line() == *line
                    })
                })
        };
        let at = if matches_at(index) {
            index
        } else if let Some(at) = (0..=self.collection.len() - count).find(|&at| matches_at(at)) {
            at
        } else {
            return None;
        };
        // `DeleteAt` removes the items, then
        // `RedrawListViewIndent(index)` — the stored indents
        // of the removed rows leave with them.
        let removed: Vec<SharedCommand> = (at..at + count)
            .filter_map(|i| self.collection.get(i).cloned())
            .collect();
        indent_note_remove_range(&self.collection, at, &removed);
        self.collection.remove_range(at, at + count);
        self.remap_after_remove(at, count);
        self.note_removal_positions(&(at..at + count).collect::<Vec<_>>());
        indent_redraw_from(&self.collection, at);
        Some(at)
    }

    /// Re-insert deleted rows at their original indices —
    /// ascending inserts into the surviving rows rebuild the exact
    /// prior document, non-contiguous selection included.
    /// Contiguous runs go in as one block so undoing a large
    /// contiguous delete stays a single splice, not a per-row
    /// memmove. With no recorded indices the payload goes in as
    /// one block at `fallback`. Restored rows that could not
    /// come back drop out of `cmds`; any surplus restored rows go
    /// in as one block at the first deleted index. Returns the
    /// first restored index (for indent redraw / ensure-visible)
    /// plus the actual index of every restored row — logged
    /// indices can clamp against a shrunken list and surplus rows
    /// shift the paired ones, so re-selecting the logged indices
    /// verbatim could select innocent neighbours.
    fn restore_deleted_rows(
        &mut self,
        cmds: &[SharedCommand],
        indices: &[usize],
        fallback: usize,
    ) -> (usize, Vec<usize>) {
        let first = indices.first().copied().unwrap_or(fallback);
        let mut positions: Vec<usize> = Vec::with_capacity(cmds.len());
        // Record one inserted run, shifting already-recorded
        // positions the insert lands in front of (surplus block).
        fn note_insert(positions: &mut Vec<usize>, at: usize, count: usize) {
            for p in positions.iter_mut() {
                if *p >= at {
                    *p += count;
                }
            }
            positions.extend(at..at + count);
        }
        if indices.is_empty() {
            let at = fallback.min(self.collection.len());
            indent_note_insert(&self.collection, at, cmds);
            self.collection.insert_range_at(at, cmds.iter().cloned());
            self.remap_after_insert(at, cmds.len());
            note_insert(&mut positions, at, cmds.len());
            return (first, positions);
        }
        let paired = cmds.len().min(indices.len());
        let mut start = 0;
        while start < paired {
            let mut end = start;
            while end + 1 < paired && indices[end + 1] == indices[end] + 1 {
                end += 1;
            }
            let at = indices[start].min(self.collection.len());
            let run = &cmds[start..=end];
            indent_note_insert(&self.collection, at, run);
            self.collection.insert_range_at(at, run.iter().cloned());
            self.remap_after_insert(at, run.len());
            note_insert(&mut positions, at, run.len());
            start = end + 1;
        }
        if cmds.len() > indices.len() {
            let extra = &cmds[indices.len()..];
            let at = first.min(self.collection.len());
            indent_note_insert(&self.collection, at, extra);
            self.collection.insert_range_at(at, extra.iter().cloned());
            self.remap_after_insert(at, extra.len());
            note_insert(&mut positions, at, extra.len());
        }
        (first, positions)
    }

    /// Undo/redo re-selects the rows it just brought back — the
    /// selection the original delete/cut/paste-replace removed, or
    /// the rows a redo re-inserts — with anchor/focus on the first
    /// one. Without this the selection stayed empty (or on a
    /// survivor clicked after the delete), so the next
    /// edit/copy/delete silently acted on the wrong row or
    /// nothing. An empty restore (no rows came back)
    /// leaves the surviving selection untouched.
    fn select_restored_rows(&mut self, positions: &[usize]) {
        let len = self.collection.len();
        let mut sel: Vec<usize> = positions.iter().copied().filter(|&i| i < len).collect();
        sel.sort_unstable();
        sel.dedup();
        if sel.is_empty() {
            return;
        }
        self.selection_anchor = sel.first().copied();
        self.current = sel.first().copied();
        self.selection = sel;
    }

    /// A removal that brings no rows back to re-select — direct
    /// delete/cut, or removal-only undo/redo (undo of an
    /// add/insert/paste, redo of a delete/cut) — usually removed
    /// the selection itself; leaving it empty made the next
    /// edit/copy/delete/play-from-cursor silently
    /// act on nothing. Like a conventional editor, select the
    /// neighbour that slid into the first removal position
    /// (clamped to the new last row), anchor/focus on it; an
    /// emptied list keeps no selection. A surviving selection is
    /// left exactly as remapped — only a lost anchor/focus is
    /// re-pointed at its first row so they stay consistent. Its
    /// reveal is not queued here: the recorded removal positions
    /// (`pending_removal_positions`) let the shell tick reveal it
    /// only if the removal itself slid it above the viewport.
    fn select_neighbour_after_removal(&mut self, first_removed: usize) {
        if self.selection.is_empty() {
            let len = self.collection.len();
            if len == 0 {
                self.selection_anchor = None;
                self.current = None;
                return;
            }
            let at = first_removed.min(len - 1);
            self.selection = vec![at];
            self.selection_anchor = Some(at);
            self.current = Some(at);
            self.pending_ensure_visible = Some(at);
            return;
        }
        let first = self.selection[0];
        if self.selection_anchor.is_none() {
            self.selection_anchor = Some(first);
        }
        if self.current.is_none() {
            self.current = Some(first);
        }
    }

    /// Finish the [`MoveIndent`] records for a reorder that just
    /// happened: pair each affected row's pre-move stored indent
    /// (captured by the caller) with its post-move value, read
    /// back by identity so a swapped neighbour's reset to 0 is
    /// what redo re-applies.
    fn move_indent_records(&self, before: &[(SharedCommand, i32)]) -> Vec<MoveIndent> {
        let after = indent_snapshot(&self.collection);
        before
            .iter()
            .map(|(row, before)| MoveIndent {
                row: Arc::downgrade(row),
                before: *before,
                after: self
                    .collection
                    .position_of(row)
                    .and_then(|pos| after.get(pos).copied())
                    .unwrap_or(*before),
            })
            .collect()
    }

    /// Undo/redo of a reorder: extract the moved rows (by
    /// identity) and re-insert each at its target index. Unmoved
    /// rows keep their relative order and fill the gaps, so this
    /// rebuilds the exact arrangement — including a
    /// non-contiguous drag selection. Rows that left the document
    /// (identity no longer resolves) are skipped rather than
    /// disturbing a neighbour. The moved rows become the
    /// selection, anchor/focus on the first, like a restore.
    fn apply_logged_move(&mut self, action: &UndoAction, targets: &[usize], undoing: bool) {
        // Resolve every moved row's live position first: extracting
        // them all and re-inserting at the targets ascending
        // rebuilds the exact arrangement (sequential single-row
        // moves land wrong when targets interleave with current
        // positions, e.g. a non-contiguous drag redo).
        let mut pairs: Vec<(usize, usize, SharedCommand)> = action
            .rows
            .iter()
            .zip(targets)
            .filter_map(|(row, &target)| {
                let cmd = row.upgrade()?;
                let pos = self.collection.position_of(&cmd)?;
                Some((pos, target, cmd))
            })
            .collect();
        if pairs.is_empty() {
            return;
        }
        let placed: Vec<usize> = pairs.iter().map(|&(_, target, _)| target).collect();
        if pairs.iter().all(|&(pos, target, _)| pos == target) {
            // Order already matches (e.g. moved back by hand), but
            // the recorded indents may still be the other side's.
            self.restore_move_indents(action, undoing);
            self.select_restored_rows(&placed);
            return;
        }
        self.note_reorder_origin();
        // Stored indents travel with their rows, as in drag-drop.
        let moves: Vec<(usize, usize)> = pairs
            .iter()
            .map(|&(pos, target, _)| (pos, target))
            .collect();
        indent_note_move_many(&self.collection, &moves);
        let positions: Vec<usize> = pairs.iter().map(|&(pos, _, _)| pos).collect();
        self.collection.remove_indices(&positions);
        pairs.sort_by_key(|&(_, target, _)| target);
        for (_, target, cmd) in pairs {
            self.collection.insert_at(target, cmd);
        }
        self.restore_move_indents(action, undoing);
        self.dirty = true;
        self.select_restored_rows(&placed);
    }

    /// Put back the recorded pre-move (`undoing`) or post-move
    /// stored indent of every row the reorder affected, resolved
    /// by identity at its current position. Travelling values
    /// alone lose the swapped neighbour's original: the move
    /// reset it to 0, and undo must restore what was there.
    fn restore_move_indents(&mut self, action: &UndoAction, undoing: bool) {
        let values: Vec<(usize, i32)> = action
            .move_indents
            .iter()
            .filter_map(|entry| {
                let cmd = entry.row.upgrade()?;
                let pos = self.collection.position_of(&cmd)?;
                Some((pos, if undoing { entry.before } else { entry.after }))
            })
            .collect();
        indent_note_set_many(&self.collection, &values);
    }

    /// Undo/redo of a bulk in-place edit: restore each edited row
    /// (by identity, wherever it now sits) to its recorded
    /// pre/post-edit state. The field snapshot is applied to the
    /// live row in place — bulk edits only touch DELAY/MOUSE
    /// rows, whose dialog fields are their complete state, and
    /// the serialized line alone loses dormant fields (a DELAY's
    /// randomize tail while randomize is off, a non-wheel MOUSE
    /// row's wheel delta). A row whose snapshot is missing or no
    /// longer matches its type (edit-dialog swap to another
    /// command) falls back to swapping in a fresh row parsed
    /// from the recorded serialization, re-pointing every entry
    /// at it via `replace_row`. Rows that left the document are
    /// skipped rather than disturbing a neighbour; the restored
    /// rows become the selection, like a restore.
    fn apply_logged_edit(
        &mut self,
        action: &UndoAction,
        payload: &str,
        fields: &[Option<EditDialogFields>],
    ) {
        let lines: Vec<&str> = payload.split('\n').collect();
        let cmds = Self::deserialize_commands(payload);
        let mut positions = Vec::new();
        for (slot, row) in action.rows.iter().enumerate() {
            let Some(old) = row.upgrade() else { continue };
            let Some(pos) = self.collection.position_of(&old) else {
                continue;
            };
            let applied = fields.get(slot).and_then(|f| f.as_ref()).is_some_and(|f| {
                let mut c = old.lock().unwrap_or_else(|e| e.into_inner());
                c.apply_edit_dialog_fields(f);
                // A mismatched variant applies as a no-op; the line
                // check catches that (and any partial apply) so the
                // re-parse fallback below still runs.
                lines.get(slot).is_some_and(|line| c.to_line() == *line)
            });
            if !applied {
                let Some(new) = cmds.get(slot) else { continue };
                indent_note_replace(&self.collection, &old, new);
                self.collection.remove_at(pos);
                self.collection.insert_at(pos, new.clone());
                self.undo.replace_row(&old, new);
            }
            positions.push(pos);
        }
        if !positions.is_empty() {
            self.dirty = true;
            self.select_restored_rows(&positions);
            if let Some(&head) = positions.iter().min() {
                self.pending_ensure_visible = Some(head);
            }
        }
    }

    /// Capture the selected rows' serializations and field
    /// snapshots before a bulk in-place edit, for
    /// [`Self::log_bulk_edit`].
    fn bulk_edit_before(&self) -> Vec<(SharedCommand, String, Option<EditDialogFields>)> {
        self.selection
            .iter()
            .filter_map(|&i| self.collection.get(i).cloned())
            .map(|cmd| {
                let c = cmd.lock().unwrap_or_else(|e| e.into_inner());
                let line = c.to_line();
                let fields = c.edit_dialog_fields();
                drop(c);
                (cmd, line, fields)
            })
            .collect()
    }

    /// Log a bulk in-place edit as ONE undo step — only the rows
    /// whose serialization actually changed. A bulk edit that
    /// changed nothing (same value, every row skipped) logs
    /// nothing, so it neither enables a phantom Ctrl+Z nor
    /// truncates a pending redo tail.
    fn log_bulk_edit(&mut self, before: Vec<(SharedCommand, String, Option<EditDialogFields>)>) {
        let mut rows = Vec::new();
        let mut before_lines = Vec::new();
        let mut after_lines = Vec::new();
        let mut before_fields = Vec::new();
        let mut after_fields = Vec::new();
        for (cmd, before_line, fields) in before {
            let (after_line, after_field) = {
                let c = cmd.lock().unwrap_or_else(|e| e.into_inner());
                (c.to_line(), c.edit_dialog_fields())
            };
            if after_line != before_line {
                rows.push(cmd);
                before_lines.push(before_line);
                after_lines.push(after_line);
                before_fields.push(fields);
                after_fields.push(after_field);
            }
        }
        if !rows.is_empty() {
            self.undo.log_edit(
                &rows,
                before_lines.join("\n"),
                after_lines.join("\n"),
                before_fields,
                after_fields,
            );
        }
    }

    /// Rows to bring back for an add/delete/replace entry: the
    /// exact logged objects from the snapshot (see
    /// [`UndoAction::row_snapshot`]), with the logged field
    /// snapshot applied over each slot it covers. A snapshot
    /// row already in the document means the entry no longer
    /// describes it (document replaced under the entry, the
    /// inverse removal found nothing) — inserting the same
    /// object twice would alias two rows to one command, and a
    /// duplicate object inside the snapshot itself would do the
    /// same. Those slots are cloned from the snapshot row alone
    /// (see [`Self::clone_snapshot_row`]) instead of re-parsing
    /// the joined payload, which invented rows from a raw line
    /// spanning payload lines, shifted fieldless neighbours'
    /// slots, and reset dormant state the field snapshot's
    /// apply guard skips. Slots that can come back as the exact
    /// object still do, so identity continuity with other
    /// entries is preserved wherever it is safe.
    ///
    /// The payload text is never re-parsed here. Every
    /// constructor derives the snapshot and the field snapshot
    /// from the same rows, so a length mismatch between them
    /// cannot occur in practice; if one ever did, the snapshot
    /// still defines the rows and a missing field slot simply
    /// leaves that exact object's state as logged, instead of
    /// discarding the whole snapshot for a joined re-parse. An
    /// empty snapshot likewise restores nothing: with no exact
    /// rows logged (an empty recording, a delete whose
    /// selection had gone stale, a recording adopt whose
    /// recorded rows were no longer in the merged document)
    /// the joined payload cannot tell a raw operand spanning
    /// lines (a multiline filename) from extra rows, so
    /// re-parsing it would invent rows, truncate that operand
    /// and lose dormant fields — restoring nothing is the
    /// fail-safe. A slot that can neither restore as the exact
    /// object nor clone is skipped for the same reason; its
    /// neighbours still restore exactly. Each restored row
    /// carries its snapshot slot, so callers pair it with its
    /// own original index — pairing the surviving rows with
    /// the first indices instead would land a neighbour in a
    /// skipped slot's place and shift the selection with it.
    fn restore_payload_rows(
        &self,
        payload: &str,
        fields: &[Option<EditDialogFields>],
        snapshot: &[SharedCommand],
    ) -> Vec<(usize, SharedCommand)> {
        let _ = payload;
        if snapshot.is_empty() {
            return Vec::new();
        }
        let live: std::collections::HashSet<usize> = self
            .collection
            .commands()
            .iter()
            .map(|cmd| Arc::as_ptr(cmd) as *const () as usize)
            .collect();
        let mut seen = std::collections::HashSet::with_capacity(snapshot.len());
        let mut rows = Vec::with_capacity(snapshot.len());
        for (slot, cmd) in snapshot.iter().enumerate() {
            let field = fields.get(slot).and_then(|field| field.as_ref());
            let ptr = Arc::as_ptr(cmd) as *const () as usize;
            let row = if seen.insert(ptr) && !live.contains(&ptr) {
                cmd.clone()
            } else if let Some(clone) = Self::clone_snapshot_row(cmd, field) {
                clone
            } else {
                continue;
            };
            if let Some(field) = field {
                row.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .apply_edit_dialog_fields(field);
            }
            rows.push((slot, row));
        }
        rows
    }

    /// Split a restore into the rows and the original index of
    /// each, aligned slot-for-slot (see
    /// [`Self::restore_payload_rows`]). Slots past the recorded
    /// indices keep no index; `restore_deleted_rows` puts such
    /// surplus rows in as one block, as before.
    fn split_restored_rows(
        restored: Vec<(usize, SharedCommand)>,
        indices: &[usize],
    ) -> (Vec<SharedCommand>, Vec<usize>) {
        let aligned: Vec<usize> = restored
            .iter()
            .filter_map(|(slot, _)| indices.get(*slot).copied())
            .collect();
        let rows: Vec<SharedCommand> = restored.into_iter().map(|(_, row)| row).collect();
        (rows, aligned)
    }

    /// Clone one snapshot row into a fresh object carrying the
    /// logged state exactly, for a slot that cannot restore the
    /// exact object (see [`Self::restore_payload_rows`]). The
    /// row's own line is parsed on its own — never as part of
    /// the joined payload, where a raw operand containing a
    /// newline (a filename, a comment) would invent extra rows
    /// and shift its neighbours — and only the first parsed row
    /// is kept, with the logged field snapshot applied over it
    /// by the caller, which restores any operand the line
    /// itself truncated. A WAIT FOR USER chord kept dormant
    /// while waiting for any input needs one extra step: the
    /// parser does not read it back and the field apply guard
    /// skips it in that mode, so apply the snapshot in hotkey
    /// mode first (writing the chord), then let the caller's
    /// apply flip it back to wait-for-anything, which leaves
    /// the chord in place.
    ///
    /// Some lines do not parse back at all: a raw operand
    /// containing a newline ahead of required trailing fields
    /// (a COPY FILE source filename, a MOVE WINDOW caption)
    /// leaves the first line short of those fields, and an
    /// image payload the parser rejects never re-reads. Those
    /// slots used to be skipped, losing the row. They clone
    /// from a fresh default row of the same type with the
    /// field snapshot applied instead — the snapshot carries
    /// every editable field, dormant ones included — accepted
    /// only when the clone reads the same fields back, so a
    /// mismatched snapshot can never fabricate a default row.
    /// A logged snapshot that does not read back (a mismatched
    /// variant) retries with the snapshot row's own fields
    /// before giving up: dropping the slot would lose the row
    /// outright, while its own fields still clone it exactly.
    /// `None` only when neither path reproduces the row; the
    /// caller then skips that slot rather than re-parsing the
    /// joined payload.
    fn clone_snapshot_row(
        cmd: &SharedCommand,
        field: Option<&EditDialogFields>,
    ) -> Option<SharedCommand> {
        let (name, line, own_fields) = {
            let c = cmd.lock().unwrap_or_else(|e| e.into_inner());
            (c.command_name(), c.to_line(), c.edit_dialog_fields())
        };
        // The logged snapshot is the authority; the row's own
        // fields fill in when the logged slot is missing, and
        // again below when the logged snapshot cannot read
        // back on a default clone.
        let field = field.cloned().or_else(|| own_fields.clone());
        let seed_wait_chord = |clone: &SharedCommand, field: &Option<EditDialogFields>| {
            if let Some(EditDialogFields::WaitForUser(f)) = field {
                if f.wait_for_anything {
                    let mut hotkey_mode = *f;
                    hotkey_mode.wait_for_anything = false;
                    clone
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .apply_edit_dialog_fields(&EditDialogFields::WaitForUser(hotkey_mode));
                }
            }
        };
        if let Some(clone) = Self::deserialize_commands(&line).into_iter().next() {
            if clone
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .command_name()
                == name
            {
                seed_wait_chord(&clone, &field);
                return Some(clone);
            }
        }
        // Logged snapshot first, then the row's own fields if
        // they differ and the logged one did not read back.
        let mut candidates = vec![field];
        if own_fields.is_some() && format!("{:?}", candidates[0]) != format!("{own_fields:?}") {
            candidates.push(own_fields);
        }
        for candidate in candidates.into_iter().flatten() {
            let clone = default_command_for_name(name)?;
            if clone
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .command_name()
                != name
            {
                return None;
            }
            seed_wait_chord(&clone, &Some(candidate.clone()));
            let mut c = clone.lock().unwrap_or_else(|e| e.into_inner());
            c.apply_edit_dialog_fields(&candidate);
            let read_back = c.edit_dialog_fields();
            drop(c);
            if read_back
                .is_some_and(|read_back| format!("{read_back:?}") == format!("{candidate:?}"))
            {
                return Some(clone);
            }
        }
        None
    }

    /// Capture the entry's rows as they are now, before a
    /// removal-only undo/redo takes them out of the document
    /// (see [`UndoEngine::capture_snapshot`]). Slots whose row
    /// is no longer in the document keep their logged snapshot.
    fn capture_removed_rows(
        &mut self,
        action_pos: usize,
        action: &UndoAction,
        replaced_half: bool,
    ) {
        let (rows, snapshot, fields) = if replaced_half {
            match &action.replaced {
                Some(replaced) => (
                    &replaced.rows,
                    replaced.snapshot.clone(),
                    replaced.fields.clone(),
                ),
                None => return,
            }
        } else {
            (
                &action.rows,
                action.row_snapshot.clone(),
                action.row_fields.clone(),
            )
        };
        if snapshot.is_empty() {
            return;
        }
        let live: std::collections::HashSet<usize> = self
            .collection
            .commands()
            .iter()
            .map(|cmd| Arc::as_ptr(cmd) as *const () as usize)
            .collect();
        let mut snapshot = snapshot;
        let mut fields = fields;
        fields.resize_with(snapshot.len(), || None);
        fields.truncate(snapshot.len());
        for (slot, row) in rows.iter().enumerate() {
            if slot >= snapshot.len() {
                break;
            }
            if let Some(cmd) = row.upgrade() {
                if live.contains(&(Arc::as_ptr(&cmd) as *const () as usize)) {
                    fields[slot] = cmd
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .edit_dialog_fields();
                    snapshot[slot] = cmd;
                }
            }
        }
        // Keep each payload's logged format: adds (and the added
        // half of a replace) serialize with a trailing newline
        // per row, deletes (and the replaced half) join without.
        let payload = if replaced_half || action.kind == UndoActionKind::DeleteCommands {
            Self::serialize_joined(&snapshot)
        } else {
            Self::serialize_commands(&snapshot)
        };
        self.undo
            .capture_snapshot(action_pos, replaced_half, snapshot, fields, payload);
    }

    /// Capture a bulk-edit entry's side being left from the
    /// rows as they are now (see [`UndoEngine::capture_edit_side`]).
    /// A slot whose row changed type since the bulk edit keeps
    /// its recorded side — the apply fallback re-parses that
    /// line, and a foreign line could span payload lines.
    fn capture_bulk_edit_side(&mut self, action_pos: usize, action: &UndoAction, after: bool) {
        let (recorded, recorded_fields) = if after {
            (&action.edit_after, &action.edit_after_fields)
        } else {
            (&action.commands_str, &action.edit_before_fields)
        };
        let mut lines: Vec<String> = recorded.split('\n').map(str::to_string).collect();
        lines.resize_with(action.rows.len(), String::new);
        lines.truncate(action.rows.len());
        let mut fields = recorded_fields.clone();
        fields.resize_with(action.rows.len(), || None);
        fields.truncate(action.rows.len());
        let live: std::collections::HashSet<usize> = self
            .collection
            .commands()
            .iter()
            .map(|cmd| Arc::as_ptr(cmd) as *const () as usize)
            .collect();
        for (slot, row) in action.rows.iter().enumerate() {
            let Some(cmd) = row.upgrade() else { continue };
            if !live.contains(&(Arc::as_ptr(&cmd) as *const () as usize)) {
                continue;
            }
            let (line, current) = {
                let c = cmd.lock().unwrap_or_else(|e| e.into_inner());
                (c.to_line(), c.edit_dialog_fields())
            };
            let same_variant = match (&current, &fields[slot]) {
                (Some(a), Some(b)) => std::mem::discriminant(a) == std::mem::discriminant(b),
                (None, None) => true,
                _ => false,
            };
            if same_variant {
                lines[slot] = line;
                fields[slot] = current;
            }
        }
        self.undo
            .capture_edit_side(action_pos, after, lines.join("\n"), fields);
    }

    /// Port of `UndoEngine.Undo` + `MainForm.UndoBulkAdd`/`UndoDeleteAt`.
    /// Returns true when an action was applied.
    pub fn undo(&mut self) -> bool {
        let Some((action_pos, action)) = self.undo.undo() else {
            return false;
        };
        // Rows/selection are about to change under the search anchor.
        self.reset_type_ahead();
        match action.kind {
            // Undo of an add = UndoDeleteAt: remove the added commands.
            // `DeleteAt` no-ops unless `length <= Items.Count - index`
            // (a shrunk list is left untouched, not truncated). The
            // specified does NOT mark dirty here, but after a save the
            // removal makes the document differ from the file while
            // `_dirty` stays clear — closing then discards the undo
            // with no prompt. Mark dirty when rows actually left;
            // `refresh_dirty_from_saved` then recomputes the
            // exact flag against the saved content.
            UndoActionKind::AddCommands => {
                self.capture_removed_rows(action_pos, &action, false);
                if let Some(at) = self.remove_payload_rows(&action) {
                    self.dirty = true;
                    self.select_neighbour_after_removal(at);
                }
            }
            // Undo of a delete = UndoBulkAdd: restore the logged
            // rows, each at its original index (the selection may
            // have been non-contiguous — a block insert at the
            // first index would reorder the document).
            UndoActionKind::DeleteCommands => {
                let restored_rows = self.restore_payload_rows(
                    &action.commands_str,
                    &action.row_fields,
                    &action.row_snapshot,
                );
                let (cmds, indices) = Self::split_restored_rows(restored_rows, &action.indices);
                // `BulkAddCommands` builds fresh `ListViewItem`s
                // (`IndentCount` = 0) then `RedrawListViewIndent(index)`;
                // surviving selection/focus shift past each insert,
                // then the restored rows become the selection.
                let (at, restored) = self.restore_deleted_rows(&cmds, &indices, action.index);
                self.undo.set_rows(action_pos, &cmds);
                // Earlier entries logged against the originals
                // (e.g. the paste that
                // added a since-deleted row) must follow them, or
                // undoing that entry leaves the restored row behind
                // and its redo duplicates it.
                self.undo.repoint_restored_rows(
                    action_pos,
                    &action.rows,
                    &action.commands_str,
                    &cmds,
                );
                self.select_restored_rows(&restored);
                indent_redraw_from(&self.collection, at);
                // `BulkAddCommands` -> `EnsureVisible(index)` when the
                // insert point isn't the last row. Undo is not a
                // bulk insert, though: the restored rows just
                // became the selection, so reveal the first one
                // even at the end of the list — restoring a
                // deleted last row while scrolled to the top
                // otherwise selects a row off-screen below.
                // The head (anchor) of the restored selection:
                // `restored` is in insert order, which a surplus
                // block can leave unsorted.
                if let Some(&head) = restored.iter().min() {
                    self.pending_ensure_visible = Some(head);
                }
            }
            // Undo of a replace (paste over a multi-selection):
            // remove the pasted rows, then restore the deleted
            // rows at their original indices — ascending inserts
            // into the surviving rows rebuild the exact prior
            // document, non-contiguous selection included.
            UndoActionKind::ReplaceCommands => {
                self.capture_removed_rows(action_pos, &action, false);
                let removed_at = self.remove_payload_rows(&action);
                if removed_at.is_some() {
                    self.dirty = true;
                }
                if let Some(replaced) = &action.replaced {
                    let restored_rows = self.restore_payload_rows(
                        &replaced.commands_str,
                        &replaced.fields,
                        &replaced.snapshot,
                    );
                    let (cmds, indices) =
                        Self::split_restored_rows(restored_rows, &replaced.indices);
                    let (first, restored) =
                        self.restore_deleted_rows(&cmds, &indices, action.index);
                    if !cmds.is_empty() {
                        self.dirty = true;
                    }
                    self.undo.set_replaced_rows(action_pos, &cmds);
                    self.undo.repoint_restored_rows(
                        action_pos,
                        &replaced.rows,
                        &replaced.commands_str,
                        &cmds,
                    );
                    self.select_restored_rows(&restored);
                    if self.selection.is_empty() {
                        // Nothing came back to re-select: fall back to the
                        // removal neighbour instead of no selection.
                        if let Some(at) = removed_at {
                            self.select_neighbour_after_removal(at);
                        }
                    }
                    indent_redraw_from(&self.collection, first);
                    // Reveal the restored selection even when it
                    // lands on the last row (see undo-of-delete);
                    // nothing restored leaves the neighbour reveal
                    // queued above untouched.
                    if let Some(&head) = restored.iter().min() {
                        self.pending_ensure_visible = Some(head);
                    }
                } else if let Some(at) = removed_at {
                    self.select_neighbour_after_removal(at);
                }
            }
            // Undo of a reorder: moved rows return to their
            // pre-move indices.
            UndoActionKind::MoveCommands => {
                let targets = action.indices.clone();
                self.apply_logged_move(&action, &targets, true);
            }
            // Undo of a bulk edit: rows return to their pre-edit
            // serialization.
            UndoActionKind::EditCommands => {
                self.capture_bulk_edit_side(action_pos, &action, true);
                let payload = action.commands_str.clone();
                let fields = action.edit_before_fields.clone();
                self.apply_logged_edit(&action, &payload, &fields);
            }
        }
        self.refresh_dirty_from_saved();
        true
    }

    /// Recompute `dirty` after a content mutation from the actual
    /// content vs the last loaded/saved snapshot (see `saved_text`):
    /// a change away from the saved content marks dirty, restoring
    /// that exact content by any path (undo/redo, deleting a pasted
    /// row, moving/editing/bulk-editing back) reads clean, and a
    /// no-change mutation (bulk-set to the same value, edit OK with
    /// no change, empty import) never prompts. `saved_text == None`
    /// (failed Save-As to a new path) always stays dirty. A pending
    /// insert/edit dialog keeps the flag set: its row is not part of
    /// the saved document yet, and Cancel must not find a clean flag
    /// over a document that no longer matches disk.
    fn refresh_dirty_from_saved(&mut self) {
        if self.pending_dialog.is_some() {
            self.dirty = true;
            return;
        }
        self.dirty = self.saved_text.as_deref()
            != Some(Self::serialize_commands(self.collection.commands()).as_str());
    }

    /// Port of `UndoEngine.Redo` — inverse of [`AppState::undo`].
    pub fn redo(&mut self) -> bool {
        let Some((action_pos, action)) = self.undo.redo() else {
            return false;
        };
        // Rows/selection are about to change under the search anchor.
        self.reset_type_ahead();
        match action.kind {
            UndoActionKind::DeleteCommands => {
                self.capture_removed_rows(action_pos, &action, false);
                // Same saved-state hazard as undo-of-add: delete ->
                // undo -> save -> redo removes the restored rows from
                // a clean document; without dirty the deletion is
                // silently lost on close.
                if let Some(at) = self.remove_payload_rows(&action) {
                    self.dirty = true;
                    self.select_neighbour_after_removal(at);
                }
            }
            UndoActionKind::AddCommands => {
                let cmds: Vec<SharedCommand> = self
                    .restore_payload_rows(
                        &action.commands_str,
                        &action.row_fields,
                        &action.row_snapshot,
                    )
                    .into_iter()
                    .map(|(_, row)| row)
                    .collect();
                let at = action.index.min(self.collection.len());
                let n = cmds.len();
                indent_note_insert(&self.collection, at, &cmds);
                self.collection.insert_range_at(at, cmds.iter().cloned());
                self.undo.set_rows(action_pos, &cmds);
                // Same re-pointing as undo-of-delete: a
                // later Delete entry for these rows must follow the
                // re-added objects, not the originals.
                self.undo.repoint_restored_rows(
                    action_pos,
                    &action.rows,
                    &action.commands_str,
                    &cmds,
                );
                // Surviving rows' selection/focus shift past the
                // insert, then the re-added rows become the selection.
                self.remap_after_insert(at, n);
                self.select_restored_rows(&(at..at + n).collect::<Vec<_>>());
                indent_redraw_from(&self.collection, at);
                // Reveal the re-added selection even at the end
                // of the list (see undo-of-delete); an empty
                // restore has nothing to reveal.
                if n > 0 {
                    self.pending_ensure_visible = Some(at);
                }
            }
            // Redo of a replace: remove the rows its undo
            // restored, then re-insert the pasted rows.
            UndoActionKind::ReplaceCommands => {
                self.capture_removed_rows(action_pos, &action, true);
                let mut removed_at = None;
                if let Some(replaced) = &action.replaced {
                    let first = replaced.indices.first().copied().unwrap_or(action.index);
                    removed_at =
                        self.remove_logged_rows(&replaced.rows, &replaced.commands_str, first);
                    if removed_at.is_some() {
                        self.dirty = true;
                    }
                }
                let cmds: Vec<SharedCommand> = self
                    .restore_payload_rows(
                        &action.commands_str,
                        &action.row_fields,
                        &action.row_snapshot,
                    )
                    .into_iter()
                    .map(|(_, row)| row)
                    .collect();
                let at = action.index.min(self.collection.len());
                let n = cmds.len();
                indent_note_insert(&self.collection, at, &cmds);
                self.collection.insert_range_at(at, cmds.iter().cloned());
                if n > 0 {
                    self.dirty = true;
                }
                self.undo.set_rows(action_pos, &cmds);
                self.undo.repoint_restored_rows(
                    action_pos,
                    &action.rows,
                    &action.commands_str,
                    &cmds,
                );
                self.remap_after_insert(at, n);
                self.select_restored_rows(&(at..at + n).collect::<Vec<_>>());
                if self.selection.is_empty() {
                    if let Some(removed) = removed_at {
                        self.select_neighbour_after_removal(removed);
                    }
                }
                indent_redraw_from(&self.collection, at);
                // Reveal the re-inserted selection even at the
                // end of the list (see undo-of-delete); nothing
                // re-inserted leaves the neighbour reveal queued
                // above untouched.
                if n > 0 {
                    self.pending_ensure_visible = Some(at);
                }
            }
            // Redo of a reorder: moved rows return to their
            // post-move indices.
            UndoActionKind::MoveCommands => {
                let targets = action.move_to.clone();
                self.apply_logged_move(&action, &targets, false);
            }
            // Redo of a bulk edit: rows return to their post-edit
            // serialization.
            UndoActionKind::EditCommands => {
                self.capture_bulk_edit_side(action_pos, &action, false);
                let payload = action.edit_after.clone();
                let fields = action.edit_after_fields.clone();
                self.apply_logged_edit(&action, &payload, &fields);
            }
        }
        self.refresh_dirty_from_saved();
        true
    }

    /// `RefreshGrid` side effect: `_list.Items.Clear()` wipes selection
    /// and focus — only used where the specified actually rebuilds the whole
    /// ListView (new/open/record-adopt), NOT `BulkAddCommands`/`DeleteAt`
    /// which preserve `ListViewItem` selection and focus.
    fn clear_list_view_state(&mut self) {
        // The whole list is rebuilt — a live search prefix indexes
        // rows that no longer exist, and recorded removal
        // positions / reorder origin / a queued `EnsureVisible`
        // index the old document. (Reveal candidates now defer
        // across hidden/minimised ticks, so a stale queued index
        // must not survive into the rebuilt list; callers that
        // reveal a row of the new list queue it after this.)
        self.reset_type_ahead();
        self.pending_removal_positions = None;
        self.pending_reorder_origin = None;
        self.pending_ensure_visible = None;
        self.selection.clear();
        self.selection_anchor = None;
        self.current = None;
        // The recorded Find match offset indexes the old document;
        // a rebuilt list (new/open/record-adopt) must not resume
        // a repeated query from it. The query text itself stays
        // for prompt prefill.
        self.last_find = None;
    }

    /// `BulkAddCommands` keeps the same `ListViewItem` objects, so
    /// selection/focus indices at or past the insert point shift by the
    /// inserted count instead of clearing.
    fn remap_after_insert(&mut self, at: usize, count: usize) {
        if count == 0 {
            return;
        }
        for i in self
            .selection
            .iter_mut()
            .chain(self.selection_anchor.iter_mut())
            .chain(self.current.iter_mut())
        {
            if *i >= at {
                *i += count;
            }
        }
    }

    /// `DeleteAt`/`DeleteSelected` remove only the target items —
    /// surviving selection indices shift down, indices inside the removed
    /// range drop out, and a focus/anchor on a removed row is lost like
    /// `FocusedItem`.
    fn remap_after_remove(&mut self, at: usize, count: usize) {
        if count == 0 {
            return;
        }
        let end = at + count;
        self.selection.retain(|&i| i < at || i >= end);
        for i in self.selection.iter_mut() {
            if *i >= end {
                *i -= count;
            }
        }
        Self::remap_slot_remove(&mut self.selection_anchor, at, end, count);
        Self::remap_slot_remove(&mut self.current, at, end, count);
    }

    /// Batched [`Self::remap_after_remove`] for an arbitrary removed
    /// index set: selection rows inside the set drop out, survivors
    /// shift down by the number removed before them; a focus/anchor
    /// on a removed row is lost.
    fn remap_after_remove_indices(&mut self, indices: &[usize]) {
        let mut removed: Vec<usize> = indices.to_vec();
        removed.sort_unstable();
        removed.dedup();
        if removed.is_empty() {
            return;
        }
        self.selection
            .retain(|&i| removed.binary_search(&i).is_err());
        for i in self.selection.iter_mut() {
            *i -= removed.partition_point(|&r| r < *i);
        }
        for slot in [&mut self.selection_anchor, &mut self.current] {
            if let Some(i) = *slot {
                *slot = if removed.binary_search(&i).is_ok() {
                    None
                } else {
                    Some(i - removed.partition_point(|&r| r < i))
                };
            }
        }
    }

    fn remap_slot_remove(slot: &mut Option<usize>, at: usize, end: usize, count: usize) {
        if let Some(i) = *slot {
            *slot = if i >= end {
                Some(i - count)
            } else if i >= at {
                None
            } else {
                Some(i)
            };
        }
    }

    // ---------- insert / edit ------------------------------------------------

    /// `insert-command` callback — palette rail + Insert menus, same ids
    /// as `insert_spec.rs` `action_id`s.
    pub fn insert_command(&mut self, action_id: &str) -> MenuOutcome {
        // `ShowDialog` is modal — no collection mutation (including
        // the import picker) may start while an edit/insert dialog is
        // pending; the Slint dialogs are modeless so guard here. Also
        // blocked during record/play transport — the palette rail is
        // part of the hidden main window (C# owner disabled).
        if self.pending_dialog_blocks() || self.transport_live {
            return MenuOutcome::Unhandled;
        }
        if action_id == "ImportMacro" {
            return MenuOutcome::PickImportFile;
        }
        let command = match verbatim_command(action_id).or_else(|| default_command(action_id)) {
            Some(cmd) => cmd,
            None => return MenuOutcome::Unhandled,
        };
        self.insert_with_dialog(command)
    }

    /// `InsertCommand(MacroCommand)` — insert after the focused row (or
    /// append), open the per-type editor; non-editable types go through
    /// the same OK path immediately (`CommandEdit.Show` returns the
    /// command for `NonEditable` types).
    fn insert_with_dialog(&mut self, command: SharedCommand) -> MenuOutcome {
        // `ShowDialog` is modal — a second edit/insert can't open
        // while one is pending. The Slint dialogs are modeless, so
        // guard here; without it the first dialog's OK/Cancel consumes
        // the second dialog's `PendingDialog` state.
        if self.pending_dialog_blocks() {
            return MenuOutcome::Unhandled;
        }
        let was_dirty = self.dirty;
        // `num = FocusedItem.Index + 1`, or -1 when `FocusedItem` is
        // null — the insert position AND the `IndentCount` rule input.
        let num = self.current.map(|i| i as i64 + 1).unwrap_or(-1);
        let at = self
            .current
            .map(|i| (i + 1).min(self.collection.len()))
            .unwrap_or(self.collection.len());
        // The new `ListViewItem` starts at `IndentCount` 0; the
        // `AddNewCommandToList` tail sets it on OK (see finish_insert).
        indent_note_insert(&self.collection, at, std::slice::from_ref(&command));
        self.collection.insert_at(at, command.clone());
        // Selection/anchor/focus keep pointing at the same rows,
        // shifted past the pending row — without this they pointed
        // one row early while the dialog was open, and Cancel's
        // shift-back then dropped/shifted the selection onto the
        // wrong rows. OK re-selects the new row explicitly.
        self.remap_after_insert(at, 1);
        self.refresh_dirty_from_saved();

        let kind = {
            let c = command.lock().unwrap_or_else(|e| e.into_inner());
            dialog_kind_for_name(c.command_name())
        };
        match kind {
            // Non-editable (or PropertyGrid-fallback): C# treats the
            // immediate `cmd` return as OK — select + undo-log now.
            None => {
                self.finish_insert(&command, num);
                MenuOutcome::Handled
            }
            Some(kind) => {
                let dialog_id = self.next_dialog_id;
                self.next_dialog_id += 1;
                self.pending_dialog = Some(PendingDialog::Insert {
                    id: dialog_id,
                    command,
                    was_dirty,
                    num,
                });
                self.pending_dialog_presented = false;
                MenuOutcome::ShowEditDialog {
                    index: at,
                    kind,
                    dialog_id,
                }
            }
        }
    }

    /// InsertCommand OK path: select the new row and log `AddCommands`.
    fn finish_insert(&mut self, command: &SharedCommand, num: i64) {
        // Inserting moves the selection to the new row; the dialog
        // path already reset on open/close, the immediate
        // (non-editable) insert has no dialog to do it.
        self.reset_type_ahead();
        // The row is selected ONLY when it is still in the
        // collection — a command that already left it (a record
        // merge ran while the modeless dialog was open) leaves
        // the selection untouched.
        let live = self.index_of_command(command);
        if let Some(index) = live {
            self.selection = vec![index];
            self.selection_anchor = Some(index);
            self.current = Some(index);
            // The new row becomes the selection/focus — scroll it into
            // view like `BulkAddCommands`' `EnsureVisible`. Without it
            // an append-insert into a long list (no focused row) or an
            // insert below the last visible row selects a row the user
            // cannot see, so the insert looks like it did nothing.
            self.pending_ensure_visible = Some(index);
        }
        self.refresh_dirty_from_saved();
        // Log the (possibly dialog-edited) inserted command
        // itself: the pending command is the live object for
        // in-place commits and is synced to the replacement by
        // `replace_command` otherwise. A row that already left
        // the collection inserted nothing into this document,
        // so it logs nothing either — a phantom entry would
        // consume the next undo as a no-op, truncate a pending
        // redo tail, and let redo resurrect the orphaned row
        // into a document it was never part of.
        if let Some(index) = live {
            let payload = Self::serialize_commands(std::slice::from_ref(command));
            self.undo.log(
                UndoActionKind::AddCommands,
                index,
                payload,
                std::slice::from_ref(command),
            );
        }
        // `AddNewCommandToList` tail: the
        // inserted row's `IndentCount` comes from the PREVIOUS item's
        // stored value (+1 for IF/REPEAT/END IF/END REPEAT), and only a
        // flow-type NEW command triggers `RedrawListViewIndent(num)`.
        let new_is_flow = {
            let c = command.lock().unwrap_or_else(|e| e.into_inner());
            matches!(
                c.kind(),
                CommandKind::If | CommandKind::Repeat | CommandKind::EndIf | CommandKind::EndRepeat
            )
        };
        indent_apply_insert_rule(&self.collection, num, live, new_is_flow);
    }

    /// Edit dispatch — `command-activate` (Enter/double-click) and
    /// `edit.edit-selected` both land here (the latter uses `sel[0]`,
    /// see [`AppState::edit_selected`]). Non-editable commands get the
    /// `edited != null` treatment: select the row, no dialog, no undo.
    pub fn edit_command(&mut self, index: usize) -> MenuOutcome {
        // `command-activate` (Enter/double-click) bypasses menu dispatch,
        // so the owner-disabled guards must live here too — C# hides +
        // disables the owner for the whole record/play transport, making
        // this unreachable there. Pending-dialog resolution
        // (`finish_insert`/`cancel_dialog`) does NOT route through here,
        // so transport can't wedge an open edit/insert dialog.
        if index >= self.collection.len() || self.pending_dialog_blocks() || self.transport_live {
            return MenuOutcome::Unhandled;
        }
        let Some(command) = self.collection.get(index).cloned() else {
            return MenuOutcome::Unhandled;
        };
        let kind = {
            let c = command.lock().unwrap_or_else(|e| e.into_inner());
            dialog_kind_for_name(c.command_name())
        };
        match kind {
            None => {
                // `CommandEdit.Show` returns the command unchanged for
                // NonEditable types — `EditCommandAt` treats that as an
                // OK result: RefreshGrid + select/focus the row, which
                // collapses any multi-selection to the edited row.
                self.reset_type_ahead();
                self.selection = vec![index];
                self.selection_anchor = Some(index);
                self.current = Some(index);
                MenuOutcome::Handled
            }
            Some(kind) => {
                let dialog_id = self.next_dialog_id;
                self.next_dialog_id += 1;
                self.pending_dialog = Some(PendingDialog::Edit {
                    id: dialog_id,
                    command: command.clone(),
                    content_at_open: Self::serialize_commands(self.collection.commands()),
                });
                self.pending_dialog_presented = false;
                MenuOutcome::ShowEditDialog {
                    index,
                    kind,
                    dialog_id,
                }
            }
        }
    }

    /// `listCommands_DoubleClick`/`listCommands_KeyPress` Enter →
    /// `OpenSelectedItemForEditing`, which edits `SelectedItems[0]` —
    /// not necessarily the focused/clicked row under a multi-selection.
    /// C# returns early on an empty `SelectedItems`, so a focused-but-
    /// unselected row (Ctrl+arrow nav, Select None) is NOT edited.
    pub fn activate_command(&mut self, index: usize) -> MenuOutcome {
        let Some(target) = self.selection.first().copied() else {
            return MenuOutcome::Handled;
        };
        let _ = index;
        self.edit_command(target)
    }

    /// `EditSelected` — edits `sel[0]` (first selected index); silently
    /// does nothing with an empty selection like the specified.
    pub fn edit_selected(&mut self) -> MenuOutcome {
        match self.selection.first().copied() {
            Some(index) => self.edit_command(index),
            None => MenuOutcome::Handled,
        }
    }

    /// Whether the pending dialog edits an existing command — the specified
    /// `OpenSelectedItemForEditing` path cycles hotkeys around the form
    /// while `AddNewCommandToList` (insert) does not.
    pub fn pending_dialog_is_edit(&self) -> bool {
        matches!(self.pending_dialog, Some(PendingDialog::Edit { .. }))
    }

    /// Generation id of the pending dialog — stale `on_closed`
    /// callbacks from an already-superseded window must not consume a
    /// newer dialog's pending state.
    pub fn pending_dialog_id(&self) -> Option<u64> {
        match &self.pending_dialog {
            Some(PendingDialog::Insert { id, .. }) | Some(PendingDialog::Edit { id, .. }) => {
                Some(*id)
            }
            None => None,
        }
    }

    /// Arm the stale-pending self-heal — called once by the app shell
    /// (`ShellCtx::new`). See [`AppState::pending_dialog_blocks`].
    pub fn enable_pending_dialog_heal(&mut self) {
        self.pending_heal_enabled = true;
    }

    /// The shell calls this when it dispatches `ShowEditDialog` — marks
    /// the pending dialog as presented so the modality guards don't
    /// mistake a live modeless dialog for the stale-pending wedge.
    pub fn note_pending_dialog_presented(&mut self, dialog_id: u64) {
        if self.pending_dialog_id() == Some(dialog_id) {
            self.pending_dialog_presented = true;
        }
    }

    /// `pending_dialog.is_some()` modality guard with stale-pending
    /// self-heal. A panic between `menu_action` setting `pending_dialog`
    /// and the shell's `ShowEditDialog` dispatch (caught only by
    /// `guard_ui_action`) would otherwise leave the pending set forever
    /// — every later action refused. When armed, an unpresented pending
    /// is dropped through the real Cancel path (an Insert's phantom row
    /// is removed exactly like a dialog cancel) before the guard reads,
    /// so the triggering action proceeds normally.
    pub fn pending_dialog_blocks(&mut self) -> bool {
        if self.pending_heal_enabled
            && self.pending_dialog.is_some()
            && !self.pending_dialog_presented
        {
            let _ = self.cancel_dialog();
        }
        self.pending_dialog.is_some() || self.modal_dialogs_open > 0
    }

    /// Whether the one-shot `/sched` startup launch must keep waiting:
    /// `MainForm_Shown` runs the scheduler click only after the modal
    /// Welcome dialog returns — and the startup Trial gate precedes
    /// `MainForm` entirely, so while any modal sheet (the gate
    /// included) is up, dispatching `tools.schedule` would be refused
    /// by [`AppState::pending_dialog_blocks`] and the one-shot launch
    /// silently lost. Defer until both are clear instead.
    pub fn sched_launch_deferred(&mut self, welcome_open: bool) -> bool {
        welcome_open || self.pending_dialog_blocks()
    }

    /// A modal dialog became visible — `ShowDialog(owner)` disables
    /// the owner until it closes. Paired with
    /// [`AppState::modal_dialog_closed`] on EVERY close path.
    pub fn modal_dialog_opened(&mut self) {
        self.modal_dialogs_open += 1;
        self.reset_type_ahead();
    }

    /// Modal-dialog close — saturating so a stray extra close can't
    /// underflow into a phantom "open" count.
    pub fn modal_dialog_closed(&mut self) {
        self.modal_dialogs_open = self.modal_dialogs_open.saturating_sub(1);
        self.reset_type_ahead();
    }

    /// Panic recovery only: zero the modal count outright — looping
    /// `modal_dialog_closed` would under-count dialogs still legitimately
    /// open (a counted dialog whose `closed` callback panicked keeps its
    /// count; the recovery path must not guess per-dialog).
    pub fn modal_dialogs_reset(&mut self) {
        self.modal_dialogs_open = 0;
        self.reset_type_ahead();
    }

    /// Dialog OK — InsertCommand logs undo + selects; EditCommandAt marks
    /// dirty + selects (edits never log undo in the specified).
    pub fn confirm_dialog(&mut self) -> MenuOutcome {
        let Some(pending) = self.pending_dialog.take() else {
            return MenuOutcome::Unhandled;
        };
        self.reset_type_ahead();
        match pending {
            PendingDialog::Insert { command, num, .. } => {
                // Rows can shift or vanish while the modeless
                // dialog is pending (a record merge), so
                // `finish_insert` resolves selection and the undo
                // entry from the pending command's live position —
                // and logs nothing when the row is gone entirely.
                self.finish_insert(&command, num);
            }
            PendingDialog::Edit { command, .. } => {
                // `EditCommandAt` marks dirty on OK, then
                // RefreshGrid + `Items[idx].Selected = true;
                // Focused = true` — collapsing any multi-selection to
                // the single edited row. Resolve the LIVE index: rows
                // may have shifted while the modeless dialog was open.
                // When the edited Arc is gone entirely (a Replace
                // record merge removed it), the stored index names an
                // innocent row — leave the selection untouched, like
                // `finish_insert`, instead of collapsing it onto that
                // row so the next edit/delete acts on it.
                self.refresh_dirty_from_saved();
                if let Some(index) = self.index_of_command(&command) {
                    self.selection = vec![index];
                    self.selection_anchor = Some(index);
                    self.current = Some(index);
                }
            }
        }
        MenuOutcome::Handled
    }

    /// Dialog Cancel — InsertCommand removes the row and restores the
    /// pre-insert dirty flag; edit Cancel leaves the draft unapplied,
    /// recomputing dirty only when the live content changed under the
    /// dialog (a Test button's `SaveCommand` commits in place, so
    /// Test-then-Cancel used to change the document with the dirty
    /// flag still clean — closing then lost the change silently).
    /// An untouched edit Cancel keeps the flag exactly as it was,
    /// including the deliberate prompt after a failed validation
    /// (`note_dialog_ok_attempt`).
    pub fn cancel_dialog(&mut self) -> MenuOutcome {
        let Some(pending) = self.pending_dialog.take() else {
            return MenuOutcome::Unhandled;
        };
        self.reset_type_ahead();
        if let PendingDialog::Edit {
            content_at_open, ..
        } = &pending
        {
            if Self::serialize_commands(self.collection.commands()) != *content_at_open {
                self.refresh_dirty_from_saved();
            }
        }
        if let PendingDialog::Insert {
            command,
            was_dirty,
            num,
            ..
        } = pending
        {
            if let Some(pos) = self.index_of_command(&command) {
                // The cancelled `ListViewItem` leaves with its
                // `IndentCount`; followers keep their stored indents —
                // UNLESS the cancelled command is a flow type, in which
                // case C#'s unconditional `AddNewCommandToList` tail
                // still runs `RedrawListViewIndent` (handled below).
                indent_note_remove(&self.collection, pos, &command);
                self.collection.remove_at(pos);
                // The selection was shifted past the pending row at
                // insert time, so shifting back here restores it onto
                // exactly the pre-insert rows (anchor included).
                self.selection.retain(|&i| i != pos);
                for i in self.selection.iter_mut() {
                    if *i > pos {
                        *i -= 1;
                    }
                }
                Self::remap_slot_remove(&mut self.selection_anchor, pos, pos + 1, 1);
                self.current = self.current.and_then(|c| {
                    let shifted = if c > pos { c - 1 } else { c };
                    (shifted < self.collection.len()).then_some(shifted)
                });
                // Restore the pre-insert dirty flag ONLY when the row was
                // actually removed. If the pending command is already gone
                // (a record merge ran while the dialog was open — legal in
                // C#), `dirty` may have been set by that merge; restoring
                // the stale `was_dirty` would silently drop the flag and
                // lose data on close without a prompt. The restore is a
                // floor, not the whole answer: a save landing under the
                // dialog re-anchors the saved snapshot on the pending
                // row (or invalidates it, when the write fails), so
                // removing the row can leave the document differing
                // from disk even when it was clean before the insert.
                // Keep the flag set whenever the surviving content no
                // longer matches the snapshot; `was_dirty` still wins
                // on its own, so a rejected OK followed by Cancel
                // keeps its deliberate prompt.
                self.dirty = was_dirty
                    || self.saved_text.as_deref()
                        != Some(Self::serialize_commands(self.collection.commands()).as_str());
            }
            // `AddNewCommandToList` runs its
            // indent tail UNCONDITIONALLY — on Cancel the `val` write is
            // a no-op (the item is detached), but a flow-type command
            // still triggers `RedrawListViewIndent(num != -1 ? num : 0)`.
            let cancelled_is_flow = {
                let c = command.lock().unwrap_or_else(|e| e.into_inner());
                matches!(
                    c.kind(),
                    CommandKind::If
                        | CommandKind::Repeat
                        | CommandKind::EndIf
                        | CommandKind::EndRepeat
                )
            };
            if cancelled_is_flow {
                let start = if num == -1 { 0 } else { num.max(0) as usize };
                indent_redraw_from(&self.collection, start);
            }
        }
        MenuOutcome::Handled
    }

    /// Swap a command object after a dialog produced a replacement
    /// (`edited != cmd` -> `_commands[idx] = edited`). Dirty marking is
    /// the caller's job via [`AppState::touch`].
    pub fn replace_command(&mut self, index: usize, command: SharedCommand) {
        // The row's content (possibly its name) changes under the
        // search anchor. The dialog path resets on confirm/cancel
        // anyway; this covers a standalone/live-commit replace.
        self.reset_type_ahead();
        // Pending insert AND edit dialogs: the pending row may have
        // shifted under a record merge while the modeless dialog was
        // open — resolve the LIVE index of the pending command
        // (`IndexOf(cmd)`) instead of trusting the dialog-open
        // position, or the edited command lands on an innocent row
        // (overwriting it) and the unedited pending row survives. A
        // Replace merge removes the Arc entirely: skip the collection
        // write but still sync `pending_command` below so
        // `confirm_dialog` resolves the edited command (and can
        // tell the edited row is gone). Only a standalone replace
        // with no pending dialog keeps the caller's positional index.
        let target = match &self.pending_dialog {
            Some(PendingDialog::Insert {
                command: pending, ..
            })
            | Some(PendingDialog::Edit {
                command: pending, ..
            }) => self.index_of_command(pending),
            None => Some(index),
        };
        if let Some(pos) = target {
            if pos < self.collection.len() {
                // No replace API on the collection — remove+insert_at
                // keeps label indices consistent for everything after.
                // The ROW keeps its `IndentCount` (C# edits mutate the
                // ListViewItem in place); only the member fingerprint
                // of the indent book changes with the new Arc.
                if let Some(old) = self.collection.get(pos).cloned() {
                    indent_note_replace(&self.collection, &old, &command);
                    self.undo.replace_row(&old, &command);
                }
                self.collection.remove_at(pos);
                self.collection.insert_at(pos, command.clone());
            }
        }
        // Keep the pending command in sync with the replacement so
        // `finish_insert`/`confirm_dialog` resolve (and, for a live
        // insert row, serialize) the EDITED command, not the stale
        // pre-edit object.
        match &mut self.pending_dialog {
            Some(PendingDialog::Insert {
                command: pending_command,
                ..
            })
            | Some(PendingDialog::Edit {
                command: pending_command,
                ..
            }) => {
                *pending_command = command;
            }
            None => {}
        }
    }

    // ---------- selection ops -------------------------------------------------

    /// `command-selection-changed` — the desktop UI ListView click semantics via
    /// [`click_selection`].
    pub fn on_selection_changed(&mut self, index: usize, control: bool, shift: bool) {
        // `ShowDialog` disables the owner — a click on the list can't
        // move the selection while a dialog is open (DOC-7/UI-1). The
        // mutation paths already guard; selection/focus were the hole:
        // a click (or the empty-area sentinel, which clears the whole
        // selection) could change `selection`/`current` under an open
        // edit dialog, so insert-at-cursor / play-from-cursor after the
        // dialog closed acted on a different row than the one shown.
        if self.pending_dialog_blocks() || self.transport_live {
            return;
        }
        self.reset_type_ahead();
        // `selection-changed(-1)` is the command list's empty-area
        // sentinel (command_list.slint `empty-ta`): a plain left-down on
        // empty client space is the desktop UI `WM_LBUTTONDOWN` outside any
        // item — it collapses the selection AND drops `FocusedItem`
        // (Ctrl/Shift are filtered out Slint-side, so `control`/`shift`
        // are always false here). `-1` arrives as `usize::MAX` through
        // the shell's `i32 as usize` cast.
        if index == usize::MAX {
            self.selection.clear();
            self.selection_anchor = None;
            self.current = None;
            return;
        }
        // Same anchor-gone case as `navigate_key`: Shift+click
        // ranges from the focused row, or from the selection head
        // when a menu selection op left neither anchor nor focus.
        let anchor = self.shift_anchor(index);
        let (selection, new_anchor) = click_selection(
            &self.selection,
            index,
            control,
            shift,
            anchor,
            self.collection.len(),
        );
        self.selection = selection;
        self.selection_anchor = Some(new_anchor);
        self.current = if self.collection.is_empty() {
            None
        } else {
            Some(index.min(self.collection.len() - 1))
        };
    }

    /// `command-focus-changed` — click on an already-selected row moves
    /// `FocusedItem` (and the shift-anchor) without touching the
    /// selection. `FocusedItem` follows EVERY click.
    pub fn on_focus_changed(&mut self, index: usize) {
        // Owner-disabled while a dialog is open (DOC-7/UI-1) — same guard
        // as `on_selection_changed`; a click on an already-selected row
        // must not move `FocusedItem` under the dialog.
        if self.pending_dialog_blocks() || self.transport_live {
            return;
        }
        self.reset_type_ahead();
        if self.collection.is_empty() {
            self.current = None;
            return;
        }
        let i = index.min(self.collection.len() - 1);
        self.current = Some(i);
        self.selection_anchor = Some(i);
    }

    /// Empty-area mouse-down — snapshot the selection state for a
    /// possible marquee drag. Fires BEFORE the plain-click sentinel
    /// (`selection-changed(-1)`) clears it, so Ctrl-marquee can union
    /// against the pre-drag selection and Escape can restore it.
    pub fn on_marquee_started(&mut self) {
        if self.pending_dialog_blocks() || self.transport_live {
            self.marquee_snapshot = None;
            return;
        }
        self.reset_type_ahead();
        let rows: Vec<SharedCommand> = self
            .selection
            .iter()
            .filter_map(|&i| self.collection.get(i).cloned())
            .collect();
        let anchor = self
            .selection_anchor
            .and_then(|i| self.collection.get(i).cloned());
        let current = self.current.and_then(|i| self.collection.get(i).cloned());
        self.marquee_snapshot = Some((rows, anchor, current));
    }

    /// Marquee rectangle now intersects rows `first..=last`
    /// (`-1/-1` = none). Plain marquee replaces the selection;
    /// `additive` (Ctrl/Shift currently held — the Slint side
    /// re-reports when the modifier changes mid-drag, even for an
    /// unchanged range) unions with the snapshot. `FocusedItem`/
    /// anchor follow the first intersected
    /// row, or fall back to the snapshot (additive) / none (plain)
    /// when the rectangle intersects nothing.
    pub fn on_marquee_changed(&mut self, first: i32, last: i32, additive: bool) {
        if self.pending_dialog_blocks() || self.transport_live {
            return;
        }
        let Some((base_rows, base_anchor, base_current)) = self.marquee_snapshot.clone() else {
            return;
        };
        // The drag moves selection/focus under the search anchor —
        // `on_marquee_started` already reset, but a prefix typed
        // mid-drag (keyboard while the button is held) must not
        // extend from the rectangle's landing row.
        self.reset_type_ahead();
        // Resolve the snapshot rows against the CURRENT document —
        // rows that left it (reload/merge under the drag) drop out
        // instead of resurrecting as stale indices.
        let base: Vec<usize> = base_rows
            .iter()
            .filter_map(|cmd| self.collection.position_of(cmd))
            .collect();
        self.selection = marquee_selection(&base, first, last, additive, self.collection.len());
        if first >= 0 && (first as usize) < self.collection.len() {
            self.current = Some(first as usize);
            self.selection_anchor = Some(first as usize);
        } else if additive {
            self.current = base_current
                .as_ref()
                .and_then(|cmd| self.collection.position_of(cmd));
            self.selection_anchor = base_anchor
                .as_ref()
                .and_then(|cmd| self.collection.position_of(cmd));
        } else {
            self.current = None;
            self.selection_anchor = None;
        }
    }

    /// Marquee released — keep the live selection, drop the snapshot.
    pub fn on_marquee_finished(&mut self) {
        // Mouse-up lands the selection wherever the rectangle left
        // it — an intervening action for any prefix typed mid-drag.
        if self.marquee_snapshot.take().is_some() {
            self.reset_type_ahead();
        }
    }

    /// Escape / pointer-cancel mid-marquee — restore the pre-drag
    /// selection state (comctl32 cancels the rectangle).
    pub fn on_marquee_cancelled(&mut self) {
        if let Some((rows, anchor, current)) = self.marquee_snapshot.take() {
            // Restoring the pre-drag selection moves the anchor back.
            self.reset_type_ahead();
            let mut selection: Vec<usize> = rows
                .iter()
                .filter_map(|cmd| self.collection.position_of(cmd))
                .collect();
            selection.sort_unstable();
            selection.dedup();
            self.selection = selection;
            self.selection_anchor = anchor
                .as_ref()
                .and_then(|cmd| self.collection.position_of(cmd));
            self.current = current
                .as_ref()
                .and_then(|cmd| self.collection.position_of(cmd));
        }
    }

    /// Select-all (`SelectAll`).
    pub fn select_all(&mut self) {
        self.reset_type_ahead();
        self.selection = (0..self.collection.len()).collect();
    }

    /// Select-none (`SelectNone`).
    pub fn select_none(&mut self) {
        self.reset_type_ahead();
        self.selection.clear();
    }

    /// `SelectByType` — selects every row matching `pred` (replaces the
    /// whole selection, like the specified `it.Selected = pred(c)` loop).
    fn select_by<F>(&mut self, pred: F)
    where
        F: Fn(&dyn MacroCommand) -> bool,
    {
        self.reset_type_ahead();
        let mut selection = Vec::new();
        for (i, cmd) in self.collection.commands().iter().enumerate() {
            let c = cmd.lock().unwrap_or_else(|e| e.into_inner());
            if pred(&*c) {
                selection.push(i);
            }
        }
        self.selection = selection;
    }

    /// "Select all delays" — `c is DelayCommand`.
    pub fn select_delays(&mut self) {
        self.select_by(|c| c.is_delay_command());
    }

    /// "Select all mouse moves" — `MouseCommand` with event `Move`.
    pub fn select_mouse_moves(&mut self) {
        self.select_by(|c| c.mouse_event_code() == Some(MouseEventCodes::Move));
    }

    /// `InvertSelection`.
    pub fn invert_selection(&mut self) {
        self.reset_type_ahead();
        let selected: std::collections::HashSet<usize> = self.selection.iter().copied().collect();
        self.selection = (0..self.collection.len())
            .filter(|i| !selected.contains(i))
            .collect();
    }

    /// `DeleteSelected` — logs `DeleteCommands` (unless `skip_undo`),
    /// removes the rows, marks dirty, and selects the neighbour at
    /// the first removal position (see
    /// [`Self::select_neighbour_after_removal`]), the same landing
    /// spot removal-only undo/redo uses. The `skip_undo`
    /// paste-replace caller selects the pasted rows itself, so it
    /// skips the neighbour step (which would also queue a stale
    /// ensure-visible for a row the paste is about to shift).
    pub fn delete_selected(&mut self, skip_undo: bool) {
        // Reachable via the Delete key (`command-delete-request`), which
        // bypasses menu dispatch — same owner-disabled guards as
        // `menu_action` (`ShowDialog` + hidden owner during
        // record/play transport).
        if self.pending_dialog_blocks() || self.transport_live {
            return;
        }
        if self.selection.is_empty() {
            return;
        }
        self.reset_type_ahead();
        let sel = self.selection.clone();
        if !skip_undo {
            // Pair each index with its row so a stale selection
            // index cannot misalign indices and payload lines;
            // undo restores every row at its original index (the
            // selection need not be contiguous).
            let (indices, payload_cmds): (Vec<usize>, Vec<SharedCommand>) = sel
                .iter()
                .filter_map(|&i| self.collection.get(i).cloned().map(|cmd| (i, cmd)))
                .unzip();
            let payload = Self::serialize_joined(&payload_cmds);
            self.undo.log_delete(indices, payload, &payload_cmds);
        }
        // Batched removal: the per-row loop (indent-book member scan +
        // collection memmove/label scan + selection remap, each O(n))
        // made deleting a large selection quadratic — seconds at
        // 10k+ rows. `DeleteSelected` removes the `ListViewItem`s
        // (their `IndentCount`s leave with them), then calls
        // `RedrawListViewIndent(first_selected_index)` once; a
        // surviving `FocusedItem` keeps focus (remapped in one pass).
        let removed: Vec<SharedCommand> = sel
            .iter()
            .filter_map(|&i| self.collection.get(i).cloned())
            .collect();
        indent_note_remove_indices(&self.collection, &sel, &removed);
        self.collection.remove_indices(&sel);
        self.remap_after_remove_indices(&sel);
        if !skip_undo && !removed.is_empty() {
            self.select_neighbour_after_removal(sel[0]);
        }
        self.refresh_dirty_from_saved();
        indent_redraw_from(&self.collection, sel[0]);
    }

    /// `MoveSelected(delta)` — swaps the continuous selected block with
    /// its neighbour. Non-continuous selections get the error message.
    /// Deliberate deviation: the reorder is logged for undo and
    /// marks the document dirty (see
    /// [`UndoActionKind::MoveCommands`]) — otherwise closing
    /// discarded it silently and Ctrl+Z undid an earlier edit.
    pub fn move_selected(&mut self, delta: i32) -> MenuOutcome {
        // Menu dispatch already guards, but the guard is cheap and
        // keeps the specified ShowDialog-modal invariant for any future
        // non-menu caller. `transport_live` likewise — the owner is
        // hidden for the whole record/play transport in C#.
        if self.pending_dialog_blocks() || self.transport_live {
            return MenuOutcome::Unhandled;
        }
        // Reordering moves the selected rows under the search
        // anchor (even a clamped/error move is an intervening
        // action, like an arrow key at the edge).
        self.reset_type_ahead();
        if self.selection.is_empty() || delta == 0 {
            return MenuOutcome::Handled;
        }
        let sel = self.selection.clone();
        let first = sel[0];
        let last = *sel.last().unwrap();
        let len = self.collection.len();
        if sel.len() != last - first + 1 {
            // C# the specification — "Error" caption, icon 48.
            return MenuOutcome::Notify(NotifyMsg::boxed(
                "Please select a continuous range for moving",
                "Error",
                NotifyIcon::Warning,
            ));
        }
        if (delta < 0 && first == 0) || (delta > 0 && last + 1 >= len) {
            return MenuOutcome::Handled;
        }
        let boundary = if delta < 0 { first - 1 } else { last + 1 };
        let Some(other) = self.collection.get(boundary).cloned() else {
            return MenuOutcome::Handled;
        };
        let insert_at = if delta < 0 { last } else { first };
        // Record the pre-move order for the shell tick's reveal:
        // a block moved past the viewport edge otherwise leaves
        // the selection clipped with no reveal queued, and
        // repeated moves walk it further out of sight. The tick
        // reveals only a row the move itself hid, so a selection
        // the user scrolled away from is not yanked back.
        self.note_reorder_origin();
        // Moved-block identities for the undo entry, captured
        // before the swap (the neighbour is not part of it —
        // re-placing the block alone rebuilds the prior order).
        let block: Vec<SharedCommand> = sel
            .iter()
            .filter_map(|&i| self.collection.get(i).cloned())
            .collect();
        // Pre-move stored indents of every affected row — the
        // block plus the swapped neighbour, whose indent the
        // swap resets to 0; undo records both sides so it can
        // restore the neighbour's original value.
        let indents_before = indent_snapshot(&self.collection);
        let mut affected: Vec<(SharedCommand, i32)> = block
            .iter()
            .zip(&sel)
            .map(|(row, &i)| (row.clone(), indents_before.get(i).copied().unwrap_or(0)))
            .collect();
        affected.push((
            other.clone(),
            indents_before.get(boundary).copied().unwrap_or(0),
        ));
        // `MoveSelected` re-`Insert`s the neighbour as a NEW
        // `ListViewItem` — `IndentCount` resets to 0 (never copied) —
        // and NEVER calls `RedrawListViewIndent`, so every stored indent
        // stays put (stale) except the neighbour's.
        indent_note_move_selected(&self.collection, boundary, insert_at);
        self.collection.remove_at(boundary);
        self.collection.insert_at(insert_at, other);
        // C# re-selects the moved block at its new position; the swapped
        // neighbour stays unselected. Focus/anchor ride along with their
        // row (the specified ListViewItems keep their state — `MoveSelected`
        // never calls `RefreshGrid`/`RedrawListViewIndent`, so stored
        // `IndentCount`s stay put; only the re-inserted neighbour's
        // resets to 0, mirrored in the indent book above).
        //
        // UNVERIFIED vs `MoveSelected`: the specified
        // moves the NEIGHBOUR item across the selection block (the
        // selected `ListViewItem`s never change index), so `FocusedItem`
        // follows the neighbour to `insert_at` while the selection is
        // re-applied at `[nf, nl]`. This port preserves `current`
        // (mapped below) accordingly — flagged for docs/internal notes
        // review.
        let nf = if delta < 0 { first - 1 } else { first + 1 };
        let nl = nf + (last - first);
        self.selection = (nf..=nl).collect();
        let shift = |i: Option<usize>| {
            i.map(|v| {
                if (first..=last).contains(&v) {
                    (v as i64 + delta as i64).max(0) as usize
                } else if v == boundary {
                    // The swapped neighbour also moves — C#'s
                    // `FocusedItem` is an item reference that follows it
                    // to `insert_at`; an index left stale would point at
                    // a different row.
                    insert_at
                } else {
                    v
                }
            })
        };
        self.selection_anchor = shift(self.selection_anchor).or(Some(nf));
        self.current = shift(self.current);
        let indents = self.move_indent_records(&affected);
        self.undo
            .log_move(&block, sel, (nf..=nl).collect(), indents);
        self.refresh_dirty_from_saved();
        MenuOutcome::Handled
    }

    /// `listCommands_DragDrop` — move the selected
    /// rows to the ListView `InsertionMark` position. `row`/`after` come
    /// from the DragOver midpoint rule; `row == -1` means the mark was
    /// cleared (drop does nothing).
    ///
    /// Verbatim quirks preserved:
    /// - `AppearsAfterItem` bumps the index before the `num > sel[0]`
    ///   decrement, matching the specified order of operations.
    /// - Each dragged item is re-inserted as a clone then the specified behaviour
    ///   removed — net effect is a move, but the per-item index math
    ///   (`val.Index >= num ? num + j : num + 1`) is replayed literally,
    ///   including the `num2 == val.Index` early-out.
    /// - Deliberate deviation: a drop that actually changes the
    ///   order is logged for undo and marks the document dirty
    ///   (see [`UndoActionKind::MoveCommands`]); a self-drop that
    ///   changes nothing logs nothing and stays clean.
    /// - Afterwards the moved rows stay selected, first one focused.
    pub fn reorder_drag(&mut self, row: i32, after: bool) {
        // Drag-drop bypasses menu dispatch — same owner-disabled guards
        // as `menu_action` (`ShowDialog` + hidden owner during
        // record/play transport).
        if self.pending_dialog_blocks() || self.transport_live {
            return;
        }
        // Drag-reorder moves rows under the search anchor; the
        // drag-start click does not always reset (dragging an
        // already-selected row fires no selection change).
        self.reset_type_ahead();
        if self.selection.is_empty() {
            return;
        }
        // `num = Index; if (AppearsAfterItem) num++; if (num == -1)
        // return;` — the after-bump happens BEFORE the -1 check, so a
        // stale `AppearsAfterItem` with `Index == -1` drops at 0.
        let mut num = row + i32::from(after);
        if num > self.selection[0] as i32 {
            num -= 1;
        }
        if num < 0 {
            return;
        }
        // SelectedItems in index order — C# ListView.SelectedItems is
        // index-sorted and `self.selection` is kept sorted/deduped.
        let items: Vec<SharedCommand> = self
            .selection
            .iter()
            .filter_map(|&i| self.collection.get(i).cloned())
            .collect();
        // Pre-drag index of each selected row, for the undo entry.
        let before: Vec<usize> = items
            .iter()
            .filter_map(|c| self.collection.position_of(c))
            .collect();
        // Pre-drag stored indents of the dragged rows (they travel
        // with the rows; neighbours keep theirs) — recorded so
        // undo/redo restore the exact indent layout either way.
        let indents_before = indent_snapshot(&self.collection);
        let affected: Vec<(SharedCommand, i32)> = items
            .iter()
            .zip(&before)
            .map(|(row, &i)| (row.clone(), indents_before.get(i).copied().unwrap_or(0)))
            .collect();
        // `moved` collects the Arc of every item actually relocated;
        // positions are resolved AFTER the loop because later iterations
        // shift earlier ones (C# selects the inserted clones — same set).
        let mut moved: Vec<SharedCommand> = Vec::with_capacity(items.len());
        let mut unprocessed: &[SharedCommand] = &[];
        for (j, cmd) in items.iter().enumerate() {
            // `val.Index` — the command's live index (ListViewItem.Index
            // mutates as earlier iterations insert/remove rows).
            let Some(val_index) = self.collection.position_of(cmd) else {
                continue;
            };
            if num as usize == val_index {
                // `num2 == val.Index` — drop onto itself; mark cleared,
                // stop processing further selected items (they stay put
                // and selected, like the un-cloned C# originals).
                unprocessed = &items[j..];
                break;
            }
            // `num2 = val.Index >= num ? num + j : num + 1` — indices
            // are pre-removal; the specified then inserts a clone at num2 and
            // removes the specified behaviour. Net effect: the command rests at
            // `num2 - (val_index < num2)` in post-removal coordinates,
            // which remove-then-insert reproduces exactly.
            let num2 = if val_index >= num as usize {
                num as usize + j
            } else {
                num as usize + 1
            };
            let insert_pos = num2.saturating_sub(usize::from(val_index < num2));
            // C# inserts a `Clone()` (which carries `IndentCount`) then
            // removes the specified behaviour — the stored indent TRAVELS with the
            // row; no `RedrawListViewIndent` runs, so everything else
            // keeps its (possibly stale) value.
            indent_note_move(&self.collection, val_index, insert_pos);
            self.collection.remove_at(val_index);
            self.collection
                .insert_at(insert_pos.min(self.collection.len()), cmd.clone());
            moved.push(cmd.clone());
        }
        if moved.is_empty() && unprocessed.is_empty() {
            return;
        }
        let mut sel: Vec<usize> = moved
            .iter()
            .chain(unprocessed.iter())
            .filter_map(|c| self.collection.position_of(c))
            .collect();
        sel.sort_unstable();
        sel.dedup();
        self.selection = sel;
        self.selection_anchor = self.selection.first().copied();
        // `listCommands_DragDrop` sets `Focused = true` on the first
        // moved item's clone (`j == 0`) — Enter/Backspace target it.
        // A self-drop moves nothing: FocusedItem stays untouched.
        if let Some(c) = moved.first() {
            self.current = self.collection.position_of(c);
        }
        // Log only a real reorder: every selected row back at its
        // pre-drag index (self-drop, drop inside the selection
        // span) is not a document change.
        let after: Vec<usize> = items
            .iter()
            .filter_map(|c| self.collection.position_of(c))
            .collect();
        if after.len() == before.len() && after != before {
            let indents = self.move_indent_records(&affected);
            self.undo.log_move(&items, before, after, indents);
            self.refresh_dirty_from_saved();
        }
    }

    // ---------- clipboard (cut/copy/paste) -------------------------------------

    /// `OnCopy` — selected commands' `ToString()` + `"\r\n"` each (trailing
    /// CRLF) to the OS clipboard via
    /// `ClipboardHelper.SetClipboardValue(text, preserveAfterExit: true)`.
    ///
    /// Deliberate deviation from the reference's `Clipboard.Clear()`
    /// before the set: `SetClipboardValue`'s contention gate returns
    /// WITHOUT writing when another process keeps the clipboard open
    /// (and its write retries can all fail), so clearing first wipes
    /// the user's previous clipboard and leaves nothing to paste —
    /// with Cut deleting the rows on top. The publish itself replaces
    /// every format on all backends, so the pre-clear is redundant.
    /// Returns whether the copy landed (read back from the host,
    /// tolerating owner/manager rewrites and ownership-handover
    /// timing — see [`clipboard_copy_landed`] /
    /// [`clipboard_read_back_landed`]) — the internal buffer only
    /// updates on success, and `cut` only deletes then. Without a
    /// host the internal buffer is the clipboard, so the copy
    /// always lands.
    pub fn copy(&mut self) -> bool {
        if self.selection.is_empty() {
            return false;
        }
        let rows: Vec<SharedCommand> = self
            .selection
            .iter()
            .filter_map(|&i| self.collection.get(i).cloned())
            .collect();
        if rows.is_empty() {
            return false;
        }
        let mut text = String::new();
        for cmd in &rows {
            let c = cmd.lock().unwrap_or_else(|e| e.into_inner());
            text.push_str(&c.to_line());
            text.push_str("\r\n");
        }
        if let Some(host) = &self.clipboard_host {
            clipboard::set_clipboard_value(&text, host.as_ref());
            if !clipboard_read_back_landed(host.as_ref(), &text) {
                return false;
            }
        }
        self.clipboard_text = text;
        // Remember the exact rows behind the text (see
        // `clipboard_rows`): clones, so editing the originals
        // after copying does not rewrite what a later paste
        // inserts. A row that cannot clone exactly drops the
        // whole snapshot — paste then parses the text, as
        // before, rather than restoring a partial selection.
        self.clipboard_rows = rows
            .iter()
            .map(Self::clone_row_exact)
            .collect::<Option<Vec<_>>>()
            .unwrap_or_default();
        true
    }

    /// Clone one row into a fresh object carrying its exact
    /// state — the clipboard snapshot's building block, sharing
    /// the undo restore's clone path (field snapshot applied
    /// over the clone, dormant state included).
    fn clone_row_exact(row: &SharedCommand) -> Option<SharedCommand> {
        let fields = row
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .edit_dialog_fields();
        let clone = Self::clone_snapshot_row(row, fields.as_ref())?;
        if let Some(fields) = &fields {
            clone
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .apply_edit_dialog_fields(fields);
        }
        Some(clone)
    }

    /// `OnCut` — copy then `DeleteSelected`, but only when the copy
    /// actually landed on the clipboard (see [`Self::copy`]): deleting
    /// after a failed copy would leave the rows nowhere pasteable.
    /// Returns whether the copy landed (and the rows were deleted).
    pub fn cut(&mut self) -> bool {
        if self.copy() {
            self.delete_selected(false);
            true
        } else {
            false
        }
    }

    /// `OnPaste` — splits the clipboard text into lines (CRLF, lone
    /// CR and LF are all terminators, like the file reader and the
    /// copy read-back verify), trims each segment (leading edge
    /// only here — see the loop) and runs `CreateFromCommandString`:
    /// `null` (unknown command) skips the line, a parse exception
    /// aborts the whole paste via the outer `catch`. Inserts after
    /// the first selected row (or appends) and replaces a
    /// multi-selection first. Deliberate deviation: a paste that
    /// parses to zero commands (plain text copied from another
    /// app, whitespace only) is a no-op — the specified flow still ran
    /// the multi-selection delete and the bulk-add tail, so pasting
    /// non-macro text over a multi-selection deleted those rows and
    /// inserted nothing (and marked the document dirty with an empty
    /// undo entry even for a single/no selection).
    pub fn paste(&mut self) -> MenuOutcome {
        self.paste_capped(mcr::MAX_PARSED_COMMANDS, mcr::MAX_MACRO_FILE_BYTES as usize)
    }

    /// [`Self::paste`] with explicit caps (the seam its tests use).
    /// Pasted text gets the same bounds as a file parse — the
    /// command cap (`MAX_PARSED_COMMANDS`) and the byte cap
    /// (`MAX_MACRO_FILE_BYTES`, the largest `.mcr` the file reader
    /// will load): the command cap alone left one giant line (or
    /// millions of unknown/blank lines) costing RAM and parse time
    /// proportional to the clipboard, while a byte cap below the
    /// file cap would refuse pasting rows copied from a macro the
    /// file reader itself accepts. Past either cap — or on a
    /// malformed known command — the whole paste aborts: nothing
    /// is inserted, the selection (in particular a
    /// multi-selection) is left untouched, never a silent partial
    /// paste, and the user is told why via [`MenuOutcome::Notify`]
    /// instead of the abort looking like a dead Paste command.
    fn paste_capped(&mut self, max_commands: usize, max_bytes: usize) -> MenuOutcome {
        if self.pending_dialog_blocks() || self.transport_live {
            return MenuOutcome::Unhandled;
        }
        fn abort(reason: String) -> MenuOutcome {
            MenuOutcome::Notify(NotifyMsg::boxed(
                format!("Paste aborted: {reason}. Nothing was pasted."),
                "Paste",
                NotifyIcon::Warning,
            ))
        }
        // `Clipboard.GetText()` — null/empty aborts before parsing.
        // With an OS clipboard host the internal buffer is bypassed
        // entirely (command text copied from any app pastes too).
        // Borrowed where possible so checking the byte cap never
        // clones a huge clipboard first.
        let owned: String;
        let clipboard_text: &str = match &self.clipboard_host {
            // Bounded at the host where the backend can tell up
            // front (Windows HGLOBAL scan, Wayland portal drain):
            // an oversize clipboard is refused without being
            // materialized, and reported instead of collapsing
            // into the empty-clipboard silent no-op below.
            Some(host) => match {
                let read = host.clipboard_get_text_capped(max_bytes);
                // A paste read through the playback host proves
                // the same recovery as the engine's own reads:
                // re-arm the playback read warnings (the text
                // seen is the user's current contents, never
                // transient own text, so a landed integer also
                // re-arms the not-integer warnings).
                clipboard::rearm_clipboard_warnings_after_read(host.as_ref(), &read, false);
                read
            } {
                ClipboardTextRead::TooLarge => {
                    return abort(format!(
                        "the clipboard text is too large (limit {max_bytes} bytes)"
                    ));
                }
                ClipboardTextRead::Text(Some(text)) if !text.is_empty() => {
                    owned = text;
                    &owned
                }
                _ => return MenuOutcome::Handled,
            },
            None => {
                if self.clipboard_text.is_empty() {
                    return MenuOutcome::Handled;
                }
                &self.clipboard_text
            }
        };
        if clipboard_text.len() > max_bytes {
            return abort(format!(
                "the clipboard text is too large ({} bytes, limit {max_bytes} bytes)",
                clipboard_text.len()
            ));
        }
        // A clipboard owner/manager that stores the text as a UTF-8
        // file can re-serve it with a leading BOM; it is never part
        // of the first command line, and leaving it in makes the
        // first line unparseable (aborting the whole paste).
        let clipboard_text = clipboard_text
            .strip_prefix('\u{feff}')
            .unwrap_or(clipboard_text);
        // This app's own copy still on the clipboard: restore
        // the exact copied rows instead of re-parsing their
        // text, which truncates a row whose raw operand spans
        // clipboard lines (a filename containing a newline) and
        // invents extra rows from the fragments. The match uses
        // the copy read-back tolerance, so an owner/manager
        // re-serving the copy with different line endings or a
        // trailing blank line still counts; any other clipboard
        // content parses as text below. Fresh clones each paste,
        // so repeated pastes never alias one row object.
        let snapshot_rows = if !self.clipboard_rows.is_empty()
            && clipboard_copy_landed(clipboard_text, &self.clipboard_text)
        {
            if self.clipboard_rows.len() > max_commands {
                return abort(format!(
                    "the clipboard holds more than {max_commands} commands"
                ));
            }
            self.clipboard_rows
                .iter()
                .map(Self::clone_row_exact)
                .collect::<Option<Vec<_>>>()
        } else {
            None
        };
        let parsed: Vec<SharedCommand> = match snapshot_rows {
            Some(rows) => rows,
            None => {
                let mut parsed: Vec<SharedCommand> = Vec::new();
                // CRLF, lone CR and LF all terminate a line (the file
                // reader's splitting): a clipboard owner/manager may
                // re-serve a copy with CR-only endings — the copy read-back
                // verify counts that as landed and cut deletes the rows —
                // so splitting on '\n' only merged the rows into one
                // segment (a leading COMMENT swallowed the rest as
                // payload; a leading DELAY aborted the whole paste).
                // Iterated lazily: materializing every segment first would
                // allocate a slice per line, so a clipboard of nothing but
                // line breaks cost many times its byte size before the
                // command cap could ever trip.
                for (line_no, line) in clipboard_lines(clipboard_text).enumerate() {
                    if line.is_empty() {
                        continue;
                    }
                    // Trim the LEADING edge (indented clipboard text), but
                    // never trailing spaces or tabs: they can be the empty
                    // last field of a copied command (`LABEL : `,
                    // `COMMENT : `, `COPY FILE :  : `...) or payload text
                    // itself (`COMMENT : note\t` — the dialog trims, but a
                    // hand-edited `.mcr` comment can end in a tab, and copy
                    // must round-trip it). A full trim turns `LABEL : `
                    // into `LABEL :`, which the parser rejects — aborting
                    // the WHOLE paste, so copying any row with an empty
                    // trailing field made paste silently do nothing.
                    let trimmed = line.trim_start();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let cmd = match mcr::parse_command_string_auto(trimmed) {
                        Ok(Some(cmd)) => Some(cmd),
                        Ok(None) | Err(_) if trimmed.ends_with('\t') => {
                            // External clipboard text (spreadsheet TSV, a
                            // trailing tab after a bare keyword like `ENDIF\t`)
                            // still parses via the old tab-trimmed retry; a
                            // copied row never reaches here because its
                            // payload tab already parsed above.
                            let retry = trimmed.trim_end_matches('\t');
                            match mcr::parse_command_string_auto(retry) {
                                Ok(cmd) => cmd,
                                Err(e) => {
                                    return abort(format!(
                                        "line {} could not be parsed ({})",
                                        line_no + 1,
                                        mcr::truncate_error_text(&e.message)
                                    ));
                                }
                            }
                        }
                        Ok(None) => None,
                        Err(e) => {
                            return abort(format!(
                                "line {} could not be parsed ({})",
                                line_no + 1,
                                mcr::truncate_error_text(&e.message)
                            ));
                        }
                    };
                    // `null` (unknown command) skips the line.
                    if let Some(cmd) = cmd {
                        if parsed.len() >= max_commands {
                            return abort(format!(
                                "the clipboard holds more than {max_commands} commands"
                            ));
                        }
                        parsed.push(cmd);
                    }
                }
                parsed
            }
        };

        if parsed.is_empty() {
            // Nothing pasteable — keep the selection (in particular do
            // not run the multi-selection replace delete below), the
            // dirty flag, and the undo stack untouched.
            return MenuOutcome::Handled;
        }
        let sel = self.selection.clone();
        // Pasting the exact rows of a contiguous multi-selection
        // over themselves changes nothing — the replace below
        // would delete and re-insert identical rows at the same
        // position. Logging it anyway enabled a phantom Ctrl+Z
        // (undo appeared to do nothing) and, worse, truncated a
        // pending redo tail, the same no-change hazard the empty
        // paste above and a no-change bulk edit already avoid.
        // A non-contiguous selection is NOT a no-change paste:
        // the pasted block lands at the first selected index, so
        // identical rows still reorder the document.
        if sel.len() > 1 && sel.windows(2).all(|w| w[1] == w[0] + 1) {
            let selected: Vec<SharedCommand> = sel
                .iter()
                .filter_map(|&i| self.collection.get(i).cloned())
                .collect();
            if selected.len() == sel.len()
                && Self::serialize_commands(&selected) == Self::serialize_commands(&parsed)
            {
                return MenuOutcome::Handled;
            }
        }
        // Rows insert and the selection jumps to them — a live
        // search prefix must not extend from the pasted rows.
        self.reset_type_ahead();
        let mut at = sel.first().map(|&i| i + 1).unwrap_or(self.collection.len());
        // Pasting over a multi-selection replaces it as ONE user
        // action: capture the deleted rows (with their positions)
        // and log a single replace entry below, so one undo
        // restores the exact prior document instead of first
        // removing the pasted rows and leaving the deleted ones
        // for a second undo.
        let replaced = if sel.len() > 1 {
            // Pair each index with its row so a stale selection
            // index cannot misalign indices and payload lines.
            let (indices, deleted): (Vec<usize>, Vec<SharedCommand>) = sel
                .iter()
                .filter_map(|&i| self.collection.get(i).cloned().map(|cmd| (i, cmd)))
                .unzip();
            let replaced = ReplacedRows {
                indices,
                commands_str: Self::serialize_joined(&deleted),
                rows: deleted.iter().map(Arc::downgrade).collect(),
                fields: UndoEngine::snapshot_fields(&deleted),
                snapshot: deleted.clone(),
            };
            self.delete_selected(true);
            at = at.saturating_sub(1);
            Some(replaced)
        } else {
            None
        };
        let ins_at = at.min(self.collection.len());
        // `BulkAddCommands(list, num)` — fresh `ListViewItem`s
        // (`IndentCount` 0) then `RedrawListViewIndent(num)`.
        indent_note_insert(&self.collection, ins_at, &parsed);
        self.collection
            .insert_range_at(ins_at, parsed.iter().cloned());
        self.refresh_dirty_from_saved();
        let payload = Self::serialize_commands(&parsed);
        match replaced {
            Some(replaced) => self.undo.log_replace(ins_at, payload, &parsed, replaced),
            None => self
                .undo
                .log(UndoActionKind::AddCommands, ins_at, payload, &parsed),
        }
        indent_redraw_from(&self.collection, ins_at);
        // The pasted rows become the selection (anchor/focus on the
        // first), like redo of this same paste and like insert/move:
        // leaving the pre-paste selection in place made the next
        // copy/delete/edit act on that old row instead of on what
        // was just pasted (and an append-paste left no selection).
        self.selection = (ins_at..ins_at + parsed.len()).collect();
        self.selection_anchor = Some(ins_at);
        self.current = Some(ins_at);
        // `BulkAddCommands(list, num)` -> `EnsureVisible(num)` when the
        // insert point isn't the last row.
        if ins_at < self.collection.len().saturating_sub(1) {
            self.pending_ensure_visible = Some(ins_at);
        }
        MenuOutcome::Handled
    }

    // ---------- find / bulk ops / misc edit --------------------------------------

    /// `FindCommand` — searches what each row shows (command name
    /// and detail columns) and the `.mcr` serialization
    /// case-insensitively, and selects the first matching
    /// command's row. Searching only the serialization made the
    /// visible spelling unreachable whenever the two differ
    /// (`END IF` vs `ENDIF`, `DIAL-UP/VPN` vs `RASCONNECT`, a hex
    /// colour vs its decimal value, `Rel X = 10`, an unescaped
    /// caption or text body); searching only the display would
    /// lose the file spellings and fields no column shows. The
    /// two match sets merge per row (see `find_visits`) so a
    /// repeat walks each occurrence once. C# calls `SelectNone()`
    /// + `Selected = true` + `EnsureVisible` only — it never
    /// touches `FocusedItem`, so the focused row (`current`) and
    /// the shift-select anchor survive unchanged. Returns the
    /// selected index (app should EnsureVisible).
    ///
    /// Repeating the same query while the previous match row is
    /// still the sole selection advances to the next match,
    /// wrapping to the first after the last — otherwise every
    /// match past the first is unreachable from Find. An empty
    /// query matches nothing (the C# `IndexOf("") == 0` quirk
    /// jumped the selection to row 0).
    pub fn find(&mut self, text: &str) -> Option<usize> {
        // The prompt's OK callback bypasses menu dispatch, so guard
        // here like `type_ahead`: a dialog pending, or transport
        // started while the prompt was up (global hotkey), leaves
        // the owner disabled/hidden — selection must not move.
        if self.pending_dialog_blocks() || self.transport_live {
            return None;
        }
        // Case-insensitive search. Folding is per-char simple case
        // folding (the same basis as the engine's case-insensitive
        // comparisons), NOT full `to_lowercase()`: full folding
        // expands 'İ' to 'i' + combining dot, so a plain "i" query
        // matched it, and it leaves 'ſ'/'µ' unfolded, so
        // "secret"/"μ" missed rows containing them. The shared
        // invisible set drops out of needle and haystack alike,
        // space lookalikes and control chars match as the plain
        // space, and both sides are canonically decomposed (see
        // `find_search_chars`), so a pasted query matches the text
        // as it reads, decomposed or precomposed.
        let needle: Vec<char> = find_search_chars(text, true)
            .into_iter()
            .map(|(c, _)| c)
            .collect();
        if needle.is_empty() {
            // Empty, or nothing but invisible format chars: like
            // the empty query it matches nothing and leaves the
            // prefill query untouched — remembering a blank-looking
            // query would prefill a prompt that can only no-op.
            self.last_find = None;
            return None;
        }
        // Remember for prefill even if nothing matches below.
        self.find_query = text.to_string();
        let (display_segments, serialized_segments) = find_row_segments(&self.collection);
        let display_doc = FindDocument::new(&display_segments);
        let serialized_doc = FindDocument::new(&serialized_segments);
        if needle.len() > display_doc.haystack.len() && needle.len() > serialized_doc.haystack.len()
        {
            // Longer than the whole document either way it is
            // spelled: cannot match, and the scan below stays
            // linear in document + query however much was pasted
            // into the prompt.
            self.last_find = None;
            return None;
        }
        let mut fallback = vec![0_usize; needle.len()];
        let mut len = 0_usize;
        for i in 1..needle.len() {
            while len > 0 && needle[i] != needle[len] {
                len = fallback[len - 1];
            }
            if needle[i] == needle[len] {
                len += 1;
            }
            fallback[i] = len;
        }
        let visits = find_visits(
            display_doc.matches(&needle, &fallback, true),
            serialized_doc.matches(&needle, &fallback, false),
        );
        if visits.is_empty() {
            self.last_find = None;
            return None;
        }
        // Continue past the previous match only for an unchanged
        // repeat. The recorded offset belongs to the document it
        // was found in: if the document was replaced/edited since
        // and the same row index happens to be selected, resuming
        // from the stale offset would skip matches before it — so
        // only resume while the offset still holds this match on
        // the recorded row, otherwise restart from the top. The
        // recorded search-char index is checked against the
        // current haystack (same byte offset, still a match)
        // rather than searched for by offset: decomposition pieces
        // share their source char's offset, so an offset search
        // could land on the wrong piece and restart forever.
        let start = match &self.last_find {
            Some((query, pos, row, at, display, ordinal))
                // The search is case-insensitive, ignores the
                // invisible set, reads space lookalikes as the
                // plain space and decomposes both sides, so a
                // repeat differing only in query case, pasted
                // format chars, which space it carries or whether
                // it is decomposed is the same search and advances
                // instead of restarting.
                if find_search_chars(query, true)
                    .into_iter()
                    .map(|(c, _)| c)
                    .eq(needle.iter().copied())
                    && self.selection == [*row]
                    && if *display {
                        display_doc.still_matches(&needle, *row, *pos, *at)
                    } else {
                        serialized_doc.still_matches(&needle, *row, *pos, *at)
                    } =>
            {
                visits
                    .iter()
                    .position(|v| v.row == *row && v.ordinal == *ordinal)
                    .map_or(0, |i| (i + 1) % visits.len())
            }
            _ => 0,
        };
        let visit = visits[start];
        let idx = visit.row;
        if idx >= self.collection.len() {
            self.last_find = None;
            return None;
        }
        // Find moved the selection to the match — the next typed
        // char starts a fresh search there, not an extension of
        // the pre-Find prefix. (The Find prompt dialog already
        // reset on open; this covers a prompt-less repeat Find.
        // A no-match Find above leaves selection and buffer as-is.)
        self.reset_type_ahead();
        self.selection = vec![idx];
        self.last_find = Some((
            text.to_string(),
            visit.pos,
            idx,
            visit.at,
            visit.display,
            visit.ordinal,
        ));
        Some(idx)
    }

    /// Query to prefill the Find prompt with ("" before the first
    /// non-empty Find).
    pub fn find_query(&self) -> &str {
        &self.find_query
    }

    /// `BulkEditDelays` apply step — the dialog already ran; `mode`/`value`
    /// come from `BulkEditTimeoutsForm`. The specified handler only calls
    /// `FormatListItem` per row and never rebuilds the ListView, so the
    /// selection/focus survive. Deliberate deviation: it also never set
    /// `WasChanged`, so closing after a bulk delay change silently
    /// discarded it; `dirty` is recomputed from the saved snapshot
    /// instead (a bulk-set to the already-saved values stays clean).
    pub fn bulk_set_delays(&mut self, mode: DelayResetMode, value: i32) {
        // The apply callback bypasses menu dispatch (the prompt opened
        // earlier) — same owner-disabled guards as `menu_action`,
        // including transport started while the prompt was up.
        if self.pending_dialog_blocks() || self.transport_live {
            return;
        }
        // Bulk-apply rewrites row content under the search anchor
        // (the prompt dialog already reset on open/close; this
        // covers the apply step itself). An empty selection applies
        // to nothing and keeps the buffer, like a no-op paste.
        if !self.selection.is_empty() {
            self.reset_type_ahead();
        }
        let before = self.bulk_edit_before();
        let sel = self.selection.clone();
        for i in sel {
            let Some(cmd) = self.collection.get(i).cloned() else {
                continue;
            };
            let mut c = cmd.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ms) = c.delay_milliseconds() {
                let applies = match mode {
                    DelayResetMode::All => true,
                    DelayResetMode::NotGreater => ms > value,
                    DelayResetMode::NotLess => ms < value,
                };
                if applies {
                    c.set_delay_milliseconds(value);
                }
            }
        }
        self.log_bulk_edit(before);
        self.refresh_dirty_from_saved();
    }

    /// `BulkEditCoordsViaPrompt` apply step — shifts mouse X or Y by
    /// `delta` on the selection (RelativeToCurrentMousePosition commands
    /// are skipped inside `shift_coordinates`). Same deliberate deviation
    /// as [`Self::bulk_set_delays`]: selection retained, but `dirty` is
    /// recomputed from the saved snapshot instead of never being set.
    pub fn bulk_shift_coords(&mut self, is_x: bool, delta: i32) {
        // Same owner-disabled guards as `bulk_set_delays`.
        if self.pending_dialog_blocks() || self.transport_live {
            return;
        }
        // Same anchor reasoning as `bulk_set_delays`.
        if !self.selection.is_empty() {
            self.reset_type_ahead();
        }
        let before = self.bulk_edit_before();
        let sel = self.selection.clone();
        for i in sel {
            let Some(cmd) = self.collection.get(i).cloned() else {
                continue;
            };
            let mut c = cmd.lock().unwrap_or_else(|e| e.into_inner());
            c.shift_coordinates(if is_x { delta } else { 0 }, if is_x { 0 } else { delta });
        }
        self.log_bulk_edit(before);
        self.refresh_dirty_from_saved();
    }

    /// `CalcDuration` — total milliseconds of DELAY commands in the
    /// selection; the message text for the specified MessageBox.
    pub fn calc_duration(&self) -> String {
        let mut total: i64 = 0;
        let mut found = false;
        for &i in &self.selection {
            if let Some(cmd) = self.collection.get(i) {
                let c = cmd.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(ms) = c.delay_milliseconds() {
                    found = true;
                    total += ms as i64;
                }
            }
        }
        // Key the "none found" message on whether a DELAY was selected,
        // not on the sum: a lone `DELAY : 0` (the insert default) or a
        // cancelling +100/-100 pair totals 0 but is not "no delays".
        if !found {
            "No 'delays' found in the selection".to_string()
        } else {
            format!("The total duration is {total} milliseconds")
        }
    }

    // ---------- file ops ---------------------------------------------------------

    /// `NewMacro` — the caller already passed the dirty gate.
    pub fn new_macro(&mut self) {
        self.collection.clear();
        indent_note_clear(&self.collection);
        self.file_path = None;
        self.title_set = true;
        self.title_license_suffix = false;
        self.dirty = false;
        self.saved_text = Some(String::new());
        self.undo.reset();
        self.clear_list_view_state();
        self.pending_dialog = None;
        self.pending_dialog_presented = false;
        self.pending_record_mode = None;
        self.pending_record_at = None;
        self.record_replace_rollback = None;
        // `x_times_restore` is NOT cleared: it is a settings-level
        // obligation (`_tmpXTimesPlayback`) released only by
        // `playback_finished`; dropping it here would make the
        // persisted X-times count permanent.
    }

    /// `LoadFile(path, insert: false)` — missing file is a silent no-op
    /// (`FileOutcome::NotFound`); relative paths without a drive/`:` are
    /// resolved against the CWD like the specified `CurrentDirectory` quirk
    /// (Unix absolute paths are exempt — they contain no `:` either but
    /// are already absolute).
    pub fn open_file(&mut self, path: &Path) -> FileOutcome {
        // NO modality guard — `LoadFile` has none in the specified. `WM_SHOWME`
        // is dispatched inside whatever nested message loop is active,
        // including a command edit/insert form's `ShowDialog`
        // or
        // the Settings `ShowDialog`, so `ShowMe -> OpenFile -> LoadFile`
        // and the FileSystemWatcher
        // `Changed -> LoadFile` handler (the specification, itself on
        // a threadpool thread) both mutate `_commands` while a dialog
        // is up. `LoadFile`'s `Items.Clear()` detaches the pending
        // dialog's `ListViewItem`/`Command`; the still-open form's
        // OK/Cancel then writes into orphaned objects — `load_file`
        // mirrors that by clearing `pending_dialog`, after which the
        // shell's stale `dialog_id` check drops the dialog's
        // confirm/cancel (W3-M5: the forwarded open must NOT be
        // dropped here).
        //
        // Menu-driven opens can't reach this ungated: `dispatch`
        // refuses every action while `pending_dialog_blocks()` —
        // only the programmatic callers (ShowMe, file-watch reload,
        // welcome-recent pick, argv startup) land here directly, and
        // all of them are ungated in the specified too.
        //
        // DELIBERATE difference: unlike `menu_action`/`dispatch` (which
        // refuse every action while `transport_live`), this does NOT
        // check `transport_live`. That is spec-faithful — the file-watch
        // reload prompt and `ShowMe -> OpenFile -> LoadFile` are not
        // owner-disabled-gated in the specified behaviour either; `LoadFile`
        // during playback mutates `_commands` there too (the hidden
        // owner only blocks user input, not these programmatic
        // callers).
        self.load_file(path, false)
    }

    /// `ImportMacro`/`LoadFile(path, insert: true)` — inserts after the
    /// first selected row, or at index 0 with no selection (C# quirk:
    /// NOT the end). Logs `AddCommands`, marks dirty.
    pub fn import_file(&mut self, path: &Path) -> FileOutcome {
        // Same modal guard as `insert_command` — a pending edit/insert
        // dialog must not see its rows shift under it.
        if self.pending_dialog_blocks() {
            return FileOutcome::NotFound;
        }
        self.load_file(path, true)
    }

    /// Startup argv load — `LoadFile(CmdArgsList[1])` runs BEFORE the
    /// license check's `Text += _titleSuffix`, so
    /// this title KEEPS the license suffix. Every later `NewFile`/
    /// `LoadFile`/`SaveAs` drops it permanently.
    pub fn open_file_startup(&mut self, path: &Path) -> FileOutcome {
        let outcome = self.open_file(path);
        self.title_license_suffix = true;
        outcome
    }

    fn load_file(&mut self, path: &Path, insert: bool) -> FileOutcome {
        let resolved = resolve_path(path);
        // `File.Exists` returns false on ANY error — missing file,
        // EACCES, ENAMETOOLONG, ELOOP, AND directories — so the open is
        // a silent no-op (`FileOutcome::NotFound`). Probe existence
        // separately from the read: any probe error maps to NotFound
        // (behaviour compatibility), while an error during the actual read of a file
        // that passed the probe is a real IO failure -> ReadError (the
        // "Cannot load" dialog; `File.ReadAllText` throws there).
        match std::fs::metadata(&resolved) {
            Ok(md) if md.is_dir() => return FileOutcome::NotFound,
            Ok(_) => {}
            Err(_) => return FileOutcome::NotFound,
        }
        let text = match mcr::read_text_csharp_path(&resolved) {
            Ok(text) => text,
            Err(e) => {
                // `AddRecent` runs before the read attempt — an IO
                // failure on an existing file still lands in Recent.
                self.record_recent(&resolved);
                return FileOutcome::ReadError(e.to_string());
            }
        };
        // C# AddRecent runs before parsing, right after the exists check.
        self.record_recent(&resolved);
        let parsed = match mcr::parse_commands(&text) {
            Ok(cmds) => cmds,
            Err(e) => return FileOutcome::ParseError(e.to_string()),
        };
        let count = parsed.len();
        // `LoadFile` passes `num + 1` to `BulkAddCommands`: the first
        // selected row + 1 for import, 0 (`num == -1`) for a fresh open.
        let ensure_at = if insert {
            self.selection
                .first()
                .map(|&i| (i + 1).min(self.collection.len()))
                .unwrap_or(0)
        } else {
            0
        };

        if !insert {
            self.collection.clear();
            for cmd in parsed {
                // `add` registers LABELs and inlines PLAY MACRO files —
                // the engine collection's load path (eng-collection bead).
                self.collection.add(cmd);
            }
            self.file_path = Some(resolved.clone());
            self.title_set = true;
            self.title_license_suffix = false;
            self.sync_file_watch(&resolved);
            // Drop reload prompts queued while the tick was blocked
            // (native picker/prompt up) for a change this load has
            // already incorporated — but only while the file still
            // holds exactly what was just read; if it changed again
            // during the load, the queued prompt must still fire.
            if let Some(w) = &self.file_watch {
                if w.watched_path() == crate::file_watch::canon(&resolved) {
                    // Raw snapshot that still decodes to exactly what
                    // was loaded: queued prompts are stale, and a
                    // late duplicate event for this same change must
                    // not prompt again after the reload.
                    // Bounded like the load itself: the file may
                    // have been swapped for a FIFO/device or grown
                    // past the macro cap since the read above.
                    if let Some(raw) = crate::file_watch::read_macro_bytes_capped(&resolved) {
                        if mcr::decode_csharp_bytes(&raw) == text {
                            w.clear_pending();
                            w.note_known_content(&resolved, &raw);
                        }
                    }
                }
            }
            self.dirty = false;
            self.saved_text = Some(Self::serialize_commands(self.collection.commands()));
            self.undo.reset();
            // `Items.Clear()` + `BulkAddCommands(.., 0)` — every
            // `ListViewItem` is fresh; the next book access rebuilds
            // structurally like `RedrawListViewIndent(0)`.
            indent_note_clear(&self.collection);
            self.clear_list_view_state();
            self.pending_dialog = None;
            self.pending_dialog_presented = false;
            self.pending_record_mode = None;
            self.pending_record_at = None;
            self.record_replace_rollback = None;
            // `x_times_restore` is NOT cleared: it is a settings-level
            // obligation (`_tmpXTimesPlayback`) released only by
            // `playback_finished`; dropping it here would make the
            // persisted X-times count permanent.
        } else {
            // Import inserts rows under the search anchor (selection
            // remaps onto the same rows, but the names around it
            // change) — a live prefix must not extend across it.
            // An empty import inserts nothing and keeps the buffer,
            // like a no-op paste. (The fresh-open branch resets via
            // `clear_list_view_state`.)
            if count > 0 {
                self.reset_type_ahead();
            }
            // `BulkAddCommands(parsed, ensure_at)` — fresh
            // `ListViewItem`s then `RedrawListViewIndent(ensure_at)`.
            indent_note_insert(&self.collection, ensure_at, &parsed);
            self.collection
                .insert_range_at(ensure_at, parsed.iter().cloned());
            self.refresh_dirty_from_saved();
            // An empty import (empty file, or only blank/unknown
            // lines) changed nothing: logging an empty `AddCommands`
            // entry would enable Undo for a no-op Ctrl+Z and, worse,
            // truncate a pending redo tail — the same phantom-entry
            // hazard the empty-paste path already avoids. Only a
            // real insert is an undoable edit.
            if count > 0 {
                let payload = Self::serialize_commands(&parsed);
                self.undo
                    .log(UndoActionKind::AddCommands, ensure_at, payload, &parsed);
            }
            indent_redraw_from(&self.collection, ensure_at);
            // `BulkAddCommands` preserves the existing rows' selection —
            // indices at/past the insert point shift by the added count.
            self.remap_after_insert(ensure_at, parsed.len());
        }
        // `BulkAddCommands` -> `EnsureVisible(index)` when the insert
        // point isn't the last row. An empty import inserted no row
        // to reveal — queueing one would yank the scroll position
        // for a no-op.
        if count > 0 && ensure_at < self.collection.len().saturating_sub(1) {
            self.pending_ensure_visible = Some(ensure_at);
        }
        FileOutcome::Loaded { count }
    }

    /// `Save` — named file writes directly; Untitled + non-empty asks for
    /// a path (`PickSaveFile`); Untitled + empty is a no-op.
    pub fn save(&mut self) -> MenuOutcome {
        if let Some(path) = self.file_path.clone() {
            return match self.save_file(&path) {
                Ok(()) => MenuOutcome::Handled,
                // Match the save-as/close/compile paths' error-level
                // "Error" dialog — Warning icon, same as the other
                // "Error"-caption notifications.
                Err(e) => MenuOutcome::Notify(NotifyMsg::boxed(
                    e.to_string(),
                    "Error",
                    NotifyIcon::Warning,
                )),
            };
        }
        if self.collection.is_empty() {
            MenuOutcome::Handled
        } else {
            MenuOutcome::PickSaveFile
        }
    }

    /// `SaveAs` — empty list shows the specified error instead of the dialog.
    pub fn save_as(&mut self) -> MenuOutcome {
        if self.collection.is_empty() {
            // C# the specification — "Error" caption, no icon.
            return MenuOutcome::Notify(NotifyMsg::boxed(
                "Nothing to save. The list is empty",
                "Error",
                NotifyIcon::None,
            ));
        }
        MenuOutcome::PickSaveFile
    }

    /// `SaveFile(path)` — writes `.mcr` lines, clears dirty, records the
    /// path as current. Returns the I/O error like a failed
    /// `StreamWriter`.
    ///
    /// `SaveFile` writes bytes ONLY — it
    /// never touches `Text`, so a plain `Save` keeps whatever title
    /// suffix the last `Text` rewrite left (the startup `_titleSuffix`
    /// survives). Only `SaveAS`/`NewFile`/`LoadFile` rewrite `Text`;
    /// see [`AppState::save_as_file`] for the SaveAs tail.
    pub fn save_file(&mut self, path: &Path) -> io::Result<()> {
        self.save_file_expecting(path, None)
    }

    /// [`AppState::save_file`] with the picker's confirm-time
    /// before-state (see [`AppState::save_as_file_expecting`]):
    /// the guarded write rechecks against that snapshot, not a
    /// fresh one, so a target that appeared or changed while the
    /// overwrite prompt was open refuses instead of being
    /// clobbered unasked.
    fn save_file_expecting(
        &mut self,
        path: &Path,
        expecting: Option<&crate::file_watch::DiskSnapshot>,
    ) -> io::Result<()> {
        // Clean save to the current file is a no-op: the document
        // already matches the last loaded/saved snapshot, so
        // rewriting would only canonicalise the file in place —
        // dropping hand-added blank/unknown lines, a BOM, CRLF
        // endings and non-canonical spellings the parser accepted,
        // and churning mtime (or clobbering an external edit the
        // reload prompt has not resolved yet). A missing file
        // still falls through and is recreated, and a genuinely
        // changed document still writes the canonical form.
        // `save_as_file` invalidates the snapshot when the target
        // is a different path, so Save-As always writes.
        if self.pending_dialog.is_none()
            && self.file_path.as_deref() == Some(path)
            && self.saved_text.as_deref()
                == Some(Self::serialize_commands(self.collection.commands()).as_str())
            && std::fs::metadata(path).is_ok_and(|md| md.is_file())
            // A confirm-time snapshot that no longer matches means
            // the file changed while the overwrite prompt was
            // open: the clean no-op would silently keep that
            // unseen content and report success, so fall through
            // to the guarded write, which refuses against the
            // snapshot and keeps the document dirty.
            && expecting.is_none_or(|snapshot| snapshot.matches_current(path))
        {
            self.sync_file_watch(path);
            self.title_set = true;
            self.dirty = false;
            return Ok(());
        }
        // `StreamWriter.WriteLine` emits `Environment.NewLine` — CRLF
        // on Windows, LF on macOS/Linux — as the per-command TERMINATOR
        // only: a `'\n'` embedded inside a `to_line()` payload (raw
        // unescaped fields) must stay LF, so no global replace.
        // `File.CreateText` is UTF-8 without BOM — `fs::write` too.
        let newline = if cfg!(windows) { "\r\n" } else { "\n" };
        let mut text = String::new();
        for cmd in self.collection.commands() {
            // Recover a poisoned command lock like the engine does —
            // skipping it would silently drop the command from the
            // saved `.mcr` (data loss).
            let c = cmd.lock().unwrap_or_else(|e| e.into_inner());
            text.push_str(&c.to_line());
            text.push_str(newline);
        }
        // Saving the current file over an external change the
        // reload prompt has not resolved yet (deferred behind a
        // modal/transport, or the watcher event missed) would
        // clobber that version unseen: the guarded writer below
        // only rechecks against a snapshot taken now, which
        // already contains the external bytes, and its success
        // path clears the queued prompt as stale. Refuse once —
        // document stays dirty, external bytes stay, the reload
        // prompt is (re)queued — noting the external bytes as
        // known so saving again after the refusal (or declining
        // the prompt) deliberately overwrites. A picker-confirmed
        // Save-As (`expecting`) already guards its overwrite
        // against the confirm-time snapshot. A clean save over a
        // still-regular file never reaches here (the no-op above
        // preserves the external version and its prompt), but a
        // clean document whose file was replaced by a non-file
        // (directory, FIFO, …) falls through the no-op and lands
        // here: the path no longer holds the document, so the
        // refusal must dirty it like any other failed save —
        // otherwise closing skips the save prompt and the only
        // copy is lost. Invalidate the saved snapshot too, so
        // undoing back to the loaded content cannot read clean
        // against a path that holds something else.
        if expecting.is_none() && self.file_path.as_deref() == Some(path) {
            if let Some(w) = &self.file_watch {
                if let Some(disk_bytes) = w.unacknowledged_disk_change(path, text.as_bytes()) {
                    if let Some(bytes) = &disk_bytes {
                        w.note_known_content(path, bytes);
                    }
                    w.queue_reload_prompt(path);
                    self.saved_text = None;
                    self.dirty = true;
                    return Err(crate::file_watch::external_change_error(path));
                }
            }
        }
        // `SaveAS` calls `InitFileSystemWatcher` BEFORE `SaveFile`
        //, and `SaveFile` wraps the write in
        // `EnableRaisingEvents = false` — arm
        // the watcher first so its suppression covers this write.
        self.sync_file_watch(path);
        let before = match (&self.file_watch, expecting) {
            (Some(w), Some(snapshot)) => {
                w.begin_self_write_expecting(path, text.as_bytes(), snapshot)
            }
            (Some(w), None) => w.begin_self_write(path, text.as_bytes()),
            // No watcher could arm (unwatchable parent): the
            // guarded write still needs its before-state.
            (None, Some(snapshot)) => snapshot.clone(),
            (None, None) => crate::file_watch::capture_disk_snapshot(path),
        };
        // Atomic tmp+rename (symlink/permission-preserving) instead of
        // the truncating `fs::write`: a crash or full disk mid-save
        // must not destroy the user's only copy of the macro. The
        // guarded variant additionally rechecks the disk against
        // `before` immediately before the rename — and verifies
        // each chunk of an in-place commit (hard-linked /
        // other-owned / read-only-directory shapes) against it —
        // so an external write landing mid-save aborts the save
        // (dirty stays set, reload prompt queues) instead of
        // being silently overwritten. The watcher suppression
        // above is content-keyed, so the rename echo is dropped
        // the same way.
        let written = crate::file_watch::write_file_guarded(path, text.as_bytes(), &before);
        if let Some(w) = &self.file_watch {
            w.end_self_write(written.is_ok());
        }
        if written.is_err() {
            // The document is not on disk at the target — a clean
            // document reaches here when its file vanished or was
            // replaced and recreating it failed, and a dirty one
            // when the write itself failed. Invalidate the snapshot
            // (like a failed Save-As to a new path) so the document
            // stays dirty and closing still prompts, instead of
            // reading clean against a snapshot no file holds.
            self.saved_text = None;
            self.dirty = true;
        }
        written?;
        // Drop reload prompts queued while the tick was blocked
        // (native picker/prompt up) for an external change this save
        // has just overwritten — prompting afterwards would offer to
        // "reload" the just-saved content over edits made since.
        // Only while the file still holds exactly what was written;
        // a change landing after the write must still prompt.
        if let Some(w) = &self.file_watch {
            if w.watched_path() == crate::file_watch::canon(path)
                && crate::file_watch::read_macro_bytes_bounded(path, text.len() as u64)
                    .is_some_and(|cur| cur == text.as_bytes())
            {
                w.clear_pending();
            }
        }
        self.file_path = Some(absolutize_path(path));
        self.title_set = true;
        self.dirty = false;
        self.saved_text = Some(Self::serialize_commands(self.collection.commands()));
        Ok(())
    }

    /// `SaveAS` post-dialog tail: assigns
    /// `_strCurrentFile` and rewrites `Text` to
    /// `"OpenMacroRecorder - {file}"` — permanently dropping the
    /// startup `_titleSuffix` — BEFORE calling `SaveFile`. C# sets the
    /// title even when the subsequent write fails, so the flag clears
    /// up front here too.
    pub fn save_as_file(&mut self, path: &Path) -> io::Result<()> {
        self.save_as_file_inner(path, None)
    }

    /// [`AppState::save_as_file`] honouring the snapshot the
    /// save picker took before its overwrite prompt: a target
    /// that appeared or changed while that prompt was open was
    /// never the file the user confirmed replacing, so the save
    /// refuses (document stays dirty, current file untouched)
    /// instead of clobbering it — the same contract the compile
    /// export already honours.
    pub(crate) fn save_as_file_expecting(
        &mut self,
        path: &Path,
        snapshot: &crate::file_watch::DiskSnapshot,
    ) -> io::Result<()> {
        self.save_as_file_inner(path, Some(snapshot))
    }

    fn save_as_file_inner(
        &mut self,
        path: &Path,
        expecting: Option<&crate::file_watch::DiskSnapshot>,
    ) -> io::Result<()> {
        // The native picker returns an absolute `FileName`, but the
        // typed-path fallback passes whatever was typed — absolutize
        // like `open_file`'s `resolve_path` so `_strCurrentFile` (and
        // the title, scheduler and edit-in-notepad paths derived from
        // it) never carry a cwd-relative spelling.
        let path = absolutize_path(path);
        let previous_path = self.file_path.clone();
        if previous_path.as_deref() != Some(path.as_path()) {
            // The saved-content snapshot describes the previous
            // file, not this target: invalidate it up front so
            // `save_file`'s clean-save no-op can never skip the
            // write to a different path (the failure branch below
            // keeps it invalidated; success re-anchors it).
            self.saved_text = None;
        }
        self.file_path = Some(path.clone());
        self.title_set = true;
        self.title_license_suffix = false;
        // On failure `save_file` invalidates the snapshot and keeps
        // the document dirty — for a different target the current
        // path holds something else (or nothing), and onto the same
        // path a clean document only attempts the write when that
        // file no longer holds the snapshot either.
        self.save_file_expecting(&path, expecting)
    }

    /// `InitFileSystemWatcher` — (re)arm on `path`; a watcher already on
    /// the same file is kept. No-op for paths with no watchable parent.
    fn sync_file_watch(&mut self, path: &Path) {
        // Resolve through `FileWatch::canon` itself — canonicalize,
        // else canonicalize the PARENT and re-append the name.
        // `absolute()` alone does NOT resolve symlinks, so for a
        // not-yet-existing file `/tmp/x.mcr` compared unequal to the
        // watcher's stored `/private/tmp/x.mcr` and tore the watcher
        // down on EVERY `save_file` attempt while the file stayed
        // missing. Going through `canon` (instead of a synchronous
        // `canonicalize` first) also bounds this probe against a
        // dead share and populates its cache, so the comparisons
        // and `begin_self_write` that follow in the same open/save
        // do not re-probe the same spelling.
        let abs = crate::file_watch::canon(path);
        let current = self
            .file_watch
            .as_ref()
            .map(|w| (w.watched_path().to_path_buf(), w.is_dead() || w.is_stale()));
        if !crate::file_watch::needs_rearm(
            current.as_ref().map(|(p, dead)| (p.as_path(), *dead)),
            &abs,
        ) {
            return;
        }
        // A same-file re-arm (backend died, parent recreated)
        // inherits the old watcher's queued prompts and known
        // content — dropping them loses a deferred reload prompt
        // and lets the next dirty Save overwrite an external
        // version that landed while the old watch was stranded.
        // The same holds when the opened path is a symlink whose
        // target changed: the canonical path differs, but it is
        // still the same document, and dropping the known content
        // left the next dirty Save nothing to compare the new
        // target against. If the re-arm itself fails, keep the
        // old watcher for the same reason; it is dead/stale (or
        // stranded on the old target), so the next open/save
        // retries the arm instead of keeping it for good.
        let old = self.file_watch.take();
        let same_file = old
            .as_ref()
            .is_some_and(|w| w.watched_path() == abs.as_path() || w.matches_opened_path(path));
        self.file_watch = match crate::file_watch::FileWatch::watch(&abs) {
            Some(new) => {
                if same_file {
                    if let Some(old) = &old {
                        new.inherit_state_from(old);
                    }
                }
                Some(new)
            }
            None if same_file => old,
            None => None,
        };
    }

    /// The user declined the reload prompt for `path` while it held
    /// `content`: note those bytes so a late duplicate event for
    /// the same change does not prompt again. A newer overwrite
    /// (different bytes) still queues — including one already
    /// queued while the prompt was up, which this does not clear.
    ///
    /// The prompt may be for a symlink retarget: `path` then
    /// canonicalises to the new target while the watcher still
    /// names the old one, so keying the decline on the canonical
    /// target dropped it entirely (late duplicates re-prompted,
    /// and the dirty-Save guard had no acknowledged baseline).
    /// Match the opened spelling instead, and re-arm onto the
    /// current file first so the watch follows the retarget —
    /// edits to the new target prompt again instead of the watch
    /// staying stranded on the old one until the next open/save.
    pub fn note_file_watch_declined(&mut self, path: &std::path::Path, content: &[u8]) {
        let Some(w) = &self.file_watch else {
            return;
        };
        if !w.matches_opened_path(path) {
            return;
        }
        // Re-arm through the current file's spelling (the queued
        // `path` may spell the old canonical target, e.g. a rescan
        // notice, which would keep the stranded watch).
        let target = self
            .file_path
            .clone()
            .filter(|current| {
                self.file_watch
                    .as_ref()
                    .is_some_and(|w| w.matches_opened_path(current))
            })
            .unwrap_or_else(|| path.to_path_buf());
        self.sync_file_watch(&target);
        if let Some(w) = &self.file_watch {
            w.note_known_content(&target, content);
        }
    }

    /// Drain queued external-change events for the shell tick — each
    /// becomes the specified `"Reload?"` prompt.
    pub fn take_file_watch_events(&self) -> Vec<std::path::PathBuf> {
        self.file_watch
            .as_ref()
            .map(|w| w.take_pending())
            .unwrap_or_default()
    }

    /// `ToolStripMenuItem.ShortcutKeys` fallback — `RegisterAllHotkeys`
    /// assigns the configured chords to the Record/Play/Step menu items
    /// unconditionally, so they keep firing while the main window is
    /// focused even when global `RegisterHotKey` failed. Returns the
    /// menu action id on an exact `(vk, modifiers)` match.
    pub fn chord_action(
        &self,
        text: &str,
        control: bool,
        alt: bool,
        shift: bool,
        meta: bool,
    ) -> Option<&'static str> {
        let vk = crate::hotkey::vk_for_text(text);
        // Unmapped keys and modifier-only presses can't be ShortcutKeys
        // — generic (16/17/18) and side-specific (160-165) modifier VKs
        // plus the Win keys are all excluded.
        if vk < 0 || (16..=18).contains(&vk) || (91..=92).contains(&vk) || (160..=165).contains(&vk)
        {
            return None;
        }
        // Slint modifiers -> HotkeyModifiers flags (Alt=1 Ctrl=2 Shift=4 Win=8).
        let mods =
            alt as i32 | ((control as i32) << 1) | ((shift as i32) << 2) | ((meta as i32) << 3);
        let s = &self.settings;
        // Compare effective chords, like registration and the
        // conflict checks: a stored alias spelling (Print 42 for
        // the PrintScreen key a press reports as Snapshot 44)
        // arms globally, so it must also fire here, and stray
        // modifier bits above the four defined flags are not
        // part of the chord.
        let hit = |key: i32, m: HotkeyModifiers, target: i32| {
            key != 0
                && openrecorder_engine::primitives::canonical_hotkey_vk(key)
                    == openrecorder_engine::primitives::canonical_hotkey_vk(target)
                && m.canonical().0 == mods
        };
        let chords = [
            (s.record_key, s.record_key_mod, "actions.record"),
            (s.pause_play_key, s.pause_play_key_mod, "actions.play"),
            (
                s.step_by_step_play_key,
                s.step_by_step_play_key_mod,
                "actions.play.step",
            ),
        ];
        if let Some((_, _, action)) = chords.iter().find(|(key, m, _)| hit(*key, *m, vk)) {
            return Some(action);
        }
        // Numpad spellings: a stored NumPad0-9 / Multiply / Add /
        // Subtract / Decimal / Divide chord (VK 96-111) arms
        // globally, but `event.text` carries no numpad identity —
        // a numpad press delivers the same character as its
        // top-row counterpart, which `vk_for_text` mapped to the
        // top-row VK above, so the exact pass can never hit it
        // and the binding was dead here. Retry against the
        // numpad VK the pressed character also spells. Exact
        // matches already won above, so when both the top-row
        // and numpad chords are bound (distinct chords globally)
        // the press keeps firing the exact one; the alias only
        // fires when no exact chord claims the press. Separator
        // (108) has no character spelling and stays unmatched.
        let numpad_vk = match text {
            "0" => 96,
            "1" => 97,
            "2" => 98,
            "3" => 99,
            "4" => 100,
            "5" => 101,
            "6" => 102,
            "7" => 103,
            "8" => 104,
            "9" => 105,
            "*" => 106, // Multiply
            "+" => 107, // Add
            "-" => 109, // Subtract
            "." => 110, // Decimal
            "/" => 111, // Divide
            _ => return None,
        };
        chords
            .iter()
            .find(|(key, m, _)| hit(*key, *m, numpad_vk))
            .map(|(_, _, action)| *action)
    }

    /// `Settings` property setters write the registry on every
    /// assignment — mirror that for the fields mutated outside the
    /// Settings dialog (off in tests via `persist_settings`).
    /// A failed write is logged, not swallowed: the specified setters throw
    /// on registry failure (w9-exceptions F2), and this implementation's
    /// never-crash policy keeps it non-fatal but visible.
    pub(crate) fn persist_settings_now(&self) {
        if self.persist_settings {
            if let Err(e) = settings_store::save_settings(&self.settings) {
                openrecorder_engine::err_line!("openrecorder: cannot persist settings: {e}");
            }
        }
    }

    /// Recent-files `AddRecent` — swap-to-front quirk via
    /// `settings_store::add_recent_file`, persisted when `AppState::load`
    /// was used. A failed write is logged (w9-exceptions F2), not
    /// swallowed: `RecentFiles.SaveToRegistry` throws.
    fn record_recent(&mut self, path: &Path) {
        // Recent entries are verbatim paths: a non-UTF-8 name
        // (legal on Unix, an unpaired surrogate on Windows)
        // records and reopens exactly, never as its
        // U+FFFD-mangled namesake and never silently skipped.
        if self.persist_recent {
            // One shared canonicalisation budget for add+save: two
            // dead-share entries must not block the UI for a fresh
            // budget per phase.
            if let Err(e) = settings_store::add_and_save_recent_file(&mut self.recent_files, path) {
                openrecorder_engine::err_line!("openrecorder: cannot persist recent files: {e}");
            }
        } else {
            settings_store::add_recent_file(&mut self.recent_files, path);
        }
    }

    /// Open a path picked from the recent list (File menu / Welcome).
    /// Unlike the programmatic `open_file` callers (argv, second-instance
    /// forward, file-watch), a user pick whose file was deleted or moved
    /// must not be a silent dead click: prune the stale entry (persisted)
    /// so it stops occupying one of the five slots, and let the caller
    /// surface `NotFound` as an error. Only a genuinely missing file
    /// prunes — a directory or permission error keeps the entry (the
    /// file may come back, e.g. an unmounted drive). Every spelling
    /// of the missing file prunes with it (`sub/../gone.mcr` next to
    /// `gone.mcr`, a relative entry next to its absolute form): both
    /// can hold slots while the file is missing, and dropping only
    /// the clicked spelling would leave a second dead row behind.
    /// Deliberate divergence from the specified silent
    /// `File.Exists` no-op.
    pub fn open_recent_file(&mut self, path: &Path) -> FileOutcome {
        let outcome = self.open_file(path);
        if matches!(outcome, FileOutcome::NotFound)
            && matches!(
                std::fs::metadata(resolve_path(path)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound
            )
        {
            let resolved = resolve_path(path);
            self.recent_files.retain(|f| {
                !settings_store::same_recent_path(&resolve_path(f), &resolved)
            });
            if self.persist_recent {
                if let Err(e) = settings_store::save_recent_files(&self.recent_files) {
                    openrecorder_engine::err_line!(
                        "openrecorder: cannot persist recent files: {e}"
                    );
                }
            }
        }
        outcome
    }

    /// "Clear recent items" — wipes RecentFile1..5 (the whole list,
    /// including entries another writer added since load: the
    /// whole-list clear, not a merge save of the empty list).
    pub fn clear_recent_files(&mut self) {
        self.recent_files.clear();
        if self.persist_recent {
            if let Err(e) = settings_store::clear_recent_files() {
                openrecorder_engine::err_line!("openrecorder: cannot persist recent files: {e}");
            }
        }
    }

    /// `EditInNotepad` guard + target — the app opens `path` externally.
    pub fn edit_in_notepad(&self) -> MenuOutcome {
        if self.dirty || self.file_path.is_none() {
            // C# the specification — "Cannot open", icon 48.
            return MenuOutcome::Notify(NotifyMsg::boxed(
                "Please save your changes first.",
                "Cannot open",
                NotifyIcon::Warning,
            ));
        }
        match &self.file_path {
            Some(path) => MenuOutcome::OpenExternal(path.clone()),
            None => MenuOutcome::Unhandled,
        }
    }

    // ---------- play specials -----------------------------------------------------

    fn play_all_request(&mut self) -> MenuOutcome {
        if self.collection.is_empty() {
            return MenuOutcome::Handled;
        }
        // Latch `transport_live` synchronously — the shell tick only
        // re-derives it every 50 ms, leaving a sub-tick window where the
        // (still visible) list accepts mutations mid-transport-start.
        // The tick overwrites the flag from live engine state, so a
        // request the shell later drops self-heals within one tick.
        self.transport_live = true;
        MenuOutcome::Play(PlayRequest {
            commands: self.collection.commands().to_vec(),
            start_index: 0,
            is_current: false,
            play_then_record: false,
        })
    }

    /// `OnPlayClick` — play the whole list.
    pub fn play_all(&mut self) -> MenuOutcome {
        // `transport_live` too: the PlayCount prompt's Cancel path calls
        // this directly (dialog_shell), bypassing menu dispatch — C#'s
        // hidden+disabled owner makes Replay unreachable mid-transport.
        if self.pending_dialog_blocks() || self.transport_live {
            return MenuOutcome::Handled;
        }
        self.play_all_request()
    }

    /// `PlaySelection`.
    pub fn play_selection(&mut self) -> MenuOutcome {
        if self.pending_dialog_blocks() || self.transport_live || self.collection.is_empty() {
            return MenuOutcome::Handled;
        }
        let commands = self.collection.select(&self.selection);
        let start_index = self.selection.first().copied().unwrap_or(0);
        self.transport_live = true;
        MenuOutcome::Play(PlayRequest {
            commands,
            start_index,
            is_current: false,
            play_then_record: false,
        })
    }

    /// `PlayFromCursor` — `Skip(start)`, start = first selected or 1.
    pub fn play_from_cursor(&mut self) -> MenuOutcome {
        if self.pending_dialog_blocks() || self.transport_live || self.collection.is_empty() {
            return MenuOutcome::Handled;
        }
        let start = self.selection.first().copied().unwrap_or(1);
        self.transport_live = true;
        MenuOutcome::Play(PlayRequest {
            commands: self.collection.skip(start),
            start_index: start,
            is_current: false,
            play_then_record: false,
        })
    }

    /// `PlayToCursor` — `Take(end + 1)`, end = first selected or last row.
    pub fn play_to_cursor(&mut self) -> MenuOutcome {
        if self.pending_dialog_blocks() || self.transport_live || self.collection.is_empty() {
            return MenuOutcome::Handled;
        }
        let end = self
            .selection
            .first()
            .copied()
            .unwrap_or(self.collection.len() - 1);
        self.transport_live = true;
        MenuOutcome::Play(PlayRequest {
            commands: self.collection.take(end),
            start_index: 0,
            is_current: false,
            play_then_record: false,
        })
    }

    /// `PlayAtCursorStep` / `ReplayCurrent` — plays ONLY the first
    /// selected command (`PlaybackModes.Current`). C# adds nothing to the
    /// playback collection when `SelectedItems` is empty, so an empty
    /// selection plays nothing — routed via `PlayStep` to share the
    /// hotkey path (`play_at_cursor` -> "No cursor position").
    pub fn play_step(&mut self) -> MenuOutcome {
        if self.pending_dialog_blocks() || self.transport_live || self.collection.is_empty() {
            return MenuOutcome::Handled;
        }
        self.transport_live = true;
        MenuOutcome::PlayStep
    }

    /// `PlayNTimes` apply step — the prompt already ran; stores the
    /// previous `NumberOfPlaybacks` for [`AppState::playback_finished`]
    /// to restore (`_tmpXTimesPlayback`).
    pub fn play_x_times(&mut self, times: i32) -> MenuOutcome {
        // Guard BEFORE latching `x_times_restore`/persisting
        // `number_of_playbacks`: the modeless PlayCount prompt can
        // resolve while transport is live, and a dropped Play outcome
        // would leave a stale restore that clobbers a later legit
        // NumberOfPlaybacks at `playback_finished`.
        if self.pending_dialog_blocks() || self.transport_live {
            return MenuOutcome::Handled;
        }
        self.x_times_restore = Some(self.settings.number_of_playbacks);
        self.settings.number_of_playbacks = times;
        self.persist_settings_now();
        self.play_all_request()
    }

    /// `PlayThenRecord` — play all via `PlayMode::PlayAllThenRecord`,
    /// which starts Append recording the moment playback finishes (C#
    /// `AutoCloseAfterPlayback` + `Record(count)` in
    /// `frmPlay_PlaybackFinished`).
    pub fn play_then_record(&mut self) -> MenuOutcome {
        if self.pending_dialog_blocks() || self.transport_live {
            return MenuOutcome::Handled;
        }
        match self.play_all_request() {
            MenuOutcome::Play(mut request) => {
                request.play_then_record = true;
                MenuOutcome::Play(request)
            }
            other => other,
        }
    }

    /// `OnPlaybackBarClosed` — restores the X-times setting and computes
    /// the post-playback selection (`startIdx + lastPlayed - 1`, `+1`
    /// when step-by-step). PlayThenRecord never reaches this: the
    /// recorder's `PlayMode::PlayAllThenRecord` starts recording at
    /// finish and returns before latching a playback result (C#
    /// `frmPlay_PlaybackFinished` early-returns before the selection
    /// restore too).
    pub fn playback_finished(
        &mut self,
        last_played: isize,
        start_index: usize,
        is_current: bool,
    ) -> PlaybackFinished {
        // Transport ended (this is the `OnPlaybackBarClosed` tail —
        // deferred finishes only run on strip Close): release the
        // synchronous `transport_live` latch early instead of waiting
        // for the next 50 ms tick. The tick re-derives the flag from
        // live engine state anyway, so a still-running chained
        // transport (PlayThenRecord never reaches here) is unaffected.
        self.transport_live = false;
        // Playback intervened and the selection restore below moves
        // the anchor to the last-played row — a pre-play search
        // prefix must not extend from there.
        self.reset_type_ahead();
        if let Some(restore) = self.x_times_restore.take() {
            self.settings.number_of_playbacks = restore;
            self.persist_settings_now();
        }
        // C# int math: idx = startIdx + lastPlayed - 1 (+1 for current).
        let idx = start_index as i64 + last_played as i64 - 1 + i64::from(is_current);
        let selected = if idx >= 0 && (idx as usize) < self.collection.len() {
            let idx = idx as usize;
            self.selection = vec![idx];
            self.selection_anchor = Some(idx);
            self.current = Some(idx);
            Some(idx)
        } else {
            None
        };
        PlaybackFinished { selected }
    }

    // ---------- recording merge -----------------------------------------------------

    /// `RecordAt`/`OnRecordClick`/`PlayThenRecord` entry —
    /// `InsertAtCursor` with no selection falls back to `Replace` (C#
    /// `RecordAt` early return). `Replace` over a non-empty list asks the
    /// overwrite confirmation unless `HideRecordingConfirmation`.
    pub fn begin_record(&mut self, mode: RecordMergeMode) -> MenuOutcome {
        // All current callers are already owner-disabled-gated, but a
        // pending overwrite confirm must not even appear mid-transport
        // (C# hides+disables the owner for the whole record/play
        // transport, so RecordAt is unreachable there).
        if self.pending_dialog_blocks() || self.transport_live {
            return MenuOutcome::Handled;
        }
        let mode = if mode == RecordMergeMode::InsertAtCursor && self.selection.is_empty() {
            RecordMergeMode::Replace
        } else {
            mode
        };
        if mode == RecordMergeMode::Replace
            && !self.collection.is_empty()
            && !self.settings.hide_recording_confirmation
        {
            return MenuOutcome::ConfirmRecordOverwrite(mode);
        }
        self.begin_record_confirmed(mode)
    }

    /// `BeginRecording` after the overwrite confirm (or for modes that
    /// never confirm). C# clears the list up-front for `Replace`.
    pub fn begin_record_confirmed(&mut self, mode: RecordMergeMode) -> MenuOutcome {
        // Direct callers (the overwrite-confirm Yes path in
        // dialog_shell) bypass `begin_record`'s guard — re-check
        // `transport_live` here BEFORE the Replace clear, or the
        // document is wiped while playback is live (the recorder's
        // engine-live gate then drops the record start, leaving an
        // empty document).
        if self.transport_live {
            return MenuOutcome::Handled;
        }
        let mode = if mode == RecordMergeMode::InsertAtCursor && self.selection.is_empty() {
            RecordMergeMode::Replace
        } else {
            mode
        };
        // A fresh begin supersedes any earlier snapshot (the shell
        // resolves commit/rollback synchronously after each start,
        // so a leftover here can only be stale).
        self.record_replace_rollback = None;
        if mode == RecordMergeMode::Replace && !self.collection.is_empty() {
            // Snapshot BEFORE the clear: the tap install hasn't run
            // yet, and a refused start must give the macro back
            // (`rollback_failed_record_start`).
            self.record_replace_rollback = Some(RecordReplaceRollback {
                commands: self.collection.commands().to_vec(),
                selection: self.selection.clone(),
                selection_anchor: self.selection_anchor,
                current: self.current,
                dirty: self.dirty,
            });
            self.collection.clear();
            // `Items.Clear()` drops every `ListViewItem`'s
            // `IndentCount` with it.
            indent_note_clear(&self.collection);
            // `Items.Clear()` does NOT set `WasChanged` — the dirty
            // flag flips only inside `BulkAddCommands` at record STOP
            //, so a quit mid-record exits silently
            // exactly like the specified behaviour. A failed record start
            // restores the pre-clear snapshot instead of leaving a
            // clean empty document (see `record_replace_rollback`).
            // `Items.Clear()` wipes ListView selection/focus too —
            // without this a failed record start leaves stale indices
            // that a later `delete_selected` would phantom-delete.
            self.clear_list_view_state();
        }
        // Recording does NOT clear `pending_dialog`: insert/edit
        // dialogs do not suspend the global hotkeys in the specified, so the
        // record hotkey CAN fire while one is open — the merge then
        // runs under the pending dialog and its OK/Cancel still
        // resolves the (possibly absent) `SharedCommand` via
        // `index_of_command`. Dropping the pending state here would
        // orphan the still-open Slint dialog.
        self.pending_record_mode = Some(mode);
        // `RecordAt` anchors InsertAtCursor at the first selected
        // index AT RECORDING START (`_pendingRecordAt`) — capture it
        // now, like `record_play::begin_recording_locked` does, so the
        // finish-time selection can't move the merge point. Selection
        // is sorted, so `first()` is the specified `SelectedIndices[0]` min.
        self.pending_record_at = match mode {
            RecordMergeMode::InsertAtCursor => self.selection.first().copied(),
            _ => None,
        };
        // Latch `transport_live` synchronously — same sub-tick gap as
        // the play paths (the 50 ms shell tick re-derives the flag; a
        // record start the shell drops self-heals within one tick).
        self.transport_live = true;
        MenuOutcome::Record(mode)
    }

    /// The record session actually started — the Replace clear is
    /// final, drop the rollback snapshot.
    pub fn commit_record_start(&mut self) {
        self.record_replace_rollback = None;
    }

    /// The record start was refused (tap install failure, playback
    /// veto, overwrite prompt declined after the up-front clear) —
    /// restore the document `begin_record_confirmed` cleared, like
    /// the hotkey path which never clears before the tap succeeds.
    /// Modes that never cleared (Append/InsertAtCursor) only get
    /// their pending/transport latches released; the shell
    /// re-derives `transport_live` from the recorder right after.
    pub fn rollback_failed_record_start(&mut self) {
        if let Some(snapshot) = self.record_replace_rollback.take() {
            self.collection.clear();
            for cmd in snapshot.commands {
                self.collection.add(cmd);
            }
            // Stored indents were dropped with the clear; the book
            // rebuilds structurally on next access, like a fresh load.
            indent_note_clear(&self.collection);
            self.selection = snapshot.selection;
            self.selection_anchor = snapshot.selection_anchor;
            self.current = snapshot.current;
            self.dirty = snapshot.dirty;
        }
        self.pending_record_mode = None;
        self.pending_record_at = None;
        self.transport_live = false;
    }

    /// `OnStopRecord` — merges the recorded commands per the pending mode
    /// via `recording::merge_recorded`, logs `AddCommands` UNCONDITIONALLY
    /// (even an empty recording truncates the redo tail, like the specified)
    /// and marks dirty.
    pub fn finish_recording(&mut self, recorded: Vec<SharedCommand>) -> MenuOutcome {
        let pending_mode = self.pending_record_mode.take();
        let mode = pending_mode.unwrap_or(RecordMergeMode::Replace);
        // Recording transport ended — release the synchronous
        // `transport_live` latch (see `playback_finished`).
        self.transport_live = false;
        // The merge changes the rows under any live search prefix.
        self.reset_type_ahead();
        let existing: Vec<SharedCommand> = self.collection.commands().to_vec();
        // `RecordAt`/`_pendingRecordAt`: InsertAtCursor anchors at
        // the first selected index captured when recording STARTED —
        // NOT the finish-time selection, which may have changed or
        // been cleared while the recorder ran (the live path gets this
        // right via `record_play`'s `pending_record_at`).
        let sel: Vec<usize> = self.pending_record_at.take().into_iter().collect();
        self.record_replace_rollback = None;
        let recorded_len = recorded.len();
        // `RecordForm.StopRecording` -> `BulkAddCommands(_cmdCollection,
        // RecordAt)`: the finish merge is ALWAYS an
        // insert — Replace already happened as `Items.Clear()` at record
        // START, so at stop every mode appends at `Items.Count` except a
        // selection-anchored InsertAtCursor. A `LoadFile` during the
        // session repopulates the list (ungated in the specified), so the
        // recorded commands must land AFTER the surviving rows — the old
        // clear+add here silently dropped them (audit W9-N1).
        let cursor_insert = mode == RecordMergeMode::InsertAtCursor && !sel.is_empty();
        let merge_mode = if cursor_insert {
            RecordMergeMode::InsertAtCursor
        } else {
            RecordMergeMode::Append
        };
        let outcome = merge_recorded(&existing, recorded.clone(), merge_mode, &sel);
        let payload = Self::serialize_commands(&recorded);
        let recorded_rows = recorded.clone();

        // Apply the merge. Only a selection-anchored InsertAtCursor
        // inserts mid-list; every other mode appends at the end —
        // `BulkAddCommands(.., -1|Items.Count)` fresh `ListViewItem`s then
        // `RedrawListViewIndent(insert index)`; existing rows keep their
        // stored indents before the insert index.
        if cursor_insert {
            // `RecordForm` -> `BulkAddCommands(_cmdCollection, RecordAt)`:
            // fresh `ListViewItem`s at the merge point, then
            // `RedrawListViewIndent(RecordAt)` — existing rows keep their
            // stored indents before the insert index.
            let book_at = outcome.undo_index.min(self.collection.len());
            indent_note_insert(&self.collection, book_at, &recorded);
            let at = outcome.undo_index.min(self.collection.len());
            self.collection.insert_range_at(at, recorded);
            indent_redraw_from(&self.collection, book_at);
        } else {
            // Append / PlayThenRecord — `Record(Items.Count)`; Replace —
            // `RecordAt == -1` resolves to `Items.Count`. The recorded
            // rows append after whatever the collection holds NOW (a
            // mid-record `LoadFile`'s rows included); with no mid-record
            // load it is empty, identical to the old clear+add.
            let book_at = self.collection.len();
            indent_note_insert(&self.collection, book_at, &recorded);
            for cmd in recorded {
                self.collection.add(cmd);
            }
            indent_redraw_from(&self.collection, book_at);
        }
        // A Replace session cleared the document at record start,
        // so history logged against the pre-replace rows no longer
        // describes this document: undoing past the recorded rows
        // would walk phantom entries, and redoing them would
        // re-insert the replaced macro next to the new recording.
        // Start a fresh history, like New/Open. (No pending mode
        // means no session cleared anything — keep history.)
        if pending_mode == Some(RecordMergeMode::Replace) {
            self.undo.reset();
        }
        self.undo.log(
            UndoActionKind::AddCommands,
            outcome.undo_index,
            payload,
            &recorded_rows,
        );
        self.note_pending_safe_dirty();
        // `pending_dialog` intentionally survives the merge — see
        // `begin_record_confirmed`: the record hotkey can fire while an
        // edit/insert dialog is open and the dialog's OK/Cancel must
        // still run (`finish_insert`/`cancel_dialog` resolve the
        // possibly-absent command via `index_of_command`).
        // Selection bookkeeping keeps the specified `Items.Clear()`-at-start
        // semantics: Replace (and the collapsed InsertAtCursor) wipes
        // selection; a real cursor insert shifts indices at/past the
        // point; Append/PlayThenRecord leave them untouched.
        let sel_mode = if mode == RecordMergeMode::Replace
            || (mode == RecordMergeMode::InsertAtCursor && sel.is_empty())
        {
            RecordMergeMode::Replace
        } else {
            mode
        };
        self.apply_record_selection(sel_mode, outcome.undo_index, recorded_len);
        MenuOutcome::Handled
    }

    /// Selection bookkeeping after a recorded merge — C#
    /// `BulkAddCommands` keeps the existing `ListViewItem` objects, so
    /// only `Replace` wipes selection; `InsertAtCursor` shifts indices
    /// at/past the insert point; `Append`/`PlayThenRecord` leave them
    /// untouched.
    fn apply_record_selection(
        &mut self,
        mode: RecordMergeMode,
        insert_at: usize,
        recorded_len: usize,
    ) {
        match mode {
            RecordMergeMode::Replace => self.clear_list_view_state(),
            RecordMergeMode::InsertAtCursor => {
                // merge_recorded already collapsed empty-selection to
                // Replace; the caller passes the effective mode.
                self.remap_after_insert(insert_at, recorded_len);
            }
            RecordMergeMode::Append | RecordMergeMode::PlayThenRecord => {}
        }
    }

    /// The recorded rows inside an adopted merge, for the undo
    /// entry's identity/snapshot. Normally they are exactly
    /// `merged[undo_index..undo_index + recorded_count]`, but
    /// `undo_index` was resolved against the document as it was
    /// when the recording finished merging, and that document
    /// can change before the adopt runs (a load landing
    /// mid-recording, a second session finishing first): the
    /// slice can then fall outside `merged` or cover surviving
    /// rows instead of the recorded ones. Logging an empty or
    /// wrong snapshot left redo to re-parse the joined payload,
    /// which invents rows from a raw operand spanning payload
    /// lines and loses dormant fields. Recover the exact rows
    /// instead: a contiguous run of `recorded_count` rows whose
    /// serialization is exactly the recorded payload, closest
    /// to the logged index. A valid slice is kept when no exact
    /// run exists (the rows may have been mutated in place
    /// since the payload was taken, so identity beats text);
    /// no valid slice and no exact run means the recorded rows
    /// are no longer in the merged document, and the entry
    /// logs no rows rather than guessing.
    fn recorded_rows_in_merged(
        merged: &[SharedCommand],
        undo_index: usize,
        recorded_count: usize,
        undo_payload: &str,
    ) -> Vec<SharedCommand> {
        if recorded_count == 0 {
            return Vec::new();
        }
        let slice = undo_index
            .checked_add(recorded_count)
            .and_then(|end| merged.get(undo_index..end));
        if let Some(slice) = slice {
            if undo_payload.is_empty() || Self::serialize_commands(slice) == undo_payload {
                return slice.to_vec();
            }
        }
        if !undo_payload.is_empty() && recorded_count <= merged.len() {
            // Row-boundary offsets into the serialized merged
            // document, so a payload occurrence only counts when
            // it starts and ends on row boundaries spanning
            // exactly `recorded_count` rows — a raw operand
            // containing a newline cannot fake a shorter run.
            let mut offsets = Vec::with_capacity(merged.len() + 1);
            let mut merged_text = String::new();
            for cmd in merged {
                offsets.push(merged_text.len());
                merged_text.push_str(&cmd.lock().unwrap_or_else(|e| e.into_inner()).to_line());
                merged_text.push('\n');
            }
            offsets.push(merged_text.len());
            let mut best: Option<usize> = None;
            for (pos, _) in merged_text.match_indices(undo_payload) {
                let Ok(start) = offsets.binary_search(&pos) else {
                    continue;
                };
                if start + recorded_count > merged.len()
                    || offsets[start + recorded_count] != pos + undo_payload.len()
                {
                    continue;
                }
                let closer = best.is_none_or(|current| {
                    start.abs_diff(undo_index) < current.abs_diff(undo_index)
                });
                if closer {
                    best = Some(start);
                }
            }
            if let Some(start) = best {
                return merged[start..start + recorded_count].to_vec();
            }
        }
        slice.map(<[SharedCommand]>::to_vec).unwrap_or_default()
    }

    /// Recording-finished edge — the [`RecorderApp`] already merged the
    /// recorded commands into its own collection (the specified `BulkAddCommands`
    /// ran inside `RecordForm`); adopt the result verbatim: replace the
    /// document collection, mark dirty unconditionally (`WasChanged =
    /// true` even for an empty recording) and log `AddCommands` with the
    /// recorded-only payload.
    pub fn adopt_recording(
        &mut self,
        merged: Vec<SharedCommand>,
        undo_index: usize,
        undo_payload: String,
        mode: RecordMergeMode,
        recorded_count: usize,
    ) {
        // Recording transport ended — release the synchronous
        // `transport_live` latch (see `playback_finished`).
        self.transport_live = false;
        // The merge changes the rows under any live search prefix.
        self.reset_type_ahead();
        // `pending_dialog` intentionally survives — see
        // `begin_record_confirmed`.
        self.pending_record_mode = None;
        self.pending_record_at = None;
        self.record_replace_rollback = None;
        // `BulkAddCommands` keeps existing `ListViewItem`s — only
        // Replace wipes selection; InsertAtCursor shifts indices at or
        // past the insert point; Append leaves them untouched.
        // `recorded_count` comes from `RecordMergeInfo` — the merged
        // collection alone can't recover it for Replace mode.
        let sel_mode = if mode == RecordMergeMode::InsertAtCursor && self.selection.is_empty() {
            RecordMergeMode::Replace
        } else {
            mode
        };
        // `RecordForm` -> `BulkAddCommands(_cmdCollection, RecordAt)`:
        // the recorded commands arrive as FRESH `ListViewItem`s
        // (`IndentCount` 0) at `RecordAt`, then `RedrawListViewIndent`
        // recomputes from there — surviving rows keep their stored
        // (possibly stale) indents before it. `merged` is
        // `existing[0..at] ++ recorded ++ existing[at..]`, so the book
        // gets `recorded_count` zeroed slots at `undo_index` (the
        // resolved C# index) before the collection swap.
        let mut adopt_redraw: Option<usize> = None;
        if sel_mode == RecordMergeMode::Replace {
            // `Items.Clear()` already ran in `Record` — every
            // `ListViewItem` is fresh; rebuild structurally on demand.
            indent_note_clear(&self.collection);
        } else {
            let at = undo_index.min(self.collection.len());
            let added = merged.get(at..at + recorded_count).unwrap_or(&[]);
            indent_note_insert(&self.collection, at, added);
            adopt_redraw = Some(at);
        }
        let recorded_rows =
            Self::recorded_rows_in_merged(&merged, undo_index, recorded_count, &undo_payload);
        self.collection.clear();
        for cmd in merged {
            self.collection.add(cmd);
        }
        // `RedrawListViewIndent(RecordAt)` runs against the POST-merge
        // list (the book was pre-shaped above; validation needs the new
        // membership to line up).
        if let Some(at) = adopt_redraw {
            indent_redraw_from(&self.collection, at);
        }
        // A Replace adopt swaps the whole document, so history
        // logged against the pre-replace rows no longer describes
        // it: undoing past the recorded rows would walk phantom
        // entries, and redoing them would re-insert the replaced
        // macro next to the new recording. Start a fresh history,
        // like New/Open. InsertAtCursor keeps history even when
        // the selection collapsed — its merged rows still contain
        // the document the history describes.
        if mode == RecordMergeMode::Replace {
            self.undo.reset();
        }
        self.undo.log(
            UndoActionKind::AddCommands,
            undo_index,
            undo_payload,
            &recorded_rows,
        );
        self.note_pending_safe_dirty();
        self.apply_record_selection(sel_mode, undo_index, recorded_count);
        // `BulkAddCommands` -> `EnsureVisible(index)` when the insert
        // point isn't the last row; `undo_index` is the
        // resolved `index` for every record mode.
        if undo_index < self.collection.len().saturating_sub(1) {
            self.pending_ensure_visible = Some(undo_index);
        }
    }

    // ---------- menu / toolbar dispatch ----------------------------------------------

    /// Open a Recent pick and map the outcome for the menu
    /// dispatch: a missing file (deleted/moved since recorded)
    /// is reported — and its stale entry pruned by
    /// `open_recent_file` — instead of a silent dead click.
    fn open_recent_outcome(&mut self, path: &Path) -> MenuOutcome {
        match self.open_recent_file(path) {
            FileOutcome::Loaded { .. } => MenuOutcome::Handled,
            // `LoadFile` lets read/parse exceptions escape as an
            // unhandled crash; this implementation surfaces the
            // same error dialog the file-open path uses.
            FileOutcome::ReadError(e) | FileOutcome::ParseError(e) => {
                MenuOutcome::FileOpenFailed {
                    path: path.to_string_lossy().into_owned(),
                    error: e,
                }
            }
            FileOutcome::NotFound => MenuOutcome::FileOpenFailed {
                path: path.to_string_lossy().into_owned(),
                error: "File not found. It may have been moved or deleted.".to_string(),
            },
        }
    }

    /// `menu-action` / `toolbar-action` / `toolbar-menu-action` entry —
    /// every id emitted by `main_window.slint`. Destructive ops are gated
    /// by [`MenuOutcome::ConfirmDiscard`]; re-dispatch with
    /// [`AppState::menu_action_confirmed`] after the user confirms.
    pub fn menu_action(&mut self, action: &str) -> MenuOutcome {
        // `ShowDialog` disables the owner window — while an
        // edit/insert dialog is pending NO main-window action may run
        // (the Slint dialogs are modeless, so guard here; this must
        // precede the dirty gate so no "Changes are not saved!" prompt
        // can preempt the block). Global hotkeys are unaffected — they
        // live in record_play.rs, not this dispatch.
        if self.pending_dialog_blocks() {
            return MenuOutcome::Unhandled;
        }
        // Same ordering for transport: `dispatch` refuses every action
        // while record/play is live (owner hidden+disabled), so the
        // dirty gate must not prompt first — a "Changes are not saved!"
        // box mid-transport whose Yes then dispatches into the
        // transport refusal reads as a discard that never happened.
        // `tools.schedule` keeps its dispatch exemption (programmatic
        // `/sched` launch); it is not a discard-gated id anyway.
        if self.transport_live && action != "tools.schedule" {
            return MenuOutcome::Unhandled;
        }
        if self.dirty && requires_discard_confirm(action) && !self.recent_pick_cannot_load(action) {
            return MenuOutcome::ConfirmDiscard(action.to_string());
        }
        self.dispatch(action)
    }

    /// Post-confirm dispatch — same as [`AppState::menu_action`] minus the
    /// dirty gate.
    pub fn menu_action_confirmed(&mut self, action: &str) -> MenuOutcome {
        self.dispatch(action)
    }

    /// Whether a recent-file pick provably cannot replace the
    /// document, so the dirty gate must not prompt before it: the
    /// row no longer resolves, or the target fails any step
    /// `load_file` runs before replacing the document — the
    /// existence probe (deleted/moved, a directory, or otherwise
    /// unstat-able), the capped read (unreadable, a FIFO/device,
    /// past the size cap), or the parse. Such a pick only
    /// surfaces the load error (and prunes a genuinely missing
    /// entry); prompting "Changes are not saved!" first would read
    /// as a discard on Yes and suppress the error entirely on No.
    /// The probe is side-effect free (the read/parse helpers are
    /// capped and reject special files, exactly as in the loader)
    /// and runs only for a dirty recent pick, which then reads
    /// once more on dispatch/confirm. Non-recent actions return
    /// `false` (gate as usual).
    fn recent_pick_cannot_load(&self, action: &str) -> bool {
        let path = if let Some(index) = action.strip_prefix("file.open-recent-index:") {
            match index
                .parse::<usize>()
                .ok()
                .and_then(|i| self.recent_files.get(i).cloned())
            {
                Some(path) => path,
                None => return true,
            }
        } else if let Some(path) = action.strip_prefix("file.open-recent:") {
            PathBuf::from(path)
        } else {
            return false;
        };
        self.picked_file_cannot_load(&path)
    }

    /// Whether `path` provably cannot replace the document, by
    /// mirroring every step `load_file` runs before replacing it —
    /// the existence probe (deleted/moved, a directory, or
    /// otherwise unstat-able), the capped read (unreadable, a
    /// FIFO/device, past the size cap), and the parse. Shared by
    /// the recent-pick dirty gate and the shell's File > Open /
    /// Welcome recent picks, which prompt about discarding unsaved
    /// changes only once a loadable file is actually in hand: an
    /// unloadable pick surfaces its load error instead, and a
    /// cancelled picker prompts about nothing. Side-effect free;
    /// the loader re-reads on dispatch.
    pub fn picked_file_cannot_load(&self, path: &Path) -> bool {
        let resolved = resolve_path(path);
        match std::fs::metadata(&resolved) {
            Ok(md) if md.is_dir() => return true,
            Ok(_) => {}
            Err(_) => return true,
        }
        match mcr::read_text_csharp_path(&resolved) {
            Ok(text) => mcr::parse_commands(&text).is_err(),
            Err(_) => true,
        }
    }

    /// `toolbar-action` — "record"/"play"/"settings" buttons.
    pub fn toolbar_action(&mut self, action: &str) -> MenuOutcome {
        // Same owner-disabled guards as `menu_action`/`dispatch` (C#
        // `ShowDialog` + hidden owner during record/play transport).
        // Without `transport_live` here, "record" reached
        // `begin_record_confirmed` which clears the document BEFORE the
        // recorder's engine-live gate drops the start — wiping the list
        // mid-playback.
        if self.pending_dialog_blocks() || self.transport_live {
            return MenuOutcome::Unhandled;
        }
        match action {
            "record" => self.begin_record(RecordMergeMode::Replace),
            "play" => self.play_all(),
            "settings" => MenuOutcome::ShowMiscDialog(MiscDialog::Settings),
            _ => MenuOutcome::Unhandled,
        }
    }

    /// `toolbar-menu-action` — caret dropdown ids (`record.*`/`play.*`),
    /// sharing the Actions-menu handlers.
    pub fn toolbar_menu_action(&mut self, action: &str) -> MenuOutcome {
        // Same owner-disabled guards as `menu_action`/`dispatch` (C#
        // `ShowDialog` + hidden owner during record/play transport) —
        // the caret menu is part of the hidden owner, so every id is
        // unreachable mid-transport.
        if self.pending_dialog_blocks() || self.transport_live {
            return MenuOutcome::Unhandled;
        }
        match action {
            "record.at-cursor" => self.begin_record_at_cursor(),
            "record.append" => self.begin_record(RecordMergeMode::Append),
            "record.play-then-record" => self.play_then_record(),
            "play.x-times" => MenuOutcome::PromptInteger(IntegerPrompt::PlayCount),
            "play.selection" => self.play_selection(),
            "play.from-cursor" => self.play_from_cursor(),
            "play.to-cursor" => self.play_to_cursor(),
            "play.step" => self.play_step(),
            "play.play-then-record" => self.play_then_record(),
            _ => MenuOutcome::Unhandled,
        }
    }

    /// `RecordAt(InsertAtCursor)` — falls back to `Replace` when nothing
    /// is selected.
    fn begin_record_at_cursor(&mut self) -> MenuOutcome {
        if self.selection.is_empty() {
            return self.begin_record(RecordMergeMode::Replace);
        }
        self.begin_record(RecordMergeMode::InsertAtCursor)
    }

    fn dispatch(&mut self, action: &str) -> MenuOutcome {
        // Central modality guard — `menu_action_confirmed` (post
        // ConfirmDiscard) and the context-menu `edit.*` ids funnel here
        // without passing `menu_action`'s own check. `ShowDialog`
        // disables the owner, so every menu/context-menu action is a
        // no-op while an edit/insert dialog is pending.
        if self.pending_dialog_blocks() {
            return MenuOutcome::Unhandled;
        }
        // `tools.schedule` is exempt: `MainForm_Shown` invokes
        // `shedulerToolStripMenuItem_Click` PROGRAMMATICALLY, which the
        // owner-disabled state can't gate — `/sched` must still open
        // (or show the WasChanged error) while autoplay transport runs.
        // No real menu path can reach it during transport anyway (the
        // window is hidden), so the exemption can't be abused.
        if self.transport_live && action != "tools.schedule" {
            // `Replay()`/`Record()` Hide()+disable the owner for the
            // WHOLE transport, so no menu/context-menu action is
            // reachable — not just undo/redo. The Slint window hides a
            // tick later (`main_window_visible` consumed on the shell
            // tick), leaving a sub-tick window where the list is still
            // clickable; block every action here, and the non-dispatch
            // mutators (`delete_selected`, `reorder_drag`,
            // `insert_command`, `paste`, `move_selected`) guard
            // themselves.
            return MenuOutcome::Unhandled;
        }
        // `file.open-recent-index:<n>` carries the row index in
        // the id: the entry itself is a verbatim path that may
        // not be representable in an action string at all
        // (non-UTF-8), so the pick resolves against the list
        // the menu was built from. The legacy
        // `file.open-recent:<path>` form still opens its path.
        if let Some(index) = action.strip_prefix("file.open-recent-index:") {
            let Some(path) = index
                .parse::<usize>()
                .ok()
                .and_then(|i| self.recent_files.get(i).cloned())
            else {
                return MenuOutcome::Unhandled;
            };
            return self.open_recent_outcome(&path);
        }
        if let Some(path) = action.strip_prefix("file.open-recent:") {
            let path = PathBuf::from(path);
            return self.open_recent_outcome(&path);
        }
        match action {
            // ---------------- File ----------------
            "file.new" => {
                self.new_macro();
                MenuOutcome::Handled
            }
            "file.open" => MenuOutcome::PickOpenFile,
            "file.clear-recent" => {
                self.clear_recent_files();
                MenuOutcome::Handled
            }
            "file.save" => self.save(),
            "file.save-as" => self.save_as(),
            "file.compile-exe" => MenuOutcome::CompileExe,
            "file.exit" => MenuOutcome::Exit,

            // ---------------- Edit ----------------
            "edit.undo" => {
                self.undo();
                MenuOutcome::Handled
            }
            "edit.redo" => {
                self.redo();
                MenuOutcome::Handled
            }
            "edit.edit-selected" => self.edit_selected(),
            // A copy/cut whose clipboard write never landed (another
            // process holds the clipboard, or overwrote it during
            // the read-back) must say so, like a paste abort:
            // silently returning `Handled` left the user pasting
            // the previous clipboard contents elsewhere believing
            // the rows were copied, and a failed cut (rows kept,
            // by design) looked like a dead command. No selection
            // stays a silent no-op.
            "edit.cut" => {
                if self.selection.is_empty() || self.cut() {
                    MenuOutcome::Handled
                } else {
                    MenuOutcome::Notify(NotifyMsg::boxed(
                        "The selected commands were not cut: the clipboard \
                         could not be updated (another application may be \
                         holding it). The previous clipboard contents were \
                         left unchanged.",
                        "Cut",
                        NotifyIcon::Warning,
                    ))
                }
            }
            "edit.copy" => {
                if self.selection.is_empty() || self.copy() {
                    MenuOutcome::Handled
                } else {
                    MenuOutcome::Notify(NotifyMsg::boxed(
                        "The selected commands were not copied: the clipboard \
                         could not be updated (another application may be \
                         holding it). The previous clipboard contents were \
                         left unchanged.",
                        "Copy",
                        NotifyIcon::Warning,
                    ))
                }
            }
            "edit.paste" => self.paste(),
            "edit.move-up" => self.move_selected(-1),
            "edit.move-down" => self.move_selected(1),
            "edit.find" => MenuOutcome::PromptFind,
            "edit.select-all" => {
                self.select_all();
                MenuOutcome::Handled
            }
            "edit.select-none" => {
                self.select_none();
                MenuOutcome::Handled
            }
            "edit.select-delays" => {
                self.select_delays();
                MenuOutcome::Handled
            }
            "edit.select-mouse-moves" => {
                self.select_mouse_moves();
                MenuOutcome::Handled
            }
            "edit.invert-selection" => {
                self.invert_selection();
                MenuOutcome::Handled
            }
            "edit.delete-selected" => {
                self.delete_selected(false);
                MenuOutcome::Handled
            }
            "edit.bulk-delays" => {
                if self.selection.is_empty() {
                    MenuOutcome::Handled
                } else {
                    MenuOutcome::ShowBulkTimeouts
                }
            }
            // `BulkEditCoordsViaPrompt` opens the PromptForm
            // unconditionally and only checks `SelectedIndices().Count
            // == 0` AFTER the dialog closes —
            // the menu items stay enabled whenever the doc is non-empty,
            // so an empty selection still shows the prompt and discards
            // on OK. `bulk_shift_coords` no-ops on empty selection like
            // the specified post-dialog check.
            "edit.bulk-x" => {
                MenuOutcome::PromptInteger(IntegerPrompt::BulkCoordDelta { is_x: true })
            }
            "edit.bulk-y" => {
                MenuOutcome::PromptInteger(IntegerPrompt::BulkCoordDelta { is_x: false })
            }
            "edit.calc-duration" => MenuOutcome::Notify(NotifyMsg::plain(self.calc_duration())),
            "edit.in-notepad" => self.edit_in_notepad(),

            // ---------------- View ----------------
            "view.toggle-standard-toolbar" => {
                self.standard_toolbar_visible = !self.standard_toolbar_visible;
                // C# writes Settings.StandartToolbar immediately.
                self.settings.standart_toolbar = self.standard_toolbar_visible;
                self.persist_settings_now();
                MenuOutcome::Handled
            }
            "view.toggle-insert-toolbar" => {
                self.insert_toolbar_visible = !self.insert_toolbar_visible;
                self.settings.insert_toolbar = self.insert_toolbar_visible;
                self.persist_settings_now();
                MenuOutcome::Handled
            }

            // ---------------- Actions ----------------
            "actions.record" => self.begin_record(RecordMergeMode::Replace),
            "actions.play" => self.play_all(),
            "actions.record.at-cursor" => self.begin_record_at_cursor(),
            "actions.record.append" => self.begin_record(RecordMergeMode::Append),
            "actions.record.play-then-record" => self.play_then_record(),
            "actions.play.x-times" => MenuOutcome::PromptInteger(IntegerPrompt::PlayCount),
            "actions.play.selection" => self.play_selection(),
            "actions.play.from-cursor" => self.play_from_cursor(),
            "actions.play.to-cursor" => self.play_to_cursor(),
            "actions.play.step" => self.play_step(),
            "actions.play.play-then-record" => self.play_then_record(),

            // ---------------- Tools ----------------
            "tools.settings" => MenuOutcome::ShowMiscDialog(MiscDialog::Settings),
            "tools.schedule" => {
                // C# ShowScheduler: dirty OR Untitled -> error, no dialog.
                if self.dirty || self.file_path.is_none() {
                    // C# the specification — "Cannot schedule", icon 48.
                    MenuOutcome::Notify(NotifyMsg::boxed(
                        "Please save your changes first.",
                        "Cannot schedule",
                        NotifyIcon::Warning,
                    ))
                } else {
                    MenuOutcome::ShowMiscDialog(MiscDialog::Schedule)
                }
            }
            "tools.bind-hotkeys" => {
                if self.dirty {
                    // C# the specification — "Error", icon 64 (no period).
                    MenuOutcome::Notify(NotifyMsg::boxed(
                        "Please save your changes first",
                        "Error",
                        NotifyIcon::Information,
                    ))
                } else {
                    MenuOutcome::LaunchHotkeyLauncher
                }
            }
            "tools.restart-admin" => {
                // Deliberate divergence from the specified
                // `Environment.Exit(0)` relaunch (no FormClosing, no
                // dirty prompt): with unsaved changes the elevated
                // instance reopens the on-disk file and this instance
                // exits, silently discarding the edits. Refuse like
                // the neighbouring bind-hotkeys/schedule guards so
                // the user saves first and the relaunch carries the
                // current document.
                if self.dirty {
                    MenuOutcome::Notify(NotifyMsg::boxed(
                        "Please save your changes first",
                        "Error",
                        NotifyIcon::Information,
                    ))
                } else {
                    MenuOutcome::RestartAsAdmin
                }
            }

            // ---------------- Help ----------------
            "help.contents" => MenuOutcome::OpenUrl(
                "https://github.com/quangdang46/open-macro-recorder#readme".to_string(),
            ),
            "help.online-support" => {
                MenuOutcome::OpenUrl("https://github.com/quangdang46/open-macro-recorder/issues".to_string())
            }
            "help.register" => MenuOutcome::ShowMiscDialog(MiscDialog::Register),
            "help.about" => MenuOutcome::ShowMiscDialog(MiscDialog::About),
            "help.check-updates" => {
                // C# CheckUpdates sets Settings.CheckForUpdates = true.
                self.settings.check_for_updates = true;
                self.persist_settings_now();
                MenuOutcome::ShowMiscDialog(MiscDialog::CheckUpdates)
            }

            _ => MenuOutcome::Unhandled,
        }
    }
}

/// `main_window.slint` in-properties bundle (`UpdateNeedsCommands` +
/// title inputs + recent files).
#[derive(Clone, Debug)]
pub struct MenuState {
    pub undo_enabled: bool,
    pub redo_enabled: bool,
    /// `_needsCommands` — empty list disables PLAY and the specials.
    pub has_commands: bool,
    pub standard_toolbar_visible: bool,
    pub insert_toolbar_visible: bool,
    pub is_admin: bool,
    pub is_licensed: bool,
    pub recent_files: Vec<PathBuf>,
    /// `file-path` property — "" renders as "Untitled" in the title.
    /// Display form of the open path: one bounded escaped line
    /// (see `dialog_text::bounded_title_path_line`), never the
    /// verbatim stored path.
    pub file_path: String,
    /// Specified title was explicitly rewritten (`"OpenMacroRecorder - …"`);
    /// `false` keeps the designer text `"Macro Recorder"`.
    pub title_set: bool,
    /// License suffix still on the title — true until the first post-
    /// startup `NewFile`/`LoadFile`/`SaveAs` rewrite (C# appends it once
    /// in Load, after the argv file load).
    pub title_license_suffix: bool,
    /// `_titleSuffix` text (`" (licensed to {user})"` / `" (UNLICENSED)"`).
    pub title_suffix: String,
    /// Actions menu shortcut labels — C# binds them to the configured
    /// Hotkey objects (`_hkRecord`/`_hkPlay`/`_hkStepByStepPlay`).
    pub hk_record: String,
    pub hk_play: String,
    pub hk_step: String,
}

/// Menu ids that pass through the `ConfirmDiscard` dirty gate before
/// dispatch — `NewMacro` and recent-file clicks. `file.open` is NOT
/// gated here: the picker must come first (cancelling it, or picking
/// a file that cannot load, must not prompt about discarding), so
/// the shell prompts after a loadable pick instead.
fn requires_discard_confirm(action: &str) -> bool {
    action == "file.new"
        || action.starts_with("file.open-recent-index:")
        || action.starts_with("file.open-recent:")
}

/// Absolutize a save path for `_strCurrentFile` storage — lexical
/// only (no symlink resolution, so the title keeps the spelling the
/// user picked). Falls back to the raw path when absolutizing
/// fails. Byte-exact: a non-UTF-8 path (or cwd) keeps its name
/// instead of a lossy spelling pointing at a different file.
fn absolutize_path(path: &Path) -> PathBuf {
    match std::path::absolute(path) {
        Ok(abs) => abs,
        Err(_) => path.to_path_buf(),
    }
}

/// `LoadFile` path handling: colon-less paths resolve against
/// `Environment.CurrentDirectory` via `Path.Combine`.
fn resolve_path(path: &Path) -> PathBuf {
    // `LoadFile`: `filename.IndexOf(":") == -1` is the ONLY combine
    // trigger; `Path.Combine` still returns a rooted second argument
    // unchanged, which `Path::join` mirrors (absolute `path` wins).
    // The colon check is byte-wise so a non-UTF-8 name classifies
    // without lossy conversion.
    if !path.as_os_str().as_encoded_bytes().contains(&b':') {
        // `Path.Combine(CurrentDirectory, path)` absolutizes; go
        // through `absolutize_path` instead of a raw `cwd.join` so
        // `./a.mcr` / `sub//a.mcr` store the same clean spelling
        // the picker produces instead of `<cwd>/./a.mcr` — the
        // unclean form landed in `_strCurrentFile`/Recent as a
        // duplicate entry for the same file. (`..` segments are
        // kept: collapsing them lexically is wrong across
        // symlinks.)
        return absolutize_path(path);
    }
    // The colon branch assumes a drive-qualified spelling and uses it
    // verbatim. That assumption breaks wherever a colon-bearing path
    // is still relative — a Unix file name containing `:` (`sub/a:b.mcr`
    // is legal there), a Windows drive-relative `C:rel.mcr`, or a
    // root-relative `\\rel.mcr`. Storing that spelling as
    // `_strCurrentFile`/Recent leaves title, scheduler and
    // edit-in-notepad carrying a cwd-relative path (the Save As
    // relative-storage bug class), so absolutize anything that is
    // not already absolute. Absolute spellings keep their exact form.
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        absolutize_path(path)
    }
}

// ---------------------------------------------------------------------------
// tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn state_with_commands(lines: &[&str]) -> AppState {
        let mut state = AppState::new();
        for line in lines {
            let cmds = mcr::parse_multiline(line).unwrap();
            for cmd in cmds {
                state.collection_mut().add(cmd);
            }
        }
        state.touch();
        state
    }

    fn names(state: &AppState) -> Vec<String> {
        state
            .collection()
            .commands()
            .iter()
            .map(|c| c.lock().unwrap().command_name().to_string())
            .collect()
    }

    // ---------- dispatch coverage ----------

    #[test]
    fn sched_launch_defers_while_startup_gate_or_welcome_open() {
        let mut state = AppState::new();
        // Nothing up: the `/sched` launch may fire.
        assert!(!state.sched_launch_deferred(false));
        // Welcome up: defer (the pre-existing wait).
        assert!(state.sched_launch_deferred(true));
        // Startup Trial gate up (a counted modal sheet): defer too —
        // firing now would hit `pending_dialog_blocks` in
        // `menu_action`, return Unhandled, and the one-shot timer
        // would disarm, so an unlicensed `/sched` launch that takes
        // longer than one timer tick to Evaluate lost the scheduler
        // dialog entirely.
        state.modal_dialog_opened();
        assert!(state.sched_launch_deferred(false));
        assert!(matches!(
            state.menu_action("tools.schedule"),
            MenuOutcome::Unhandled
        ));
        state.modal_dialog_closed();
        assert!(!state.sched_launch_deferred(false));
    }

    #[test]
    fn modal_dialog_blocks_dispatch_until_last_close() {
        let mut state = AppState::new();
        assert!(!state.pending_dialog_blocks());
        // `ShowDialog(owner)` disables the owner — a MiscDialog that
        // never sets `pending_dialog` must still refuse dispatch, and
        // NESTED modals only unblock when the LAST one closes.
        state.modal_dialog_opened();
        state.modal_dialog_opened();
        assert!(state.pending_dialog_blocks());
        assert!(matches!(
            state.menu_action("file.new"),
            MenuOutcome::Unhandled
        ));
        assert!(matches!(
            state.toolbar_action("play"),
            MenuOutcome::Unhandled
        ));
        state.modal_dialog_closed();
        assert!(state.pending_dialog_blocks());
        state.modal_dialog_closed();
        assert!(!state.pending_dialog_blocks());
        // Saturating close — a stray extra close can't underflow.
        state.modal_dialog_closed();
        assert!(!state.pending_dialog_blocks());
    }

    #[test]
    fn list_input_frozen_while_modal_dialog_open() {
        let mut state = state_with_commands(&[
            "DELAY : 1",
            "DELAY : 2",
            "DELAY : 3",
            "DELAY : 4",
            "DELAY : 5",
        ]);
        // Focus row 1 so every input path has visible state to move.
        state.navigate_key(1, 0, 3.0, 0);
        state.navigate_key(1, 0, 3.0, 0);
        assert_eq!(state.current_index(), Some(1));
        assert_eq!(state.selection(), &[1]);

        // Misc dialog (modal count, no `pending_dialog`): clicks, focus
        // moves, arrows, Space and type-ahead must all leave the
        // selection/focus untouched — `ShowDialog` disables the owner
        // (DOC-7/UI-1).
        state.modal_dialog_opened();
        assert!(state.pending_dialog_blocks());
        state.on_selection_changed(3, false, false);
        assert_eq!(state.selection(), &[1]);
        assert_eq!(state.current_index(), Some(1));
        state.on_focus_changed(4);
        assert_eq!(state.current_index(), Some(1));
        state.navigate_key(1, 0, 3.0, 0);
        assert_eq!(state.current_index(), Some(1));
        assert_eq!(state.selection(), &[1]);
        state.space_key(0);
        assert_eq!(state.selection(), &[1]);
        assert!(!state.type_ahead("DELAY"));
        assert_eq!(state.current_index(), Some(1));
        // The empty-area sentinel must not clear the selection either.
        state.on_selection_changed(usize::MAX, false, false);
        assert_eq!(state.selection(), &[1]);
        state.modal_dialog_closed();
        assert!(!state.pending_dialog_blocks());
        // Unblocked again: arrows move as before.
        state.navigate_key(1, 0, 3.0, 0);
        assert_eq!(state.current_index(), Some(2));

        // Edit dialog (`pending_dialog`): same freeze. DELAY is
        // editable, so `edit_command` arms the pending state.
        assert!(matches!(
            state.edit_command(2),
            MenuOutcome::ShowEditDialog { .. }
        ));
        assert!(state.pending_dialog_blocks());
        state.on_selection_changed(0, false, false);
        assert_eq!(state.selection(), &[2]);
        assert_eq!(state.current_index(), Some(2));
        state.navigate_key(0, 0, 3.0, 0);
        assert_eq!(state.current_index(), Some(2));
        let _ = state.cancel_dialog();

        // Record/play transport hides the owner too.
        state.transport_live = true;
        state.on_selection_changed(4, false, false);
        assert_eq!(state.selection(), &[2]);
        state.navigate_key(1, 0, 3.0, 0);
        assert_eq!(state.current_index(), Some(2));
        state.transport_live = false;
        state.navigate_key(1, 0, 3.0, 0);
        assert_eq!(state.current_index(), Some(3));
    }

    #[test]
    fn every_menu_id_dispatches_without_unhandled_for_known_ids() {
        let mut state = AppState::new();
        // Every id literal emitted by ui/main_window.slint.
        let ids = [
            "file.new",
            "file.open",
            "file.clear-recent",
            "file.save",
            "file.save-as",
            "file.compile-exe",
            "file.exit",
            "edit.undo",
            "edit.redo",
            "edit.edit-selected",
            "edit.cut",
            "edit.copy",
            "edit.paste",
            "edit.move-up",
            "edit.move-down",
            "edit.find",
            "edit.select-all",
            "edit.select-none",
            "edit.select-delays",
            "edit.select-mouse-moves",
            "edit.invert-selection",
            "edit.delete-selected",
            "edit.bulk-delays",
            "edit.bulk-x",
            "edit.bulk-y",
            "edit.calc-duration",
            "edit.in-notepad",
            "view.toggle-standard-toolbar",
            "view.toggle-insert-toolbar",
            "actions.record",
            "actions.play",
            "actions.record.at-cursor",
            "actions.record.append",
            "actions.record.play-then-record",
            "actions.play.x-times",
            "actions.play.selection",
            "actions.play.from-cursor",
            "actions.play.to-cursor",
            "actions.play.step",
            "actions.play.play-then-record",
            "tools.settings",
            "tools.schedule",
            "tools.bind-hotkeys",
            "tools.restart-admin",
            "help.contents",
            "help.online-support",
            "help.register",
            "help.about",
            "help.check-updates",
        ];
        for id in ids {
            // Transport-starting ids (actions.record/play*) latch
            // `transport_live` synchronously; the 50 ms shell tick
            // re-derives it — simulate that here so each id is tested
            // from a non-transport state like a real user session.
            state.set_transport_live(false);
            let outcome = state.menu_action(id);
            assert!(
                !matches!(outcome, MenuOutcome::Unhandled),
                "{id} -> Unhandled"
            );
        }
        // Toolbar ids.
        for id in ["record", "play", "settings"] {
            state.set_transport_live(false);
            assert!(!matches!(state.toolbar_action(id), MenuOutcome::Unhandled));
        }
        for id in [
            "record.at-cursor",
            "record.append",
            "record.play-then-record",
            "play.x-times",
            "play.selection",
            "play.from-cursor",
            "play.to-cursor",
            "play.step",
            "play.play-then-record",
        ] {
            state.set_transport_live(false);
            assert!(!matches!(
                state.toolbar_menu_action(id),
                MenuOutcome::Unhandled
            ));
        }
        // Unknown ids are ignored.
        assert!(matches!(
            state.menu_action("bogus.id"),
            MenuOutcome::Unhandled
        ));
    }

    #[test]
    fn dirty_gate_returns_confirm_then_confirmed_dispatch_works() {
        let mut state = state_with_commands(&["DELAY : 100"]);
        // file.new is gated while dirty.
        assert!(matches!(
            state.menu_action("file.new"),
            MenuOutcome::ConfirmDiscard(_)
        ));
        assert_eq!(state.collection().len(), 1);
        // Confirmed dispatch performs the op.
        assert!(matches!(
            state.menu_action_confirmed("file.new"),
            MenuOutcome::Handled
        ));
        assert!(state.collection().is_empty());
        assert!(!state.dirty());
        // Non-gated ids dispatch directly even when dirty.
        let mut state = state_with_commands(&["DELAY : 100"]);
        assert!(matches!(
            state.menu_action("edit.select-all"),
            MenuOutcome::Handled
        ));
    }

    #[test]
    fn dirty_gate_not_prompted_while_transport_live() {
        // Record/play transport hides+disables the owner, so New/Open/
        // recent are unreachable there — `dispatch` refuses them while
        // `transport_live`. The dirty gate in `menu_action` must not
        // preempt that refusal: prompting "Changes are not saved!"
        // mid-transport (menu popup still open when a hotkey started
        // playback, or a queued Ctrl+N landing before the hide tick)
        // and then silently doing nothing on Yes reads as the discard
        // having happened. Same ordering rule as the pending-dialog
        // guard above the dirty gate.
        let mut state = state_with_commands(&["DELAY : 100"]);
        assert!(state.dirty());
        state.set_transport_live(true);
        for action in ["file.new", "file.open", "file.open-recent:/tmp/x.mcr"] {
            assert!(
                matches!(state.menu_action(action), MenuOutcome::Unhandled),
                "{action} must be refused silently while transport is live"
            );
        }
        assert_eq!(state.collection().len(), 1);
        assert!(state.dirty());
        // Transport over: the dirty gate prompts again as usual.
        state.set_transport_live(false);
        assert!(matches!(
            state.menu_action("file.new"),
            MenuOutcome::ConfirmDiscard(_)
        ));
    }

    #[test]
    fn dirty_file_open_shows_picker_before_discard_prompt() {
        // File > Open must not ask "Changes are not saved!" before
        // the picker: No would keep the picker from ever opening,
        // and Yes followed by cancelling the picker (or picking a
        // file that cannot load) reads as a discard that never
        // happened. The picker comes first; the shell prompts only
        // once a loadable file is actually picked (probe below).
        let mut state = state_with_commands(&["DELAY : 100"]);
        assert!(state.dirty());
        assert!(matches!(
            state.menu_action("file.open"),
            MenuOutcome::PickOpenFile
        ));
        assert_eq!(state.collection().len(), 1);
        assert!(state.dirty());

        // The post-pick probe mirrors the loader: missing and
        // unparseable picks skip the prompt (their load error
        // surfaces instead), a loadable pick still prompts.
        let dir = std::env::temp_dir().join(format!("orr-ef-open-gate-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        assert!(state.picked_file_cannot_load(&dir.join("gone.mcr")));
        assert!(state.picked_file_cannot_load(&dir));
        let unparseable = dir.join("unparseable.mcr");
        fs::write(&unparseable, "DELAY : notanint\n").unwrap();
        assert!(state.picked_file_cannot_load(&unparseable));
        let loadable = dir.join("loadable.mcr");
        fs::write(&loadable, "DELAY : 5\n").unwrap();
        assert!(!state.picked_file_cannot_load(&loadable));
        let _ = fs::remove_dir_all(&dir);
    }

    // ---------- insert ----------

    #[test]
    fn insert_spec_action_ids_all_resolve() {
        // Walk the whole palette spec — every Button action_id must map.
        fn walk(entries: &[crate::insert_spec::PaletteEntry], state: &mut AppState) {
            for e in entries {
                if let Some(id) = e.action_id {
                    let outcome = state.insert_command(id);
                    assert!(
                        !matches!(outcome, MenuOutcome::Unhandled),
                        "action_id {id} unresolved"
                    );
                    // C# dialogs are modal — only one pending at a time;
                    // close it before the next palette entry.
                    if matches!(outcome, MenuOutcome::ShowEditDialog { .. }) {
                        state.cancel_dialog();
                    }
                }
                walk(e.children, state);
            }
        }
        walk(crate::insert_spec::view_insert_spec(), &mut AppState::new());
    }

    #[test]
    fn fresh_repeat_and_increment_inserts_prefill_a_valid_one() {
        // Both dialogs reject a typed 0 ("Enter a valid number /
        // value please"), and a stored 0 loaded from a file is
        // kept on an untouched OK so editing such a command is
        // not wedged. A FRESH insert used to prefill that same
        // 0, so the stored-value preservation let an untouched
        // OK silently create a zero-iteration REPEAT / a no-op
        // INCREMENT CLIPBOARD — the exact values the validation
        // exists to refuse. Fresh inserts prefill 1 instead,
        // like the IF ITERATION insert default.
        let mut state = AppState::new();
        let outcome = state.insert_command("RepeatCommand");
        assert!(matches!(outcome, MenuOutcome::ShowEditDialog { .. }));
        let cmd = state.collection().commands()[0].clone();
        let draft = crate::dialogs_edit4::RepeatDraft::load(&*cmd.lock().unwrap()).unwrap();
        assert_eq!(draft.repeat_count_text, "1");
        draft.commit(&cmd).unwrap();
        assert!(matches!(
            cmd.lock().unwrap().edit_dialog_fields(),
            Some(EditDialogFields::Repeat(ref f)) if f.repeat_count == 1
        ));
        state.cancel_dialog();

        let outcome = state.insert_command("IncrementClpbrdCommand");
        assert!(matches!(outcome, MenuOutcome::ShowEditDialog { .. }));
        let cmd = state.collection().commands()[0].clone();
        let draft = crate::dialogs_edit2::IncrClipDraft::load(&*cmd.lock().unwrap()).unwrap();
        assert_eq!(draft.value_text, "1");
        draft.commit(&cmd).unwrap();
        assert!(matches!(
            cmd.lock().unwrap().edit_dialog_fields(),
            Some(EditDialogFields::IncrementClipboard(ref f)) if f.value == 1
        ));
        state.cancel_dialog();
    }

    #[test]
    fn fresh_move_window_insert_prefills_a_valid_size() {
        // The dialog rejects a typed zero width/height in the
        // Normal state ("Enter a valid width/height please"), and
        // a stored non-positive size loaded from a file is kept on
        // an untouched OK so editing such a command is not wedged.
        // A FRESH insert used to prefill that same 0x0 (Normal
        // state, Rect::EMPTY), so once a title was typed the
        // stored-size preservation let OK silently create a
        // command playback clamps to a 1x1 window at 0,0 — the
        // exact size the validation exists to refuse. Fresh
        // inserts prefill 800x600 instead; stored sizes (zero
        // included) still survive an untouched OK.
        let mut state = AppState::new();
        let outcome = state.insert_command("MoveWindowCommand");
        assert!(matches!(outcome, MenuOutcome::ShowEditDialog { .. }));
        let cmd = state.collection().commands()[0].clone();
        let mut draft = crate::dialogs_edit2::MoveWndDraft::load(&*cmd.lock().unwrap()).unwrap();
        assert_eq!(draft.x_text, "0");
        assert_eq!(draft.y_text, "0");
        assert_eq!(draft.width_text, "800");
        assert_eq!(draft.height_text, "600");
        draft.window_title_text = "Notepad".into();
        draft.commit(&cmd).unwrap();
        assert!(matches!(
            cmd.lock().unwrap().edit_dialog_fields(),
            Some(EditDialogFields::MoveWindow(ref f))
                if f.state == 0 && f.rect == Rect::new(0, 0, 800, 600)
        ));
        state.cancel_dialog();
    }

    #[test]
    fn fresh_if_clipboard_insert_prefills_empty_mode() {
        // The dialog rejects blank compared text outside EMPTY
        // mode ("Enter a valid text please"), and a stored empty
        // text in another mode loaded from a file is kept on an
        // untouched OK so editing such a command is not wedged.
        // A FRESH insert used to prefill that same empty text in
        // Equals mode, so the stored-empty preservation let an
        // untouched OK silently create the exact blank-Equals
        // combination the validation refuses when typed or
        // switched into. Fresh inserts prefill EMPTY mode (the
        // mode whose blank text is valid) instead; a stored
        // empty Equals/Contains still survives an untouched OK.
        let mut state = AppState::new();
        let outcome = state.insert_command("IfClipboardCommand");
        assert!(matches!(outcome, MenuOutcome::ShowEditDialog { .. }));
        let cmd = state.collection().commands()[0].clone();
        let draft = crate::dialogs_edit4::IfClipDraft::load(&*cmd.lock().unwrap()).unwrap();
        assert_eq!(draft.clipboard_text, "");
        assert_eq!(draft.compare_mode, 3);
        draft.commit(&cmd).unwrap();
        assert!(matches!(
            cmd.lock().unwrap().edit_dialog_fields(),
            Some(EditDialogFields::IfClip(ref f))
                if f.compared_text.is_empty()
                    && f.compare_type == ClipboardCompareType::Empty
                    && !f.contains
                    && !f.not_equals
        ));
        state.cancel_dialog();
    }

    #[test]
    fn non_editable_insert_is_immediate_and_undoable() {
        let mut state = AppState::new();
        // "ENDIF" is a verbatim non-editable command.
        let outcome = state.insert_command("ENDIF");
        assert!(matches!(outcome, MenuOutcome::Handled));
        assert_eq!(names(&state), vec!["END IF"]);
        assert_eq!(state.selection(), &[0]);
        assert!(state.undo_engine().undo_enabled());
        assert!(state.dirty());
        // Undo removes it.
        assert!(state.undo());
        assert!(state.collection().is_empty());
        // Redo restores.
        assert!(state.redo());
        assert_eq!(names(&state), vec!["END IF"]);
    }

    #[test]
    fn editable_insert_cancel_removes_row_and_restores_dirty() {
        let mut state = AppState::new();
        state.touch(); // was_dirty = true
        let outcome = state.insert_command("MouseCommand");
        assert!(matches!(
            outcome,
            MenuOutcome::ShowEditDialog {
                kind: DialogKind::EditMouse,
                ..
            }
        ));
        assert_eq!(state.collection().len(), 1);
        assert!(!state.undo_engine().undo_enabled());
        // Cancel: row gone, dirty restored to pre-insert value.
        assert!(matches!(state.cancel_dialog(), MenuOutcome::Handled));
        assert!(state.collection().is_empty());
        assert!(state.dirty()); // was_dirty was true
        assert!(!state.undo_engine().undo_enabled());
    }

    #[test]
    fn editable_insert_cancel_restores_selection_on_same_rows() {
        // Focus is on row 0, the selection/anchor on rows 1 and 2.
        // The pending insert lands at index 1; cancelling it must
        // leave the selection on the SAME rows (1 and 2) — the
        // un-remapped indices used to drop row 1's selection (it
        // equalled the insert point) and shift row 2's onto row 1,
        // so the next copy/delete acted on the wrong row.
        let mut state = state_with_commands(&["DELAY : 1", "DELAY : 2", "DELAY : 3"]);
        state.set_selection(&[1, 2]);
        state.selection_anchor = Some(1);
        state.set_current_index(Some(0));
        let outcome = state.insert_command("CommentCommand");
        assert!(matches!(outcome, MenuOutcome::ShowEditDialog { .. }));
        // While the dialog is pending the selection still points at
        // the original rows, now shifted past the pending row.
        assert_eq!(state.selection(), &[2, 3]);
        assert_eq!(state.selection_anchor, Some(2));
        assert_eq!(state.current_index(), Some(0));
        assert!(matches!(state.cancel_dialog(), MenuOutcome::Handled));
        assert_eq!(
            state.collection().to_lines(),
            "DELAY : 1\nDELAY : 2\nDELAY : 3\n"
        );
        assert_eq!(state.selection(), &[1, 2]);
        assert_eq!(state.selection_anchor, Some(1));
        assert_eq!(state.current_index(), Some(0));
    }

    #[test]
    fn editable_insert_confirm_selects_and_logs_undo() {
        let mut state = AppState::new();
        let _ = state.insert_command("DelayCommand");
        assert!(matches!(state.confirm_dialog(), MenuOutcome::Handled));
        assert_eq!(state.selection(), &[0]);
        assert_eq!(state.current_index(), Some(0));
        assert!(state.undo_engine().undo_enabled());
        // Undo removes the inserted delay.
        assert!(state.undo());
        assert!(state.collection().is_empty());
    }

    #[test]
    fn insert_position_is_after_focused_row() {
        let mut state = state_with_commands(&["DELAY : 1", "DELAY : 2", "DELAY : 3"]);
        state.set_current_index(Some(0));
        let _ = state.insert_command("CommentCommand");
        state.confirm_dialog();
        assert_eq!(names(&state)[1], "COMMENT");
        // No focus -> append.
        state.set_current_index(None);
        let _ = state.insert_command("CommentCommand");
        state.confirm_dialog();
        assert_eq!(names(&state).len(), 5);
        assert_eq!(names(&state)[4], "COMMENT");
    }

    #[test]
    fn insert_queues_ensure_visible_for_new_row() {
        // Non-editable insert appended to a long list (no focus): the new
        // row is selected/focused, so it must be scrolled into view —
        // otherwise the insert looks like it did nothing.
        let mut state = state_with_commands(&["DELAY : 1", "DELAY : 2", "DELAY : 3"]);
        state.set_current_index(None);
        assert!(matches!(
            state.insert_command("ENDIF"),
            MenuOutcome::Handled
        ));
        assert_eq!(state.selection(), &[3]);
        assert_eq!(state.take_ensure_visible(), Some(3));

        // Editable insert: queued on dialog OK (finish_insert), not while
        // the dialog is pending and not on Cancel (row removed again).
        let mut state = state_with_commands(&["DELAY : 1", "DELAY : 2"]);
        state.set_current_index(Some(0));
        let _ = state.insert_command("CommentCommand");
        assert_eq!(state.take_ensure_visible(), None);
        state.confirm_dialog();
        assert_eq!(state.take_ensure_visible(), Some(1));

        let mut state = state_with_commands(&["DELAY : 1"]);
        let _ = state.insert_command("CommentCommand");
        state.cancel_dialog();
        assert_eq!(state.take_ensure_visible(), None);
    }

    #[test]
    fn import_macro_routes_to_picker() {
        let mut state = AppState::new();
        assert!(matches!(
            state.insert_command("ImportMacro"),
            MenuOutcome::PickImportFile
        ));
    }

    // ---------- edit dispatch ----------

    #[test]
    fn edit_selected_uses_first_selected_and_non_editable_is_noop() {
        let mut state = state_with_commands(&["ENDIF", "DELAY : 5"]);
        state.set_selection(&[0, 1]);
        // sel[0] = END IF — non-editable: no dialog, but `EditCommandAt`
        // still treats `Show`'s unchanged return as OK and collapses
        // the selection to the row.
        assert!(matches!(state.edit_selected(), MenuOutcome::Handled));
        assert_eq!(state.selection(), &[0]);
        // DELAY opens its dialog.
        state.set_selection(&[1]);
        assert!(matches!(
            state.edit_selected(),
            MenuOutcome::ShowEditDialog {
                kind: DialogKind::EditDelay,
                index: 1,
                ..
            }
        ));
        // Confirm marks dirty + selects; no undo entry (edits aren't undoable).
        let undo_before = state.undo_engine().undo_enabled();
        let _ = state.confirm_dialog();
        assert!(state.dirty());
        assert_eq!(state.undo_engine().undo_enabled(), undo_before);
    }

    #[test]
    fn activate_edits_first_selected_not_focused_row() {
        // `OpenSelectedItemForEditing` uses `SelectedItems[0]` — a
        // multi-selection where the focused/clicked row isn't sel[0]
        // still edits the first selected command.
        let mut state = state_with_commands(&["ENDIF", "DELAY : 5"]);
        state.set_selection(&[0, 1]);
        assert!(matches!(state.activate_command(1), MenuOutcome::Handled));
        // sel[0] = END IF is non-editable → no dialog, but the
        // `EditCommandAt` OK path still collapses the selection to [0].
        assert_eq!(state.selection(), &[0]);
        // `OpenSelectedItemForEditing` early-returns on empty
        // SelectedItems — a focused-but-unselected row is not edited.
        let mut state = state_with_commands(&["DELAY : 5"]);
        assert!(matches!(state.activate_command(0), MenuOutcome::Handled));
        assert!(state.pending_dialog.is_none());
    }

    #[test]
    fn edit_cancel_is_noop_for_plain_edit() {
        let mut state = state_with_commands(&["DELAY : 5"]);
        let _ = state.edit_command(0);
        assert!(matches!(state.cancel_dialog(), MenuOutcome::Handled));
        assert_eq!(state.collection().len(), 1);
    }

    /// Rewrite the live delay row in place — what a Test button's
    /// `SaveCommand` does to the stored command while its dialog is
    /// still open (the draft is committed before any OK/Cancel).
    fn live_commit_delay(state: &AppState, index: usize, ms: i32) {
        use openrecorder_engine::command::{DelayDialogFields, EditDialogFields};
        let cmd = state.collection().get(index).cloned().unwrap();
        cmd.lock()
            .unwrap()
            .apply_edit_dialog_fields(&EditDialogFields::Delay(DelayDialogFields {
                pause_in_milliseconds: ms,
                randomize: false,
                randomize_milliseconds: 0,
            }));
    }

    #[test]
    fn edit_cancel_after_live_commit_recomputes_dirty() {
        // Test-then-Cancel: the Test commit already changed the live
        // command, so Cancel cannot restore the content — but it must
        // not leave a clean flag over content that differs from disk,
        // or closing loses the change with no prompt. Selection and
        // the undo stack stay exactly as they were.
        let mut state = state_with_commands(&["DELAY : 5", "DELAY : 6"]);
        mark_saved(&mut state);
        state.set_selection(&[0, 1]);
        state.selection_anchor = Some(0);
        state.set_current_index(Some(1));
        assert!(matches!(
            state.edit_command(0),
            MenuOutcome::ShowEditDialog { .. }
        ));
        live_commit_delay(&state, 0, 9);
        assert!(matches!(state.cancel_dialog(), MenuOutcome::Handled));
        assert_eq!(delay_values(&state), vec![9, 6]);
        assert!(state.dirty(), "live-committed change must prompt");
        assert_eq!(state.selection(), &[0, 1]);
        assert_eq!(state.selection_anchor, Some(0));
        assert_eq!(state.current_index(), Some(1));
        assert!(!state.undo_engine().undo_enabled());

        // The mirror: a dirty document whose live commit lands back
        // on the saved content reads clean after Cancel, like
        // edit-back through OK.
        let mut state = state_with_commands(&["DELAY : 5"]);
        mark_saved(&mut state);
        live_commit_delay(&state, 0, 9);
        state.touch();
        let _ = state.edit_command(0);
        live_commit_delay(&state, 0, 5);
        let _ = state.cancel_dialog();
        assert!(!state.dirty(), "back at the saved content: clean");
    }

    #[test]
    fn cancel_after_failed_validation_keeps_dirty_prompt() {
        // Deliberate: `btnOk_Click` marks the document changed BEFORE
        // validation runs, and Cancel never resets that flag — so a
        // rejected OK followed by Cancel still prompts on close even
        // though the content is byte-identical to the saved document.
        // Pinned for both flows so the insert residual and its edit
        // counterpart cannot drift apart.
        let mut state = state_with_commands(&["DELAY : 1", "DELAY : 2"]);
        mark_saved(&mut state);
        state.set_selection(&[1]);
        state.selection_anchor = Some(1);
        state.set_current_index(Some(1));
        let _ = state.insert_command("CommentCommand");
        state.note_dialog_ok_attempt(); // OK pressed, validation rejected
        assert!(matches!(state.cancel_dialog(), MenuOutcome::Handled));
        assert_eq!(delay_values(&state), vec![1, 2]);
        assert!(state.dirty(), "insert: failed validation still prompts");
        assert_eq!(state.selection(), &[1]);
        assert_eq!(state.current_index(), Some(1));
        assert!(!state.undo_engine().undo_enabled());

        let mut state = state_with_commands(&["DELAY : 1", "DELAY : 2"]);
        mark_saved(&mut state);
        state.set_selection(&[0, 1]);
        let _ = state.edit_command(0);
        state.note_dialog_ok_attempt();
        assert!(matches!(state.cancel_dialog(), MenuOutcome::Handled));
        assert_eq!(delay_values(&state), vec![1, 2]);
        assert!(state.dirty(), "edit: failed validation still prompts");
        assert_eq!(state.selection(), &[0, 1]);
        assert!(!state.undo_engine().undo_enabled());
    }

    #[test]
    fn insert_cancel_after_save_under_dialog_stays_dirty() {
        // A save can land while an insert dialog is pending (the
        // stale-pending heal lets menu actions run, and `save_file`
        // itself has no pending guard): it writes the pending row
        // too and re-anchors the saved snapshot on it. Cancelling
        // the insert then removes that row, so the document no
        // longer matches the file — restoring the pre-insert dirty
        // flag verbatim read clean and closing discarded the
        // removal with no prompt.
        let dir = std::env::temp_dir().join(format!("orr-ef-ins-save-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.mcr");

        let mut state = state_with_commands(&["DELAY : 1"]);
        mark_saved(&mut state);
        let _ = state.insert_command("CommentCommand");
        state.save_file(&path).unwrap();
        assert!(!state.dirty(), "the save wrote the pending row too");
        assert!(matches!(state.cancel_dialog(), MenuOutcome::Handled));
        assert_eq!(delay_values(&state), vec![1]);
        assert!(
            state.dirty(),
            "cancel removed a row the file now contains: must prompt"
        );

        // The mirror: a failed Save-As under the dialog invalidates
        // the saved snapshot, so the cancelled insert must not
        // restore a clean flag over a document its current path
        // never received.
        let mut state = state_with_commands(&["DELAY : 1"]);
        mark_saved(&mut state);
        let _ = state.insert_command("CommentCommand");
        let bad = dir.join("missing").join("b.mcr");
        assert!(state.save_as_file(&bad).is_err());
        assert!(matches!(state.cancel_dialog(), MenuOutcome::Handled));
        assert_eq!(delay_values(&state), vec![1]);
        assert!(
            state.dirty(),
            "failed save-as under the dialog: cancel must not read clean"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn insert_ok_after_failed_validation_logs_one_row_one_undo() {
        // Validation fails, the user fixes the field and presses OK:
        // exactly one row lands (appended at the end with no focus),
        // it becomes the selection, and one undo removes exactly it —
        // the failed attempt logged nothing.
        let mut state = state_with_commands(&["DELAY : 1"]);
        mark_saved(&mut state);
        state.set_current_index(None);
        let _ = state.insert_command("CommentCommand");
        state.note_dialog_ok_attempt(); // rejected
        state.note_dialog_ok_attempt(); // fixed, OK again
        assert!(matches!(state.confirm_dialog(), MenuOutcome::Handled));
        assert_eq!(names(&state), vec!["DELAY", "COMMENT"]);
        assert_eq!(state.selection(), &[1]);
        assert_eq!(state.current_index(), Some(1));
        assert!(state.dirty());
        // A second confirm has no pending dialog to consume.
        assert!(matches!(state.confirm_dialog(), MenuOutcome::Unhandled));
        assert!(state.undo());
        assert_eq!(names(&state), vec!["DELAY"]);
        assert!(!state.undo_engine().undo_enabled());
        assert!(!state.dirty(), "undo back to the saved content: clean");
    }

    #[test]
    fn edit_cancel_preserves_redo_and_preexisting_dirty() {
        // An untouched edit Cancel touches nothing: a redo entry
        // waiting from before the dialog still replays afterwards,
        // and a pre-existing dirty flag is neither cleared nor
        // re-derived.
        let mut state = state_with_commands(&["DELAY : 5"]);
        mark_saved(&mut state);
        let _ = state.insert_command("ENDIF");
        assert!(state.undo());
        assert!(state.undo_engine().redo_enabled());
        assert!(!state.dirty());
        state.set_selection(&[0]);
        let _ = state.edit_command(0);
        assert!(matches!(state.cancel_dialog(), MenuOutcome::Handled));
        assert!(!state.dirty());
        assert_eq!(state.selection(), &[0]);
        assert!(state.undo_engine().redo_enabled());
        assert!(state.redo());
        assert_eq!(names(&state), vec!["DELAY", "END IF"]);
    }

    #[test]
    fn dialog_kind_coverage_matches_edit_form_registry() {
        // All 39 editable command names map; the 9 NonEditable don't.
        for name in [
            "MOUSE",
            "KEYBOARD",
            "DELAY",
            "WAIT FOR WINDOW",
            "WAIT FOR USER",
            "WAIT FOR PROCESS",
            "OPEN FILE",
            "COPY FILE",
            "DELETE FILE",
            "IF FILE EXISTS",
            "CLOSE WINDOW",
            "SWITCH TO WINDOW",
            "MOVE WINDOW",
            "IF WINDOW EXISTS",
            "IF WINDOW IN FOCUS",
            "IF PROCESS EXISTS",
            "SET CLIPBOARD",
            "INCREMENT CLIPBOARD",
            "TYPE TEXT",
            "TYPE DATE",
            "TYPE ENVIRONMENT",
            "FIND PIXEL",
            "IF PIXEL COLOR EQUALS",
            "IF PIXEL FOUND",
            "FIND IMAGE",
            "IF IMAGE",
            "IF MESSAGE",
            "IF CLIPBOARD EQUALS",
            "IF ITERATION EQUALS",
            "REPEAT",
            "GOTO",
            "LABEL",
            "COMMENT",
            "SHUTDOWN",
            "DIAL-UP/VPN",
            "MESSAGE BOX",
            "OPEN URL",
            "PLAY MACRO",
            "RUN CSHARP",
        ] {
            assert!(dialog_kind_for_name(name).is_some(), "{name}");
        }
        for name in [
            "BREAKPOINT",
            "CLEAR CLIPBOARD",
            "ELSE",
            "END IF",
            "END REPEAT",
            "EXIT LOOP",
            "PASTE",
            "PAUSE PLAYBACK",
            "WAIT FOR CURSOR",
        ] {
            assert!(dialog_kind_for_name(name).is_none(), "{name}");
        }
    }

    // ---------- selection ops ----------

    #[test]
    fn selection_ops_match_csharp() {
        let mut state = state_with_commands(&[
            "DELAY : 10",
            "Mouse : 0 : 0 : Move : 0 : 0 : 0",
            "Mouse : 5 : 5 : Click : 0 : 0 : 0",
            "Keyboard : A : KeyPress",
            "DELAY : 20",
        ]);
        state.select_all();
        assert_eq!(state.selection(), &[0, 1, 2, 3, 4]);
        state.select_delays();
        assert_eq!(state.selection(), &[0, 4]);
        state.select_mouse_moves();
        assert_eq!(state.selection(), &[1]);
        state.invert_selection();
        assert_eq!(state.selection(), &[0, 2, 3, 4]);
        state.select_none();
        assert!(state.selection().is_empty());
    }

    #[test]
    fn shift_extend_after_menu_select_without_focus_ranges_from_selection_head() {
        // Fresh open / empty-area click: no focused row and no
        // shift anchor. The menu selection ops (Select all, Select
        // all delays, Invert) set the selection without touching
        // focus/anchor, so a following Shift+click or Shift+arrow
        // has neither to range from. It must range from the head
        // of the selection those ops just made — ranging from the
        // click/arrow target instead collapsed the whole selection
        // onto that single row, so the next Delete/Copy acted on
        // one row instead of the range the user asked for.
        let lines = [
            "DELAY : 10",
            "COMMENT : a",
            "COMMENT : b",
            "COMMENT : c",
            "DELAY : 20",
        ];
        let mut state = state_with_commands(&lines);
        state.select_all();
        state.on_selection_changed(3, false, true);
        assert_eq!(state.selection(), &[0, 1, 2, 3]);
        assert_eq!(state.current_index(), Some(3));

        let mut state = state_with_commands(&lines);
        state.select_delays();
        assert_eq!(state.selection(), &[0, 4]);
        // Shift+Down (key 1, mods 2): focus starts at the selection
        // head, so the range is head..=target.
        state.navigate_key(1, 2, 3.0, 0);
        assert_eq!(state.selection(), &[0, 1]);
        assert_eq!(state.current_index(), Some(1));
        // A second Shift+Down extends the same range from the
        // head instead of sliding it down one row.
        state.navigate_key(1, 2, 3.0, 0);
        assert_eq!(state.selection(), &[0, 1, 2]);
        assert_eq!(state.current_index(), Some(2));

        // A real anchor from an earlier click still wins over the
        // selection head: Select all must not reset it.
        let mut state = state_with_commands(&lines);
        state.on_selection_changed(2, false, false);
        state.select_all();
        state.on_selection_changed(4, false, true);
        assert_eq!(state.selection(), &[2, 3, 4]);
    }

    #[test]
    fn delete_selected_logs_undo_and_selects_neighbour() {
        let mut state = state_with_commands(&["DELAY : 1", "DELAY : 2", "DELAY : 3"]);
        state.set_selection(&[0, 2]);
        state.delete_selected(false);
        assert_eq!(names(&state), vec!["DELAY"]);
        // The survivor slid into the first removal position and
        // becomes the selection, anchor/focus on it.
        assert_eq!(state.selection(), &[0]);
        assert_eq!(state.selection_anchor, Some(0));
        assert_eq!(state.current_index(), Some(0));
        assert!(state.dirty());
        // Undo restores both deleted commands at index 0.
        assert!(state.undo());
        assert_eq!(names(&state), vec!["DELAY", "DELAY", "DELAY"]);
        // Redo deletes them again.
        assert!(state.redo());
        assert_eq!(names(&state), vec!["DELAY"]);
    }

    #[test]
    fn move_selected_swaps_block_and_reselects() {
        let mut state = state_with_commands(&["DELAY : 1", "DELAY : 2", "DELAY : 3", "DELAY : 4"]);
        state.set_selection(&[1, 2]);
        assert!(matches!(state.move_selected(-1), MenuOutcome::Handled));
        // Block [1,2] moved above row 0.
        let delays: Vec<i32> = state
            .collection()
            .commands()
            .iter()
            .map(|c| c.lock().unwrap().delay_milliseconds().unwrap())
            .collect();
        assert_eq!(delays, vec![2, 3, 1, 4]);
        assert_eq!(state.selection(), &[0, 1]);
        // A reorder is a document change (dirty + undoable).
        assert!(state.dirty());
        // Non-continuous selection -> error message.
        state.set_selection(&[0, 2]);
        assert!(matches!(state.move_selected(1), MenuOutcome::Notify(_)));
    }

    #[test]
    fn reorder_drag_single_item_down() {
        let mut state = state_with_commands(&["DELAY : 1", "DELAY : 2", "DELAY : 3", "DELAY : 4"]);
        state.set_selection(&[0]);
        // Drop row 2, AppearsAfterItem -> num=3, >sel[0] -> num=2;
        // val.Index 0 < num -> insert at num+1=3 pre-removal = idx 2 after.
        state.reorder_drag(2, true);
        let delays: Vec<i32> = state
            .collection()
            .commands()
            .iter()
            .map(|c| c.lock().unwrap().delay_milliseconds().unwrap())
            .collect();
        assert_eq!(delays, vec![2, 3, 1, 4]);
        assert_eq!(state.selection(), &[2]);
        // A reorder is a document change (dirty + undoable).
        assert!(state.dirty());
    }

    #[test]
    fn reorder_drag_single_item_up() {
        let mut state = state_with_commands(&["DELAY : 1", "DELAY : 2", "DELAY : 3", "DELAY : 4"]);
        state.set_selection(&[3]);
        state.reorder_drag(0, false);
        let delays: Vec<i32> = state
            .collection()
            .commands()
            .iter()
            .map(|c| c.lock().unwrap().delay_milliseconds().unwrap())
            .collect();
        assert_eq!(delays, vec![4, 1, 2, 3]);
        assert_eq!(state.selection(), &[0]);
    }

    #[test]
    fn reorder_drag_block_preserves_order() {
        let mut state = state_with_commands(&["DELAY : 1", "DELAY : 2", "DELAY : 3", "DELAY : 4"]);
        state.set_selection(&[1, 2]);
        // Drop after row 3 -> num=4 > sel[0]=1 -> num=3; both items land
        // after DELAY 4 keeping their relative order.
        state.reorder_drag(3, true);
        let delays: Vec<i32> = state
            .collection()
            .commands()
            .iter()
            .map(|c| c.lock().unwrap().delay_milliseconds().unwrap())
            .collect();
        assert_eq!(delays, vec![1, 4, 2, 3]);
        assert_eq!(state.selection(), &[2, 3]);
    }

    /// Mark `state` as just-saved: clean flag + matching snapshot, so
    /// dirty assertions measure the operation under test alone.
    fn mark_saved(state: &mut AppState) {
        state.dirty = false;
        state.saved_text = Some(AppState::serialize_commands(state.collection.commands()));
    }

    fn delay_values(state: &AppState) -> Vec<i32> {
        state
            .collection()
            .commands()
            .iter()
            .filter_map(|c| c.lock().unwrap().delay_milliseconds())
            .collect()
    }

    #[test]
    fn move_selected_marks_dirty_and_undo_redo_restore_order() {
        // A reorder is a document change: closing without a save
        // prompt silently discarded it, and Ctrl+Z skipped past the
        // move to undo an earlier edit instead.
        let mut state = state_with_commands(&["DELAY : 1", "DELAY : 2", "DELAY : 3"]);
        mark_saved(&mut state);
        state.set_selection(&[0]);
        let _ = state.move_selected(1);
        assert_eq!(delay_values(&state), vec![2, 1, 3]);
        assert!(state.dirty());
        assert!(state.undo());
        assert_eq!(delay_values(&state), vec![1, 2, 3]);
        assert_eq!(state.selection(), &[0]);
        // Back at the saved content: clean again.
        assert!(!state.dirty());
        assert!(state.redo());
        assert_eq!(delay_values(&state), vec![2, 1, 3]);
        assert_eq!(state.selection(), &[1]);
        assert!(state.dirty());
    }

    #[test]
    fn reorder_drag_noncontiguous_marks_dirty_and_undo_restores() {
        let mut state = state_with_commands(&[
            "DELAY : 1",
            "DELAY : 2",
            "DELAY : 3",
            "DELAY : 4",
            "DELAY : 5",
        ]);
        mark_saved(&mut state);
        state.set_selection(&[0, 2]);
        state.reorder_drag(4, true);
        assert_eq!(delay_values(&state), vec![2, 4, 5, 1, 3]);
        assert_eq!(state.selection(), &[3, 4]);
        assert!(state.dirty());
        assert!(state.undo());
        assert_eq!(delay_values(&state), vec![1, 2, 3, 4, 5]);
        assert_eq!(state.selection(), &[0, 2]);
        assert!(!state.dirty());
        assert!(state.redo());
        assert_eq!(delay_values(&state), vec![2, 4, 5, 1, 3]);
        assert_eq!(state.selection(), &[3, 4]);
    }

    #[test]
    fn undo_after_move_unmoves_instead_of_undoing_earlier_insert() {
        // Insert a row, move it up, Ctrl+Z: the undo must reverse
        // the move, not delete the just-inserted row.
        let mut state = state_with_commands(&["DELAY : 1", "DELAY : 2"]);
        let _ = state.insert_command("ENDIF"); // appended at 2, selected
        assert_eq!(names(&state), vec!["DELAY", "DELAY", "END IF"]);
        let _ = state.move_selected(-1);
        assert_eq!(names(&state), vec!["DELAY", "END IF", "DELAY"]);
        assert!(state.undo());
        assert_eq!(names(&state), vec!["DELAY", "DELAY", "END IF"]);
        // Only the next undo reaches the insert.
        assert!(state.undo());
        assert_eq!(names(&state), vec!["DELAY", "DELAY"]);
    }

    #[test]
    fn move_and_drag_noops_stay_clean_and_unlogged() {
        // Boundary move and self-drop change nothing: no dirty flag,
        // no undo entry for Ctrl+Z to trip over.
        let mut state = state_with_commands(&["DELAY : 1", "DELAY : 2", "DELAY : 3"]);
        mark_saved(&mut state);
        state.set_selection(&[0]);
        let _ = state.move_selected(-1);
        state.reorder_drag(0, false);
        state.reorder_drag(0, true);
        assert_eq!(delay_values(&state), vec![1, 2, 3]);
        assert!(!state.dirty());
        assert!(!state.undo_engine().undo_enabled());
    }

    #[test]
    fn undo_move_selected_restores_swapped_neighbour_indent() {
        // MoveSelected re-inserts the swapped neighbour as a fresh
        // list item, resetting its stored indent to 0. Undoing the
        // move must restore the neighbour's original stored indent
        // too — not just the order — and redo must re-apply the
        // post-move indents (neighbour back to 0).
        let mut state = state_with_commands(&[
            "IF MESSAGE : q",
            "COMMENT : a",
            "COMMENT : b",
            "COMMENT : c",
            "ENDIF",
        ]);
        assert_eq!(indents(&state), vec![0, 1, 1, 1, 0]);
        // Move the [a, b] block down over c (stored indent 1).
        state.set_selection(&[1, 2]);
        let _ = state.move_selected(1);
        assert_eq!(
            names(&state),
            vec!["IF MESSAGE", "COMMENT", "COMMENT", "COMMENT", "END IF"]
        );
        assert_eq!(indents(&state), vec![0, 0, 1, 1, 0]);
        assert!(state.undo());
        assert_eq!(indents(&state), vec![0, 1, 1, 1, 0]);
        assert_eq!(state.selection(), &[1, 2]);
        assert!(state.redo());
        assert_eq!(indents(&state), vec![0, 0, 1, 1, 0]);
        assert_eq!(state.selection(), &[2, 3]);
        // A second undo still restores the neighbour exactly.
        assert!(state.undo());
        assert_eq!(indents(&state), vec![0, 1, 1, 1, 0]);

        // Same in the move-up direction: b swaps with a above it.
        let mut up =
            state_with_commands(&["IF MESSAGE : q", "COMMENT : a", "COMMENT : b", "ENDIF"]);
        assert_eq!(indents(&up), vec![0, 1, 1, 0]);
        up.set_selection(&[2]);
        let _ = up.move_selected(-1);
        assert_eq!(indents(&up), vec![0, 1, 0, 0]);
        assert!(up.undo());
        assert_eq!(indents(&up), vec![0, 1, 1, 0]);
        assert!(up.redo());
        assert_eq!(indents(&up), vec![0, 1, 0, 0]);
    }

    #[test]
    fn undo_drag_noncontiguous_restores_all_stored_indents() {
        // Dragged rows carry their stored indents and neighbours
        // keep theirs, so undo/redo of a non-contiguous drag must
        // reproduce both indent layouts exactly.
        let mut state = state_with_commands(&[
            "IF MESSAGE : q",
            "COMMENT : a",
            "COMMENT : b",
            "ENDIF",
            "COMMENT : tail",
        ]);
        assert_eq!(indents(&state), vec![0, 1, 1, 0, 0]);
        state.set_selection(&[1, 3]);
        state.reorder_drag(4, true);
        assert_eq!(
            names(&state),
            vec!["IF MESSAGE", "COMMENT", "COMMENT", "COMMENT", "END IF"]
        );
        assert_eq!(indents(&state), vec![0, 1, 0, 1, 0]);
        assert!(state.undo());
        assert_eq!(indents(&state), vec![0, 1, 1, 0, 0]);
        assert_eq!(state.selection(), &[1, 3]);
        assert!(state.redo());
        assert_eq!(indents(&state), vec![0, 1, 0, 1, 0]);
        assert_eq!(state.selection(), &[3, 4]);
    }

    #[test]
    fn reorder_undo_redo_records_reveal_candidates() {
        // Undo/redo of a drag re-selects the moved rows at their
        // restored indices with no reveal queued, so a row
        // dragged across a long macro jumped back outside the
        // viewport while Edit/Delete/Play-from-cursor acted on
        // it invisibly. The pre-reorder order is recorded for
        // the shell tick, which reveals only a row the reorder
        // itself hid (judged against the live scroll offset).
        let mut state = state_with_commands(&[
            "DELAY : 1",
            "DELAY : 2",
            "DELAY : 3",
            "DELAY : 4",
            "DELAY : 5",
            "DELAY : 6",
            "DELAY : 7",
            "DELAY : 8",
            "DELAY : 9",
            "DELAY : 10",
        ]);
        state.set_selection(&[1]);
        state.reorder_drag(9, true);
        assert_eq!(state.selection(), &[9]);
        // The drag itself records nothing — its drop target was
        // under the mouse.
        assert_eq!(state.take_pending_reorder_candidates(), None);

        assert!(state.undo());
        assert_eq!(state.selection(), &[1]);
        // (before, after): the row sat at 9, the undo put it
        // back at 1. Consumed once.
        assert_eq!(
            state.take_pending_reorder_candidates(),
            Some((vec![(9, 1)], Some(1)))
        );
        assert_eq!(state.take_pending_reorder_candidates(), None);

        assert!(state.redo());
        assert_eq!(state.selection(), &[9]);
        assert_eq!(
            state.take_pending_reorder_candidates(),
            Some((vec![(1, 9)], Some(9)))
        );

        // Rapid undo+redo between shell ticks composes against
        // the order before the first of them: the row ends back
        // where it started, so the tick reveals nothing instead
        // of yanking the viewport to the intermediate position.
        assert!(state.undo());
        assert!(state.redo());
        assert_eq!(state.selection(), &[9]);
        assert_eq!(
            state.take_pending_reorder_candidates(),
            Some((vec![(9, 9)], Some(9)))
        );

        // A rebuilt list (New/open) drops the recorded order —
        // it indexes the old document. A queued `EnsureVisible`
        // deferred across a minimise is dropped the same way,
        // so it cannot scroll the new list to a stale index on
        // restore.
        assert!(state.undo());
        state.request_ensure_visible(9);
        state.new_macro();
        assert_eq!(state.take_pending_reorder_candidates(), None);
        assert_eq!(state.take_ensure_visible(), None);

        // Move up/down records the same way, and a move undone
        // before the tick composes back to the starting row.
        let mut moved = state_with_commands(&["DELAY : 1", "DELAY : 2", "DELAY : 3"]);
        moved.set_selection(&[2]);
        let _ = moved.move_selected(-1);
        assert_eq!(moved.selection(), &[1]);
        assert!(moved.undo());
        assert_eq!(moved.selection(), &[2]);
        assert_eq!(
            moved.take_pending_reorder_candidates(),
            Some((vec![(2, 2)], Some(2)))
        );
    }

    #[test]
    fn move_selected_records_reveal_candidates() {
        // Move up/down queued no reveal, so a block moved past
        // the viewport edge left the selection clipped and
        // repeated moves walked it further out of sight. The
        // pre-move order is recorded for the shell tick, which
        // reveals only a row the move itself hid.
        let mut state = state_with_commands(&[
            "DELAY : 1",
            "DELAY : 2",
            "DELAY : 3",
            "DELAY : 4",
            "DELAY : 5",
        ]);
        // Multi-row block, anchor at its bottom end (selected
        // upwards), focus at its top: candidates cover the
        // whole selection and the priority row is the anchor.
        state.set_selection(&[1, 2]);
        state.selection_anchor = Some(2);
        state.current = Some(1);
        let _ = state.move_selected(1);
        assert_eq!(state.selection(), &[2, 3]);
        assert_eq!(
            state.take_pending_reorder_candidates(),
            Some((vec![(1, 2), (2, 3)], Some(3)))
        );

        // Anchor outside the selection (the swapped neighbour):
        // it is a candidate too, and stays the priority row.
        state.set_selection(&[2]);
        state.selection_anchor = Some(3);
        state.current = Some(2);
        let _ = state.move_selected(1);
        assert_eq!(state.selection(), &[3]);
        assert_eq!(
            state.take_pending_reorder_candidates(),
            Some((vec![(2, 3), (3, 2)], Some(2)))
        );

        // Repeated moves before the tick compose against the
        // order before the first of them.
        state.set_selection(&[3]);
        state.selection_anchor = Some(3);
        state.current = Some(3);
        let _ = state.move_selected(-1);
        let _ = state.move_selected(-1);
        assert_eq!(state.selection(), &[1]);
        assert_eq!(
            state.take_pending_reorder_candidates(),
            Some((vec![(3, 1)], Some(1)))
        );

        // A clamped move at the list edge and a non-continuous
        // selection (error, nothing moves) record nothing.
        state.set_selection(&[0]);
        let _ = state.move_selected(-1);
        assert_eq!(state.take_pending_reorder_candidates(), None);
        state.set_selection(&[0, 2]);
        let _ = state.move_selected(1);
        assert_eq!(state.take_pending_reorder_candidates(), None);
    }

    #[test]
    fn undo_redo_restore_at_list_end_queues_reveal() {
        // Restoring/re-adding rows queued `EnsureVisible` only
        // when the insert point was not the last row (the bulk
        // insert rule), so undoing the delete of the last row —
        // or redoing an append — selected a row that could sit
        // far below the viewport with no reveal.
        let mut state = state_with_commands(&["DELAY : 1", "DELAY : 2", "DELAY : 3"]);
        state.set_selection(&[2]);
        state.delete_selected(false);
        assert_eq!(delay_values(&state), vec![1, 2]);
        let _ = state.take_ensure_visible();
        assert!(state.undo());
        assert_eq!(state.selection(), &[2]);
        assert_eq!(state.take_ensure_visible(), Some(2));

        // Redo of an append re-adds the row at the end.
        let mut added = state_with_commands(&["DELAY : 1", "DELAY : 2"]);
        let _ = added.insert_command("ENDIF");
        assert_eq!(added.selection(), &[2]);
        let _ = added.take_ensure_visible();
        assert!(added.undo());
        let _ = added.take_ensure_visible();
        assert!(added.redo());
        assert_eq!(added.selection(), &[2]);
        assert_eq!(added.take_ensure_visible(), Some(2));

        // Redo of a paste-replace whose pasted row lands on the
        // last row.
        let mut replaced = state_with_commands(&["DELAY : 1", "DELAY : 2", "DELAY : 3"]);
        replaced.set_selection(&[1, 2]);
        replaced.set_clipboard_text("COMMENT : x\n");
        let _ = replaced.paste();
        assert_eq!(replaced.selection(), &[1]);
        let _ = replaced.take_ensure_visible();
        assert!(replaced.undo());
        assert_eq!(replaced.selection(), &[1, 2]);
        let _ = replaced.take_ensure_visible();
        assert!(replaced.redo());
        assert_eq!(replaced.selection(), &[1]);
        assert_eq!(replaced.take_ensure_visible(), Some(1));
    }

    #[test]
    fn undo_of_add_selects_neighbour_at_removal_position() {
        // Removal-only undo (undoing an insert) must not leave an
        // empty selection: the row that slides into the removal
        // position becomes the selection, anchor/focus on it, so
        // the next edit/copy/delete acts on a visible row.
        let mut state = state_with_commands(&["DELAY : 1", "DELAY : 2", "DELAY : 3"]);
        state.set_selection(&[0]);
        state.set_current_index(Some(0));
        let _ = state.insert_command("BREAKPOINT"); // inserted at 1, selected
        assert_eq!(state.selection(), &[1]);
        assert!(state.undo());
        assert_eq!(delay_values(&state), vec![1, 2, 3]);
        assert_eq!(state.selection(), &[1]);
        assert_eq!(state.selection_anchor, Some(1));
        assert_eq!(state.current_index(), Some(1));
        // Redo brings the inserted row back selected (unchanged).
        assert!(state.redo());
        assert_eq!(state.selection(), &[1]);
    }

    #[test]
    fn removal_only_undo_redo_clamps_neighbour_and_handles_empty_list() {
        // Removal at the end clamps the neighbour to the new last
        // row; removing the only row leaves no selection at all.
        let mut state = state_with_commands(&["DELAY : 1", "DELAY : 2"]);
        state.set_clipboard_text("DELAY : 9\n");
        state.set_selection(&[1]);
        state.paste(); // appended after the selection, at index 2
        assert_eq!(delay_values(&state), vec![1, 2, 9]);
        state.set_selection(&[2]);
        state.set_current_index(Some(2));
        assert!(state.undo());
        assert_eq!(delay_values(&state), vec![1, 2]);
        assert_eq!(state.selection(), &[1]);
        assert_eq!(state.selection_anchor, Some(1));
        assert_eq!(state.current_index(), Some(1));

        let mut single = AppState::new();
        let _ = single.insert_command("BREAKPOINT");
        assert_eq!(single.selection(), &[0]);
        assert!(single.undo());
        assert!(single.selection().is_empty());
        assert_eq!(single.selection_anchor, None);
        assert_eq!(single.current_index(), None);
        assert!(single.redo());
        assert_eq!(single.selection(), &[0]);
    }

    #[test]
    fn redo_of_delete_selects_neighbour_at_first_removal_position() {
        // Redoing a non-contiguous delete removes the restored
        // rows again; the neighbour at the first removal position
        // becomes the selection instead of leaving it empty.
        let mut state = state_with_commands(&["DELAY : 1", "DELAY : 2", "DELAY : 3", "DELAY : 4"]);
        state.set_selection(&[0, 2]);
        state.delete_selected(false);
        assert!(state.undo());
        assert_eq!(state.selection(), &[0, 2]);
        assert!(state.redo());
        assert_eq!(delay_values(&state), vec![2, 4]);
        assert_eq!(state.selection(), &[0]);
        assert_eq!(state.selection_anchor, Some(0));
        assert_eq!(state.current_index(), Some(0));
    }

    #[test]
    fn delete_and_cut_select_neighbour_at_first_removal_position() {
        // Direct delete/cut must land where removal-only undo/redo
        // does: the neighbour that slid into the first removal
        // position (clamped to the new last row), anchor/focus on
        // it — not an empty selection the next edit/copy/delete/
        // play-from-cursor silently acts on nothing through.
        // Middle, contiguous.
        let mut state = state_with_commands(&["DELAY : 1", "DELAY : 2", "DELAY : 3", "DELAY : 4"]);
        state.set_selection(&[1, 2]);
        state.set_current_index(Some(2));
        state.delete_selected(false);
        assert_eq!(delay_values(&state), vec![1, 4]);
        assert_eq!(state.selection(), &[1]);
        assert_eq!(state.selection_anchor, Some(1));
        assert_eq!(state.current_index(), Some(1));
        assert!(state.dirty());
        // Undo still restores the deleted rows selected; redo
        // removes them and re-selects the same neighbour.
        assert!(state.undo());
        assert_eq!(state.selection(), &[1, 2]);
        assert!(state.redo());
        assert_eq!(state.selection(), &[1]);

        // Non-contiguous: neighbour at the FIRST removal position.
        let mut state = state_with_commands(&["DELAY : 1", "DELAY : 2", "DELAY : 3", "DELAY : 4"]);
        state.set_selection(&[0, 2]);
        state.delete_selected(false);
        assert_eq!(delay_values(&state), vec![2, 4]);
        assert_eq!(state.selection(), &[0]);
        assert_eq!(state.selection_anchor, Some(0));
        assert_eq!(state.current_index(), Some(0));

        // Deleting through the end clamps to the new last row.
        let mut state = state_with_commands(&["DELAY : 1", "DELAY : 2", "DELAY : 3"]);
        state.set_selection(&[1, 2]);
        state.cut();
        assert_eq!(delay_values(&state), vec![1]);
        assert_eq!(state.selection(), &[0]);
        assert_eq!(state.selection_anchor, Some(0));
        assert_eq!(state.current_index(), Some(0));

        // Deleting everything leaves no selection/anchor/focus.
        let mut state = state_with_commands(&["DELAY : 1", "DELAY : 2"]);
        state.set_selection(&[0, 1]);
        state.set_current_index(Some(1));
        state.delete_selected(false);
        assert!(state.collection().is_empty());
        assert!(state.selection().is_empty());
        assert_eq!(state.selection_anchor, None);
        assert_eq!(state.current_index(), None);
    }

    #[test]
    fn removal_only_undo_keeps_surviving_selection_and_refills_focus() {
        // When part of the selection survives a removal-only undo,
        // it stays selected (no neighbour override); only the
        // anchor/focus lost with the removed row are re-pointed at
        // the first surviving selected row.
        let mut state = state_with_commands(&["DELAY : 1", "DELAY : 2", "DELAY : 3"]);
        let _ = state.insert_command("BREAKPOINT"); // appended at 3
        state.set_selection(&[0, 3]);
        state.set_current_index(Some(3));
        assert!(state.undo());
        assert_eq!(delay_values(&state), vec![1, 2, 3]);
        assert_eq!(state.selection(), &[0]);
        assert_eq!(state.current_index(), Some(0));
        // The removed index is recorded for the shell tick's
        // reveal: a surviving selection shifted up by the
        // removal can slide above the viewport, and only the
        // tick knows the live scroll offset to judge whether
        // the removal itself hid it. Consumed once.
        assert_eq!(state.take_pending_removal_positions(), Some(vec![3]));
        assert_eq!(state.take_pending_removal_positions(), None);
        // A rebuilt list (New/open) drops recorded positions —
        // they index the old document.
        assert!(state.redo());
        assert!(state.undo());
        state.new_macro();
        assert_eq!(state.take_pending_removal_positions(), None);
    }

    #[test]
    fn undo_delete_restores_selection_on_readded_rows() {
        // Undo re-selects exactly the restored rows (the selection
        // the delete removed), so the next edit/copy/delete acts on
        // what just came back — not on a survivor the user happened
        // to click after the delete, and not on nothing.
        let mut state = state_with_commands(&["DELAY : 1", "DELAY : 2", "DELAY : 3"]);
        state.set_selection(&[0, 2]);
        state.delete_selected(false);
        // Direct delete selects the neighbour survivor; undo still
        // lands the selection on the restored rows at their
        // original (non-contiguous) indices, anchor/focus first.
        assert_eq!(state.selection(), &[0]);
        assert!(state.undo());
        assert_eq!(state.selection(), &[0, 2]);
        assert_eq!(state.selection_anchor, Some(0));
        assert_eq!(state.current_index(), Some(0));
        // Redo re-deletes the restored rows: removal-only, so the
        // neighbour at the first removal position (the survivor,
        // now the only row) becomes the selection — anchor/focus
        // on it, no stale index past the shrunken list.
        assert!(state.redo());
        assert_eq!(state.selection(), &[0]);
        assert_eq!(state.selection_anchor, Some(0));
        assert_eq!(state.current_index(), Some(0));
        // Undoing again re-selects the restored rows again.
        assert!(state.undo());
        assert_eq!(state.selection(), &[0, 2]);
    }

    #[test]
    fn undo_delete_at_end_of_list_reselects_last_row() {
        // Restoring the last row: the re-selection must be the
        // in-bounds last index, not a stale pre-delete index.
        let mut state = state_with_commands(&["DELAY : 1", "DELAY : 2", "DELAY : 3"]);
        state.set_selection(&[2]);
        state.delete_selected(false);
        // Neighbour clamps to the new last row.
        assert_eq!(state.selection(), &[1]);
        assert!(state.undo());
        assert_eq!(state.selection(), &[2]);
        assert_eq!(state.selection_anchor, Some(2));
        assert_eq!(state.current_index(), Some(2));
    }

    #[test]
    fn redo_of_add_reselects_readded_rows() {
        // The redo direction of the same rule: rows an undo/redo
        // brings back are the selection afterwards.
        let mut state = state_with_commands(&["DELAY : 1", "DELAY : 2", "DELAY : 3"]);
        let _ = state.insert_command("ENDIF"); // appended at 3, selected
        assert_eq!(state.selection(), &[3]);
        // Undo removes the appended row: removal-only, so the
        // neighbour clamps to the new last row.
        assert!(state.undo());
        assert_eq!(state.selection(), &[2]);
        assert_eq!(state.selection_anchor, Some(2));
        assert_eq!(state.current_index(), Some(2));
        assert!(state.redo());
        assert_eq!(state.selection(), &[3]);
        assert_eq!(state.selection_anchor, Some(3));
        assert_eq!(state.current_index(), Some(3));
    }

    #[test]
    fn undo_delete_noncontiguous_restores_if_else_structure() {
        // Deleting only the IF and END IF rows (non-contiguous
        // selection) leaves a stray ELSE; undo must restore each row
        // at its original index, not re-insert both as one block at
        // the first deleted index (which would strand the ELSE
        // outside the IF and silently change which branch plays).
        let mut state = state_with_commands(&[
            "IF MESSAGE : q",
            "COMMENT : then",
            "ELSE",
            "COMMENT : otherwise",
            "ENDIF",
            "COMMENT : tail",
        ]);
        state.set_selection(&[0, 4]);
        state.delete_selected(false);
        assert_eq!(names(&state), vec!["COMMENT", "ELSE", "COMMENT", "COMMENT"]);
        assert!(state.undo());
        assert_eq!(
            names(&state),
            vec![
                "IF MESSAGE",
                "COMMENT",
                "ELSE",
                "COMMENT",
                "END IF",
                "COMMENT"
            ]
        );
        // Redo deletes exactly the restored IF/END IF rows again.
        assert!(state.redo());
        assert_eq!(names(&state), vec!["COMMENT", "ELSE", "COMMENT", "COMMENT"]);
        // And a second undo still restores the exact structure.
        assert!(state.undo());
        assert_eq!(
            names(&state),
            vec![
                "IF MESSAGE",
                "COMMENT",
                "ELSE",
                "COMMENT",
                "END IF",
                "COMMENT"
            ]
        );
    }

    #[test]
    fn undo_cut_noncontiguous_restores_original_positions() {
        // Cut shares the delete path: undoing a cut of
        // non-contiguous rows restores each at its original
        // index, and redo removes exactly those rows again.
        let mut state = state_with_commands(&[
            "COMMENT : a",
            "DELAY : 1",
            "COMMENT : b",
            "DELAY : 2",
            "COMMENT : c",
        ]);
        state.set_selection(&[1, 3]);
        state.cut();
        assert_eq!(names(&state), vec!["COMMENT", "COMMENT", "COMMENT"]);
        assert!(state.undo());
        assert_eq!(
            names(&state),
            vec!["COMMENT", "DELAY", "COMMENT", "DELAY", "COMMENT"]
        );
        // The cut rows come back selected, as they were pre-cut.
        assert_eq!(state.selection(), &[1, 3]);
        // Redo removes them again: the neighbour at the first
        // removal position becomes the selection.
        assert!(state.redo());
        assert_eq!(state.selection(), &[1]);
        assert_eq!(state.selection_anchor, Some(1));
        assert_eq!(state.current_index(), Some(1));
        assert_eq!(names(&state), vec!["COMMENT", "COMMENT", "COMMENT"]);
    }

    #[test]
    fn import_insert_shifts_surviving_selection() {
        // `BulkAddCommands` keeps pre-existing ListViewItems — a
        // selection at/past the insert point shifts by the added count.
        let dir = std::env::temp_dir().join(format!("or-import-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("imp.mcr");
        std::fs::write(&path, "DELAY : 9\nDELAY : 8\n").unwrap();
        let mut state = state_with_commands(&["DELAY : 1", "DELAY : 2", "DELAY : 3"]);
        state.set_selection(&[1]);
        let outcome = state.import_file(&path);
        assert!(matches!(outcome, FileOutcome::Loaded { count: 2 }));
        // Insert lands after sel[0]=1 -> new rows at 2,3; row 1 stays put.
        assert_eq!(state.selection(), &[1]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn undo_of_add_preserves_shifted_selection() {
        // Undo-of-add = `DeleteAt`: survivors keep selection/focus.
        let mut state = state_with_commands(&["DELAY : 1", "DELAY : 2", "DELAY : 3"]);
        let _ = state.insert_command("ENDIF"); // non-editable -> appended at 3
                                               // Insert selects the new row; move selection to a survivor.
        state.set_selection(&[2]);
        assert_eq!(names(&state).len(), 4);
        assert!(state.undo());
        assert_eq!(names(&state).len(), 3);
        // The selected row 2 was untouched by the remove at index 3.
        assert_eq!(state.selection(), &[2]);
    }

    #[test]
    fn reorder_drag_self_drop_is_noop() {
        let mut state = state_with_commands(&["DELAY : 1", "DELAY : 2", "DELAY : 3"]);
        state.set_selection(&[1]);
        state.reorder_drag(1, false);
        state.reorder_drag(1, true);
        state.reorder_drag(-1, false);
        let delays: Vec<i32> = state
            .collection()
            .commands()
            .iter()
            .map(|c| c.lock().unwrap().delay_milliseconds().unwrap())
            .collect();
        assert_eq!(delays, vec![1, 2, 3]);
        assert_eq!(state.selection(), &[1]);
        // C# quirk: `Index == -1` + stale `AppearsAfterItem` bumps num to
        // 0 BEFORE the -1 check — the drop proceeds at the top.
        state.reorder_drag(-1, true);
        let delays: Vec<i32> = state
            .collection()
            .commands()
            .iter()
            .map(|c| c.lock().unwrap().delay_milliseconds().unwrap())
            .collect();
        assert_eq!(delays, vec![2, 1, 3]);
    }

    // ---------- `ListViewItem.IndentCount` staleness (W2-M3) ---------------
    //
    // C# keeps `IndentCount` as per-item state: `RedrawListViewIndent`
    // runs only from BulkAddCommands/DeleteSelected/DeleteAt and
    // (flow commands only) AddNewCommandToList. Drag-drop clones carry
    // the value; MoveSelected re-`Insert`s the neighbour with
    // `IndentCount = 0`; neither op redraws — so indents go STALE.

    /// Row `indent` values as `rows_from_collection` publishes them —
    /// the stored (possibly stale) `ListViewItem.IndentCount`s.
    fn indents(state: &AppState) -> Vec<i32> {
        crate::command_list::rows_from_collection(state.collection())
            .iter()
            .map(|r| r.indent)
            .collect()
    }

    #[test]
    fn move_selected_keeps_stale_indents_and_resets_neighbour_to_zero() {
        // [COMMENT, IF, COMMENT, END IF] — structural indents [0,0,1,0].
        let mut state = state_with_commands(&[
            "COMMENT : top",
            "IF MESSAGE : q",
            "COMMENT : inner",
            "ENDIF",
        ]);
        assert_eq!(indents(&state), vec![0, 0, 1, 0]);
        // Move the top COMMENT down: the IF becomes the swapped
        // neighbour — C# re-`Insert`s it as a NEW ListViewItem, so its
        // IndentCount resets to 0 (it was already 0 — no visible change),
        // and NO redraw runs: the moved COMMENT keeps its stale 0 even
        // though it now sits inside the IF (structural would be 1).
        state.set_selection(&[0]);
        state.set_current_index(Some(0));
        let _ = state.move_selected(1);
        assert_eq!(
            names(&state),
            vec!["IF MESSAGE", "COMMENT", "COMMENT", "END IF"]
        );
        // Stale: row 1 (COMMENT inside IF) shows 0, not the structural 1.
        assert_eq!(indents(&state), vec![0, 0, 1, 0]);
        // A second refresh must NOT "heal" it — the value is stored
        // ListViewItem state, not recomputed per paint.
        assert_eq!(indents(&state), vec![0, 0, 1, 0]);
    }

    #[test]
    fn reorder_drag_carries_indent_with_the_row() {
        // [IF, COMMENT(inner,1), END IF, COMMENT(tail)] — [0,1,0,0].
        let mut state = state_with_commands(&[
            "IF MESSAGE : q",
            "COMMENT : inner",
            "ENDIF",
            "COMMENT : tail",
        ]);
        assert_eq!(indents(&state), vec![0, 1, 0, 0]);
        // Drag the inner COMMENT to the end: the clone carries
        // IndentCount 1 with it — stale, since it now sits outside the IF
        // (structural would be 0).
        state.set_selection(&[1]);
        state.reorder_drag(3, true);
        assert_eq!(
            names(&state),
            vec!["IF MESSAGE", "END IF", "COMMENT", "COMMENT"]
        );
        assert_eq!(indents(&state), vec![0, 0, 0, 1]);
    }

    #[test]
    fn delete_selected_redraws_indents_from_first_removed_index() {
        // Build the stale state from the move test, then delete: C#
        // DeleteSelected -> RedrawListViewIndent(sel[0]) recomputes the
        // tail — staleness BEFORE the index survives, after it is
        // overwritten by the (quirky) recompute.
        let mut state = state_with_commands(&[
            "COMMENT : top",
            "IF MESSAGE : q",
            "COMMENT : inner",
            "ENDIF",
        ]);
        state.set_selection(&[0]);
        state.set_current_index(Some(0));
        let _ = state.move_selected(1);
        assert_eq!(indents(&state), vec![0, 0, 1, 0]); // stale row 1
                                                       // Delete the stale COMMENT (now row 1): [IF, COMMENT, END IF].
                                                       // C# seeds `num` from `Items[startFrom-1].IndentCount` — the IF
                                                       // row's stored 0, NOT its opened level — so the tail recomputes
                                                       // to all zeros (verbatim quirk: the redraw loses the nesting).
        state.set_selection(&[1]);
        state.delete_selected(false);
        assert_eq!(names(&state), vec!["IF MESSAGE", "COMMENT", "END IF"]);
        assert_eq!(indents(&state), vec![0, 0, 0]);
    }

    #[test]
    fn insert_with_no_focus_forces_indent_zero_like_csharp() {
        // `AddNewCommandToList`: `num < 1` (FocusedItem == null) ->
        // `IndentCount = 0` unconditionally — even inside an IF — and a
        // non-flow command triggers NO redraw, so the 0 sticks.
        let mut state = state_with_commands(&["IF MESSAGE : q", "COMMENT : inner"]);
        assert_eq!(indents(&state), vec![0, 1]);
        // current is None (nothing focused) -> num = -1 -> append at
        // end with IndentCount 0.
        assert!(state.current_index().is_none());
        let _ = state.insert_command("BREAKPOINT"); // non-editable -> immediate OK
        assert_eq!(names(&state), vec!["IF MESSAGE", "COMMENT", "BREAKPOINT"]);
        assert_eq!(indents(&state), vec![0, 1, 0]); // NOT the structural 1
    }

    #[test]
    fn insert_after_flow_command_uses_stored_prev_indent() {
        // C# rule: prev item is IF/REPEAT/END IF/END REPEAT ->
        // `IndentCount = prev.IndentCount + 1` — the STORED value, so a
        // stale prev propagates the staleness into the new row.
        let mut state = state_with_commands(&[
            "COMMENT : top",
            "IF MESSAGE : q",
            "COMMENT : inner",
            "ENDIF",
        ]);
        state.set_selection(&[0]);
        state.set_current_index(Some(0));
        let _ = state.move_selected(1);
        // [IF, COMMENT(stale 0), COMMENT(1), END IF] — focus the IF.
        assert_eq!(indents(&state), vec![0, 0, 1, 0]);
        state.set_current_index(Some(0));
        // Insert a non-editable BREAKPOINT after the IF: prev = IF
        // (flow, stored 0) -> new row gets 0 + 1 = 1, no redraw.
        let _ = state.insert_command("BREAKPOINT");
        assert_eq!(
            names(&state),
            vec!["IF MESSAGE", "BREAKPOINT", "COMMENT", "COMMENT", "END IF"]
        );
        assert_eq!(indents(&state), vec![0, 1, 0, 1, 0]);
    }

    #[test]
    fn cut_copy_paste_roundtrip() {
        let mut state = state_with_commands(&["DELAY : 100", "COMMENT : hi"]);
        state.set_selection(&[0]);
        state.copy();
        assert!(state.clipboard_text().contains("DELAY : 100"));
        // Paste appends after selection.
        let mut other = AppState::new();
        other.set_clipboard_text(state.clipboard_text().to_string());
        other.paste();
        assert_eq!(names(&other), vec!["DELAY"]);
        // Cut removes + copies.
        state.set_selection(&[0]);
        state.cut();
        assert_eq!(names(&state), vec!["COMMENT"]);
        // Undo the delete.
        assert!(state.undo());
        assert_eq!(names(&state), vec!["DELAY", "COMMENT"]);
    }

    #[test]
    fn copy_cut_paste_restores_rows_whose_line_spans_clipboard_lines() {
        // A PLAY MACRO filename may contain a newline (a legal
        // filename picked from disk); its `to_line()` writes it
        // raw, so the clipboard text gains a line. Pasting that
        // text back by re-parsing truncates the filename and
        // invents a BREAKPOINT row — cut+paste silently corrupts
        // the macro. Paste of this app's own copy must restore
        // the exact copied rows.
        use openrecorder_engine::command::{EditDialogFields, PlayMacroDialogFields};
        let mut state = state_with_commands(&["ELSE", "PLAY MACRO : a.mcr", "COMMENT : x"]);
        let cmd = state.collection().get(1).cloned().unwrap();
        cmd.lock()
            .unwrap()
            .apply_edit_dialog_fields(&EditDialogFields::PlayMacro(PlayMacroDialogFields {
                filename: "a\nBREAKPOINT".to_string(),
            }));
        let lines = |state: &AppState| -> Vec<String> {
            state
                .collection()
                .commands()
                .iter()
                .map(|c| c.lock().unwrap().to_line())
                .collect()
        };
        state.set_selection(&[0, 1]);
        state.cut();
        assert_eq!(lines(&state), vec!["COMMENT : x".to_string()]);
        state.set_selection(&[0]);
        state.paste();
        assert_eq!(
            lines(&state),
            vec![
                "COMMENT : x".to_string(),
                "ELSE".to_string(),
                "PLAY MACRO : a\nBREAKPOINT".to_string(),
            ],
            "paste must restore the exact cut rows, not re-parse their text"
        );
        // A second paste inserts fresh rows again (no aliasing of
        // the first paste), and editing a pasted row does not
        // rewrite the next paste.
        let pasted = state.collection().get(2).cloned().unwrap();
        pasted
            .lock()
            .unwrap()
            .apply_edit_dialog_fields(&EditDialogFields::PlayMacro(PlayMacroDialogFields {
                filename: "b.mcr".to_string(),
            }));
        state.set_selection(&[2]);
        state.paste();
        assert_eq!(state.collection().len(), 5);
        assert_eq!(lines(&state)[4], "PLAY MACRO : a\nBREAKPOINT");
        // Clipboard text replaced from outside (here via the test
        // seam) parses as text again, not as the remembered rows.
        state.set_clipboard_text("COMMENT : external\n");
        state.set_selection(&[4]);
        state.paste();
        assert_eq!(lines(&state)[5], "COMMENT : external");
    }

    #[test]
    fn contended_clipboard_copy_preserves_old_text_and_cut_keeps_rows() {
        // Another process keeps the clipboard open: SetClipboardValue's
        // contention gate returns without writing. Copy must not wipe
        // the previous clipboard (no pre-clear), and Cut must not
        // delete rows whose copy never landed — paste reads the OS
        // clipboard, so the rows would be nowhere pasteable.
        use openrecorder_engine::PlatformHost;
        struct ContendedHost {
            text: Mutex<String>,
        }
        impl PlatformHost for ContendedHost {
            fn clipboard_get_text(&self) -> Option<String> {
                Some(self.text.lock().unwrap().clone())
            }
            fn clipboard_set_text(&self, text: &str) {
                *self.text.lock().unwrap() = text.to_string();
            }
            fn clipboard_clear(&self) {
                self.text.lock().unwrap().clear();
            }
            fn clipboard_wait_for_free(&self) -> bool {
                false
            }
        }
        let host = Arc::new(ContendedHost {
            text: Mutex::new("previous clipboard".to_string()),
        });
        let mut state = state_with_commands(&["DELAY : 100", "COMMENT : hi"]);
        state.set_clipboard_host(host.clone());
        state.set_selection(&[0]);
        assert!(!state.copy(), "contended copy must report not landed");
        assert_eq!(
            host.clipboard_get_text().as_deref(),
            Some("previous clipboard")
        );
        assert!(state.clipboard_text().is_empty());
        state.cut();
        assert_eq!(names(&state), vec!["DELAY", "COMMENT"], "cut keeps rows");
        assert_eq!(
            host.clipboard_get_text().as_deref(),
            Some("previous clipboard")
        );
    }

    #[test]
    fn failed_copy_and_cut_notify_instead_of_silent_noop() {
        // A copy that never lands (another process holds the
        // clipboard) used to return `Handled` silently: the user
        // then pasted the PREVIOUS clipboard contents elsewhere
        // believing the rows were copied, and a failed cut looked
        // like a dead command. Both must tell the user, like a
        // paste abort does; a copy/cut with no selection stays a
        // silent no-op, and a landed copy stays `Handled`.
        use openrecorder_engine::PlatformHost;
        struct ContendedHost {
            text: Mutex<String>,
        }
        impl PlatformHost for ContendedHost {
            fn clipboard_get_text(&self) -> Option<String> {
                Some(self.text.lock().unwrap().clone())
            }
            fn clipboard_set_text(&self, text: &str) {
                *self.text.lock().unwrap() = text.to_string();
            }
            fn clipboard_wait_for_free(&self) -> bool {
                false
            }
        }
        let host = Arc::new(ContendedHost {
            text: Mutex::new("previous clipboard".to_string()),
        });
        let mut state = state_with_commands(&["DELAY : 100", "COMMENT : hi"]);
        state.set_clipboard_host(host.clone());
        state.set_selection(&[0]);
        match state.menu_action("edit.copy") {
            MenuOutcome::Notify(msg) => {
                assert!(msg.text.contains("not copied"), "msg: {}", msg.text);
                assert_eq!(msg.title.as_deref(), Some("Copy"));
            }
            _ => panic!("failed copy must notify the user"),
        }
        match state.menu_action("edit.cut") {
            MenuOutcome::Notify(msg) => {
                assert!(msg.text.contains("not cut"), "msg: {}", msg.text);
                assert_eq!(msg.title.as_deref(), Some("Cut"));
            }
            _ => panic!("failed cut must notify the user"),
        }
        assert_eq!(names(&state), vec!["DELAY", "COMMENT"], "cut keeps rows");
        assert_eq!(
            host.clipboard_get_text().as_deref(),
            Some("previous clipboard")
        );
        // No selection: still a silent no-op, no dialog.
        state.set_selection(&[]);
        assert!(matches!(
            state.menu_action("edit.copy"),
            MenuOutcome::Handled
        ));
        assert!(matches!(
            state.menu_action("edit.cut"),
            MenuOutcome::Handled
        ));
        // Landed copy/cut: Handled, no dialog.
        let mut ok = state_with_commands(&["DELAY : 100", "COMMENT : hi"]);
        ok.set_selection(&[0]);
        assert!(matches!(ok.menu_action("edit.copy"), MenuOutcome::Handled));
        assert!(matches!(ok.menu_action("edit.cut"), MenuOutcome::Handled));
        assert_eq!(names(&ok), vec!["COMMENT"]);
    }

    #[test]
    fn clipboard_copy_landed_only_forgives_the_tail() {
        // Interior differences are real mismatches: a dropped or
        // added blank line between rows, a missing row, or a
        // changed payload must not be forgiven by the trailing
        // line-break tolerance.
        assert!(clipboard_copy_landed("A\r\nB\r\n", "A\r\nB\r\n"));
        assert!(clipboard_copy_landed("A\nB", "A\r\nB\r\n"));
        assert!(!clipboard_copy_landed("A\r\n\r\nB\r\n", "A\r\nB\r\n"));
        assert!(!clipboard_copy_landed("A\r\n", "A\r\nB\r\n"));
        assert!(!clipboard_copy_landed("A\r\nC\r\n", "A\r\nB\r\n"));
        assert!(!clipboard_copy_landed("", "A\r\n"));
        // Owner rewrites paste inserts identically from: a leading
        // BOM, trailing whitespace-only lines (paste skips them),
        // and a run of trailing NUL terminators.
        assert!(clipboard_copy_landed("\u{feff}A\r\nB\r\n", "A\r\nB\r\n"));
        assert!(clipboard_copy_landed("A\r\nB\r\n \t\r\n", "A\r\nB\r\n"));
        assert!(clipboard_copy_landed("A\r\nB\r\n\0\0", "A\r\nB\r\n"));
        // …but an interior whitespace-only line, trailing space on
        // a content line, and a payload-significant trailing space
        // the manager trimmed are still real mismatches.
        assert!(!clipboard_copy_landed("A\r\n \r\nB\r\n", "A\r\nB\r\n"));
        assert!(!clipboard_copy_landed("A \r\n", "A\r\n"));
        assert!(!clipboard_copy_landed("LABEL :\r\n", "LABEL : \r\n"));
    }

    #[test]
    fn copy_read_back_tolerates_owner_rewrites() {
        // A clipboard manager/owner that takes over the selection
        // may re-serve the same command lines with different line
        // endings, the final line break trimmed (or extra blank
        // lines appended), or a trailing NUL. Paste inserts the
        // same rows from all of these, so copy must report landed
        // (and cut must delete) instead of a false negative.
        use openrecorder_engine::PlatformHost;
        struct RewriteHost {
            text: Mutex<String>,
            rewrite: fn(&str) -> String,
        }
        impl PlatformHost for RewriteHost {
            fn clipboard_get_text(&self) -> Option<String> {
                Some(self.text.lock().unwrap().clone())
            }
            fn clipboard_set_text(&self, text: &str) {
                *self.text.lock().unwrap() = (self.rewrite)(text);
            }
        }
        let rewrites: [fn(&str) -> String; 6] = [
            // CRLF normalized to LF (the pre-existing tolerance).
            |t| t.replace("\r\n", "\n"),
            // CRLF normalized to lone CR.
            |t| t.replace("\r\n", "\r"),
            // Final line break trimmed by the manager.
            |t| t.trim_end_matches("\r\n").to_string(),
            // Extra blank lines + NUL terminator appended.
            |t| format!("{t}\r\n\0"),
            // Stored/restored as a UTF-8 file: leading BOM added.
            |t| format!("\u{feff}{t}"),
            // Trailing whitespace-only line + NUL run appended.
            |t| format!("{t} \t\r\n\0\0"),
        ];
        for rewrite in rewrites {
            let host = Arc::new(RewriteHost {
                text: Mutex::new(String::new()),
                rewrite,
            });
            let mut state = state_with_commands(&["DELAY : 100", "COMMENT : hi"]);
            state.set_clipboard_host(host);
            state.set_selection(&[0, 1]);
            assert!(state.copy(), "rewritten read-back must count as landed");
            assert!(state.clipboard_text().contains("DELAY : 100"));
            state.cut();
            assert!(names(&state).is_empty(), "cut deletes after landed copy");
        }
    }

    #[test]
    fn copy_read_back_waits_out_ownership_handover() {
        // X11/Wayland ownership transfer is asynchronous: reads
        // landing during a manager takeover (or the serve-helper
        // re-owning) can see empty/unreadable/previous text even
        // though the copy landed. The bounded re-read poll must
        // absorb that instead of reporting a failed copy.
        use openrecorder_engine::PlatformHost;
        struct HandoverHost {
            text: Mutex<String>,
            stale_reads: Mutex<usize>,
        }
        impl PlatformHost for HandoverHost {
            fn clipboard_get_text(&self) -> Option<String> {
                let mut stale = self.stale_reads.lock().unwrap();
                if *stale > 0 {
                    *stale -= 1;
                    return match *stale {
                        2 => Some(String::new()),
                        1 => None,
                        _ => Some("previous clipboard".to_string()),
                    };
                }
                Some(self.text.lock().unwrap().clone())
            }
            fn clipboard_set_text(&self, text: &str) {
                *self.text.lock().unwrap() = text.to_string();
                *self.stale_reads.lock().unwrap() = 3;
            }
        }
        let host = Arc::new(HandoverHost {
            text: Mutex::new("previous clipboard".to_string()),
            stale_reads: Mutex::new(0),
        });
        let mut state = state_with_commands(&["DELAY : 100", "COMMENT : hi"]);
        state.set_clipboard_host(host);
        state.set_selection(&[0]);
        assert!(state.copy(), "copy landed once handover settled");
        state.cut();
        assert_eq!(names(&state), vec!["COMMENT"], "cut deletes the row");
    }

    #[test]
    fn copy_read_back_still_rejects_real_mismatches() {
        // True negatives must stay negative after the poll budget:
        // (a) another app overwrote the clipboard after our write
        // — paste would insert its text, not the rows;
        // (b) a manager trimmed payload-significant trailing
        // whitespace (`LABEL : ` -> `LABEL :`, unparseable).
        use openrecorder_engine::PlatformHost;
        struct FixedHost {
            text: Mutex<String>,
        }
        impl PlatformHost for FixedHost {
            fn clipboard_get_text(&self) -> Option<String> {
                Some(self.text.lock().unwrap().clone())
            }
            fn clipboard_set_text(&self, _text: &str) {}
        }
        for served in ["other app text\r\n", "LABEL :\r\n"] {
            let host = Arc::new(FixedHost {
                text: Mutex::new(served.to_string()),
            });
            let mut state = state_with_commands(&["LABEL : ", "COMMENT : hi"]);
            state.set_clipboard_host(host);
            state.set_selection(&[0]);
            assert!(!state.copy(), "served {served:?} is not the copy");
            assert!(state.clipboard_text().is_empty());
            state.cut();
            assert_eq!(
                names(&state),
                vec!["LABEL", "COMMENT"],
                "cut keeps rows when the copy did not land"
            );
        }
    }

    #[test]
    fn paste_skips_unknown_lines_and_aborts_on_throw() {
        // `CreateFromCommandString` returns null for unknown commands
        // (line skipped) but throws for malformed known ones (whole paste
        // aborted by the outer catch).
        let mut state = AppState::new();
        state.set_clipboard_text("DELAY : 100\nBOGUS LINE\nCOMMENT : ok");
        state.paste();
        assert_eq!(names(&state), vec!["DELAY", "COMMENT"]);

        let mut bad = AppState::new();
        bad.set_clipboard_text("DELAY : 100\nLABEL\nCOMMENT : x");
        bad.paste();
        assert!(names(&bad).is_empty());
    }

    #[test]
    fn paste_of_non_macro_text_keeps_multi_selection() {
        // Clipboard text with no parseable command lines (plain text
        // copied from another app) must be a no-op: the multi-selection
        // replace path used to delete the selected rows and insert
        // nothing, and even a single/no selection paste marked the
        // document dirty and logged an empty undo entry.
        let mut state = state_with_commands(&["DELAY : 1", "DELAY : 2", "DELAY : 3"]);
        state.set_selection(&[0, 2]);
        let dirty_before = state.dirty();
        state.set_clipboard_text("hello\nworld\r\n");
        state.paste();
        assert_eq!(
            state.collection().to_lines(),
            "DELAY : 1\nDELAY : 2\nDELAY : 3\n"
        );
        assert_eq!(state.selection(), &[0, 2]);
        assert_eq!(state.dirty(), dirty_before);
        assert!(!state.undo_engine().undo_enabled());

        // Whitespace-only clipboard into an empty macro: still a
        // no-op, no dirty flag, no undo entry.
        let mut empty = AppState::new();
        empty.set_clipboard_text("  \r\n\t\n");
        empty.paste();
        assert!(names(&empty).is_empty());
        assert!(!empty.dirty());
        assert!(!empty.undo_engine().undo_enabled());
    }

    #[test]
    fn paste_tolerates_leading_bom_and_trailing_nuls() {
        // The read-back verify counts a BOM-prefixed / NUL-terminated
        // clipboard as landed (see `clipboard_copy_landed`), so paste
        // must insert the same rows from that text — otherwise cut
        // could delete rows paste cannot bring back.
        let mut state = AppState::new();
        state.set_clipboard_text("\u{feff}DELAY : 100\r\nCOMMENT : hi\r\n\0\0");
        state.paste();
        assert_eq!(names(&state), vec!["DELAY", "COMMENT"]);
    }

    #[test]
    fn paste_tolerates_lone_cr_and_mixed_line_endings() {
        // The copy read-back verify counts a manager rewriting CRLF
        // to lone CR as landed (and cut then deletes the rows), so
        // paste must insert the same rows from CR-separated text.
        // Splitting on '\n' only merged CR-separated rows into one
        // segment: a leading COMMENT swallowed the rest as payload,
        // a leading DELAY failed to parse and aborted the paste.
        let mut state = AppState::new();
        state.set_clipboard_text("COMMENT : hi\rDELAY : 100\rLABEL : \r");
        state.paste();
        assert_eq!(
            state.collection().to_lines(),
            "COMMENT : hi\nDELAY : 100\nLABEL : \n"
        );
        // Mixed endings and blank segments between them behave the
        // same as the CRLF/LF forms.
        let mut mixed = AppState::new();
        mixed.set_clipboard_text("\r\nDELAY : 1\r\rCOMMENT : x\nDELAY : 2\r\n");
        mixed.paste();
        assert_eq!(
            mixed.collection().to_lines(),
            "DELAY : 1\nCOMMENT : x\nDELAY : 2\n"
        );
    }

    #[test]
    fn paste_over_command_cap_aborts_whole_and_keeps_selection() {
        // Pasted text gets the file parse's command bound
        // (`MAX_PARSED_COMMANDS`): past it the paste aborts whole
        // like a parse exception — no partial insert, and the
        // multi-selection replace delete never runs.
        let mut state = state_with_commands(&["DELAY : 1", "DELAY : 2", "DELAY : 3"]);
        state.set_selection(&[0, 2]);
        state.set_clipboard_text("COMMENT : a\nCOMMENT : b\nCOMMENT : c\n");
        state.paste_capped(2, usize::MAX);
        assert_eq!(
            state.collection().to_lines(),
            "DELAY : 1\nDELAY : 2\nDELAY : 3\n"
        );
        assert_eq!(state.selection(), &[0, 2]);
        assert!(!state.undo_engine().undo_enabled());
        // Exactly at the cap still pastes.
        state.set_clipboard_text("COMMENT : a\nCOMMENT : b\n");
        state.paste_capped(2, usize::MAX);
        assert_eq!(
            state.collection().to_lines(),
            "COMMENT : a\nCOMMENT : b\nDELAY : 2\n"
        );
    }

    #[test]
    fn paste_parse_abort_notifies_and_keeps_document() {
        // A malformed known command aborts the whole paste; the user
        // must see why instead of a silent no-op, and the document,
        // selection and undo stack stay untouched.
        let mut state = state_with_commands(&["DELAY : 1", "DELAY : 2", "DELAY : 3"]);
        state.set_selection(&[0, 2]);
        state.set_clipboard_text("COMMENT : ok\nLABEL\nCOMMENT : x");
        let outcome = state.paste();
        match outcome {
            MenuOutcome::Notify(msg) => {
                assert!(msg.text.contains("line 2"), "msg: {}", msg.text);
                assert!(msg.text.contains("Nothing was pasted"), "msg: {}", msg.text);
            }
            _ => panic!("paste abort must notify the user"),
        }
        assert_eq!(
            state.collection().to_lines(),
            "DELAY : 1\nDELAY : 2\nDELAY : 3\n"
        );
        assert_eq!(state.selection(), &[0, 2]);
        assert!(!state.undo_engine().undo_enabled());
    }

    #[test]
    fn paste_over_command_cap_notifies() {
        let mut state = state_with_commands(&["DELAY : 1"]);
        state.set_clipboard_text("COMMENT : a\nCOMMENT : b\nCOMMENT : c\n");
        match state.paste_capped(2, usize::MAX) {
            MenuOutcome::Notify(msg) => {
                assert!(msg.text.contains("Nothing was pasted"), "msg: {}", msg.text);
            }
            _ => panic!("over-cap paste must notify the user"),
        }
        assert_eq!(state.collection().to_lines(), "DELAY : 1\n");
        assert!(!state.undo_engine().undo_enabled());
    }

    #[test]
    fn paste_over_byte_cap_aborts_and_notifies() {
        // The command cap alone does not bound a single giant line:
        // pasted text also gets the file reader's byte cap
        // (`MAX_MACRO_FILE_BYTES` in production), checked before
        // any parsing. Over it the paste aborts whole, tells the
        // user, and leaves document/selection/undo untouched;
        // exactly at the cap still pastes.
        let mut state = state_with_commands(&["DELAY : 1", "DELAY : 2", "DELAY : 3"]);
        state.set_selection(&[0, 2]);
        let giant = format!("COMMENT : {}\n", "x".repeat(64));
        state.set_clipboard_text(giant.clone());
        match state.paste_capped(usize::MAX, 32) {
            MenuOutcome::Notify(msg) => {
                assert!(msg.text.contains("too large"), "msg: {}", msg.text);
                assert!(msg.text.contains("Nothing was pasted"), "msg: {}", msg.text);
            }
            _ => panic!("over-byte-cap paste must notify the user"),
        }
        assert_eq!(
            state.collection().to_lines(),
            "DELAY : 1\nDELAY : 2\nDELAY : 3\n"
        );
        assert_eq!(state.selection(), &[0, 2]);
        assert!(!state.undo_engine().undo_enabled());
        // Exactly at the byte cap pastes (here over the
        // multi-selection, replacing it).
        let at_cap = giant.len();
        match state.paste_capped(usize::MAX, at_cap) {
            MenuOutcome::Handled => {}
            _ => panic!("paste exactly at the byte cap must proceed"),
        }
        assert_eq!(names(&state), vec!["COMMENT", "DELAY"]);
    }

    #[test]
    fn paste_host_refused_oversize_clipboard_notifies() {
        // A backend that can bound its read (Wayland portal drain,
        // Windows HGLOBAL size) refuses an over-cap clipboard
        // WITHOUT materializing it. That refusal must reach the
        // user as a paste abort, not collapse into the empty/
        // unreadable clipboard silent no-op.
        use openrecorder_engine::{ClipboardTextRead, PlatformHost};
        struct OversizeHost;
        impl PlatformHost for OversizeHost {
            fn clipboard_get_text(&self) -> Option<String> {
                None
            }
            fn clipboard_get_text_capped(&self, _max_bytes: usize) -> ClipboardTextRead {
                ClipboardTextRead::TooLarge
            }
        }
        let mut state = state_with_commands(&["DELAY : 1", "DELAY : 2", "DELAY : 3"]);
        state.set_selection(&[0, 2]);
        state.set_clipboard_host(Arc::new(OversizeHost));
        match state.paste() {
            MenuOutcome::Notify(msg) => {
                assert!(msg.text.contains("too large"), "msg: {}", msg.text);
                assert!(msg.text.contains("Nothing was pasted"), "msg: {}", msg.text);
            }
            _ => panic!("oversize clipboard paste must notify the user"),
        }
        assert_eq!(
            state.collection().to_lines(),
            "DELAY : 1\nDELAY : 2\nDELAY : 3\n"
        );
        assert_eq!(state.selection(), &[0, 2]);
        assert!(!state.undo_engine().undo_enabled());
    }

    #[test]
    fn editor_clipboard_reads_rearm_playback_read_warnings() {
        // The editor's OS-clipboard reads (paste, copy read-back)
        // landed without re-arming the playback read warnings the
        // engine's own reads re-arm: a paste that provably saw a
        // readable (or integer) clipboard left the read-failed /
        // too-large / not-integer warnings latched, so the next
        // playback failure after that intervening success stayed
        // silent. Mirror the engine semantics exactly: a landed
        // read re-arms read-failed and (when it fits the IF cap)
        // too-large, an oversize read re-arms read-failed only, a
        // failed read re-arms nothing, and only a landed integer
        // that is not our own copied text re-arms not-integer.
        struct ScriptedHost {
            reads: Mutex<std::collections::VecDeque<ClipboardTextRead>>,
            forgotten: Mutex<Vec<String>>,
        }
        impl ScriptedHost {
            fn new(reads: Vec<ClipboardTextRead>) -> Arc<Self> {
                Arc::new(Self {
                    reads: Mutex::new(reads.into()),
                    forgotten: Mutex::new(Vec::new()),
                })
            }
            fn forgotten(&self) -> Vec<String> {
                self.forgotten.lock().unwrap().clone()
            }
        }
        impl PlatformHost for ScriptedHost {
            fn clipboard_get_text(&self) -> Option<String> {
                None
            }
            fn clipboard_get_text_capped(&self, _max_bytes: usize) -> ClipboardTextRead {
                self.reads
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or(ClipboardTextRead::Text(None))
            }
            fn forget_backend_warning_key(&self, key: &str) {
                self.forgotten.lock().unwrap().push(key.to_string());
            }
        }
        const READ_FAILED: [&str; 3] = [
            "increment-clipboard-read-failed",
            "repeat-clipboard-count-read-failed",
            "if-clipboard-read-failed",
        ];
        const NOT_INTEGER: [&str; 2] = [
            "increment-clipboard-not-integer",
            "repeat-clipboard-count-not-integer",
        ];
        let paste_with = |read: ClipboardTextRead| {
            let host = ScriptedHost::new(vec![read]);
            let mut state = state_with_commands(&["DELAY : 1"]);
            state.set_clipboard_host(host.clone());
            state.paste();
            host.forgotten()
        };
        // Paste landing on an integer re-arms every read warning.
        let forgotten = paste_with(ClipboardTextRead::Text(Some("41".to_string())));
        for key in READ_FAILED.iter().chain(NOT_INTEGER.iter()) {
            assert!(forgotten.iter().any(|k| k == key), "{key} in {forgotten:?}");
        }
        assert!(
            forgotten.iter().any(|k| k == "if-clipboard-text-too-large"),
            "{forgotten:?}"
        );
        // Paste landing on non-integer text re-arms read-failed /
        // too-large but not not-integer (anti-spam preserved).
        let forgotten = paste_with(ClipboardTextRead::Text(Some("hello".to_string())));
        for key in READ_FAILED {
            assert!(forgotten.iter().any(|k| k == key), "{key} in {forgotten:?}");
        }
        for key in NOT_INTEGER {
            assert!(!forgotten.iter().any(|k| k == key), "{key} in {forgotten:?}");
        }
        // Oversize paste read: readable, so read-failed re-arms,
        // but too-large and not-integer stay latched.
        let forgotten = paste_with(ClipboardTextRead::TooLarge);
        for key in READ_FAILED {
            assert!(forgotten.iter().any(|k| k == key), "{key} in {forgotten:?}");
        }
        assert!(
            !forgotten.iter().any(|k| k == "if-clipboard-text-too-large"),
            "{forgotten:?}"
        );
        for key in NOT_INTEGER {
            assert!(!forgotten.iter().any(|k| k == key), "{key} in {forgotten:?}");
        }
        // Failed paste read re-arms nothing.
        assert!(paste_with(ClipboardTextRead::Text(None)).is_empty());

        // Copy read-back: a handover read that still sees the
        // user's previous integer contents re-arms not-integer
        // like the dance's changed checks; the landed own copy
        // re-arms read-failed / too-large.
        let host = ScriptedHost::new(vec![
            ClipboardTextRead::Text(Some("41".to_string())),
            ClipboardTextRead::Text(Some("DELAY : 100\r\n".to_string())),
        ]);
        let mut state = state_with_commands(&["DELAY : 100", "COMMENT : hi"]);
        state.set_clipboard_host(host.clone());
        state.set_selection(&[0]);
        assert!(state.copy(), "copy landed once handover settled");
        let forgotten = host.forgotten();
        for key in READ_FAILED.iter().chain(NOT_INTEGER.iter()) {
            assert!(forgotten.iter().any(|k| k == key), "{key} in {forgotten:?}");
        }
        assert!(
            forgotten.iter().any(|k| k == "if-clipboard-text-too-large"),
            "{forgotten:?}"
        );
    }

    #[test]
    fn paste_replace_multi_selection_is_one_undo_entry() {
        // Pasting over a multi-selection is one user action: a
        // single undo restores the exact prior document (including
        // the positions of a non-contiguous selection), and redo
        // replays the whole replace.
        let mut state = state_with_commands(&["DELAY : 1", "DELAY : 2", "DELAY : 3", "DELAY : 4"]);
        state.set_selection(&[0, 2]);
        state.set_clipboard_text("COMMENT : a\nCOMMENT : b\n");
        state.paste();
        assert_eq!(
            state.collection().to_lines(),
            "COMMENT : a\nCOMMENT : b\nDELAY : 2\nDELAY : 4\n"
        );
        assert!(state.undo(), "one undo for the whole replace");
        assert_eq!(
            state.collection().to_lines(),
            "DELAY : 1\nDELAY : 2\nDELAY : 3\nDELAY : 4\n",
            "undo restores deleted rows at their original positions"
        );
        assert!(
            !state.undo_engine().undo_enabled(),
            "replace logged exactly one undo entry"
        );
        // Undo re-selects the replaced rows at their original
        // indices — the selection paste-replace removed.
        assert_eq!(state.selection(), &[0, 2]);
        assert_eq!(state.selection_anchor, Some(0));
        assert_eq!(state.current_index(), Some(0));
        assert!(state.redo(), "redo replays the replace");
        assert_eq!(
            state.collection().to_lines(),
            "COMMENT : a\nCOMMENT : b\nDELAY : 2\nDELAY : 4\n"
        );
        // Redo re-selects the pasted rows it brought back.
        assert_eq!(state.selection(), &[0, 1]);
        assert_eq!(state.selection_anchor, Some(0));
        assert_eq!(state.current_index(), Some(0));
        assert!(state.undo(), "undo after redo restores again");
        assert_eq!(state.selection(), &[0, 2]);
        assert_eq!(
            state.collection().to_lines(),
            "DELAY : 1\nDELAY : 2\nDELAY : 3\nDELAY : 4\n"
        );
    }

    #[test]
    fn paste_selects_the_pasted_rows() {
        // Plain paste (single selection): the pasted rows become the
        // selection with anchor/focus on the first one, like redo of
        // the same paste — otherwise the next copy/delete/edit acts
        // on the row that was selected before the paste, not on what
        // was just pasted.
        let mut state = state_with_commands(&["DELAY : 1", "DELAY : 2", "DELAY : 3"]);
        state.set_selection(&[0]);
        state.selection_anchor = Some(0);
        state.set_current_index(Some(0));
        state.set_clipboard_text("COMMENT : a\nCOMMENT : b\n");
        state.paste();
        assert_eq!(
            state.collection().to_lines(),
            "DELAY : 1\nCOMMENT : a\nCOMMENT : b\nDELAY : 2\nDELAY : 3\n"
        );
        assert_eq!(state.selection(), &[1, 2]);
        assert_eq!(state.selection_anchor, Some(1));
        assert_eq!(state.current_index(), Some(1));

        // No selection: paste appends and still selects the new rows
        // instead of leaving the selection empty.
        let mut appended = state_with_commands(&["DELAY : 1"]);
        appended.set_clipboard_text("COMMENT : a\n");
        appended.paste();
        assert_eq!(appended.selection(), &[1]);
        assert_eq!(appended.selection_anchor, Some(1));
        assert_eq!(appended.current_index(), Some(1));

        // Paste over a multi-selection (replace): the pasted rows are
        // selected too, not nothing.
        let mut replaced = state_with_commands(&["DELAY : 1", "DELAY : 2", "DELAY : 3"]);
        replaced.set_selection(&[0, 2]);
        replaced.set_clipboard_text("COMMENT : a\nCOMMENT : b\n");
        replaced.paste();
        assert_eq!(
            replaced.collection().to_lines(),
            "COMMENT : a\nCOMMENT : b\nDELAY : 2\n"
        );
        assert_eq!(replaced.selection(), &[0, 1]);
        assert_eq!(replaced.selection_anchor, Some(0));
        assert_eq!(replaced.current_index(), Some(0));
    }

    #[test]
    fn paste_roundtrips_copied_rows_with_empty_trailing_field() {
        // Copy serializes an empty last field as a trailing space
        // (`LABEL : `). Paste must not trim it away: `LABEL :` fails
        // to parse and used to abort the whole paste, so copying any
        // such row (empty label/comment/url/...) pasted nothing.
        let mut state = state_with_commands(&["DELAY : 5", "LABEL : ", "COMMENT : "]);
        state.set_selection(&[0, 1, 2]);
        state.copy();
        let mut other = AppState::new();
        other.set_clipboard_text(state.clipboard_text().to_string());
        other.paste();
        assert_eq!(
            other.collection().to_lines(),
            "DELAY : 5\nLABEL : \nCOMMENT : \n"
        );
        // Indented / whitespace-only clipboard lines still behave:
        // leading trim applies, blank segments are skipped.
        let mut indented = AppState::new();
        indented.set_clipboard_text("   \r\n  DELAY : 7  \r\n\t\nCOMMENT : x\r\n");
        indented.paste();
        assert_eq!(indented.collection().to_lines(), "DELAY : 7\nCOMMENT : x\n");
    }

    #[test]
    fn paste_roundtrips_copied_comment_with_trailing_tab() {
        // A hand-edited `.mcr` comment can end in a tab (the edit
        // dialog trims, the file format does not). Copy serializes it
        // verbatim; paste used to trim the tab tail, silently
        // rewriting `COMMENT : note\t` to `COMMENT : note` (and a
        // tab-only comment to an empty one).
        let mut state = state_with_commands(&["COMMENT : note\t", "COMMENT : \t"]);
        state.set_selection(&[0, 1]);
        state.copy();
        let mut other = AppState::new();
        other.set_clipboard_text(state.clipboard_text().to_string());
        other.paste();
        assert_eq!(
            other.collection().to_lines(),
            "COMMENT : note\t\nCOMMENT : \t\n"
        );
        // External clipboard text with a tab after a bare keyword
        // still pastes (tab-trimmed retry), and a payload tab on the
        // next line is kept.
        let mut external = AppState::new();
        external.set_clipboard_text("ENDIF\t\r\nCOMMENT : keep\t\r\n");
        external.paste();
        assert_eq!(names(&external), vec!["END IF", "COMMENT"]);
        assert_eq!(
            external.collection().to_lines(),
            "ENDIF\nCOMMENT : keep\t\n"
        );
    }

    #[test]
    fn paste_flow_rows_undo_redo_restore_indents_and_selection() {
        let mut state = state_with_commands(&["COMMENT : a", "COMMENT : b"]);
        state.set_selection(&[0]);
        state.set_clipboard_text("IF MESSAGE : q\nCOMMENT : in\nENDIF\n");
        state.paste();
        assert_eq!(indents(&state), vec![0, 0, 1, 0, 0], "paste indents");
        assert!(state.undo());
        assert_eq!(state.collection().to_lines(), "COMMENT : a\nCOMMENT : b\n");
        assert_eq!(indents(&state), vec![0, 0], "undo paste indents");
        assert!(state.redo());
        assert_eq!(indents(&state), vec![0, 0, 1, 0, 0], "redo paste indents");
        assert_eq!(state.selection(), &[1, 2, 3]);
    }

    #[test]
    fn delete_noncontiguous_flow_rows_undo_redo_restore_indents() {
        let mut state = state_with_commands(&[
            "IF MESSAGE : q",
            "COMMENT : then",
            "ELSE",
            "COMMENT : otherwise",
            "ENDIF",
            "COMMENT : tail",
        ]);
        assert_eq!(indents(&state), vec![0, 1, 1, 1, 0, 0]);
        state.set_selection(&[0, 4]);
        state.delete_selected(false);
        assert!(state.undo());
        assert_eq!(
            indents(&state),
            vec![0, 1, 1, 1, 0, 0],
            "undo delete indents"
        );
        assert!(state.redo());
        assert!(state.undo());
        assert_eq!(
            indents(&state),
            vec![0, 1, 1, 1, 0, 0],
            "second undo indents"
        );
    }

    #[test]
    fn paste_replace_flow_rows_undo_redo_restore_indents() {
        let mut state = state_with_commands(&[
            "IF MESSAGE : q",
            "COMMENT : then",
            "ENDIF",
            "COMMENT : tail",
        ]);
        state.set_selection(&[0, 2]);
        state.set_clipboard_text("REPEAT : 2\nCOMMENT : x\nENDREPEAT\n");
        state.paste();
        // paste over [0,2] inserts at 0, survivors then/tail follow
        assert_eq!(
            names(&state),
            vec!["REPEAT", "COMMENT", "END REPEAT", "COMMENT", "COMMENT"]
        );
        assert_eq!(indents(&state), vec![0, 1, 0, 0, 0], "replace indents");
        assert!(state.undo());
        assert_eq!(indents(&state), vec![0, 1, 0, 0], "undo replace indents");
        assert!(state.redo());
        assert_eq!(indents(&state), vec![0, 1, 0, 0, 0], "redo replace indents");
    }

    #[test]
    fn paste_identical_contiguous_selection_is_noop_and_keeps_redo() {
        let mut state = state_with_commands(&["DELAY : 1", "DELAY : 2", "DELAY : 3"]);
        state.set_selection(&[2]);
        state.delete_selected(false);
        assert!(state.undo());
        assert!(state.undo_engine().redo_enabled());
        // Paste the exact rows of a multi-selection over themselves:
        // document unchanged, so pending redo should survive and no
        // phantom undo entry should be logged.
        state.set_selection(&[0, 1]);
        state.selection_anchor = Some(1);
        state.set_current_index(Some(1));
        state.set_clipboard_text("DELAY : 1\nDELAY : 2\n");
        state.paste();
        assert_eq!(
            state.collection().to_lines(),
            "DELAY : 1\nDELAY : 2\nDELAY : 3\n"
        );
        assert_eq!(state.selection(), &[0, 1], "selection untouched");
        assert_eq!(state.selection_anchor, Some(1), "anchor untouched");
        assert_eq!(state.current_index(), Some(1), "focus untouched");
        assert!(!state.undo_engine().undo_enabled(), "no phantom undo entry");
        assert!(
            state.undo_engine().redo_enabled(),
            "no-change paste keeps redo"
        );
        // The pending redo still replays the original delete.
        assert!(state.redo());
        assert_eq!(state.collection().to_lines(), "DELAY : 1\nDELAY : 2\n");

        // Identical rows over a NON-contiguous selection do change
        // the document (the block lands at the first selected
        // index), so that paste still replaces and logs one entry.
        let mut moved = state_with_commands(&["DELAY : 1", "DELAY : 2", "DELAY : 3"]);
        moved.set_selection(&[0, 2]);
        moved.set_clipboard_text("DELAY : 1\nDELAY : 3\n");
        moved.paste();
        assert_eq!(
            moved.collection().to_lines(),
            "DELAY : 1\nDELAY : 3\nDELAY : 2\n"
        );
        assert!(moved.undo_engine().undo_enabled());
        assert!(moved.undo());
        assert_eq!(
            moved.collection().to_lines(),
            "DELAY : 1\nDELAY : 2\nDELAY : 3\n"
        );
    }

    #[test]
    fn cut_multi_paste_elsewhere_undo_redo_both_steps() {
        let mut state = state_with_commands(&[
            "COMMENT : a",
            "DELAY : 1",
            "COMMENT : b",
            "DELAY : 2",
            "COMMENT : c",
        ]);
        state.set_selection(&[1, 3]);
        state.cut();
        state.set_selection(&[2]);
        state.paste();
        assert_eq!(
            state.collection().to_lines(),
            "COMMENT : a\nCOMMENT : b\nCOMMENT : c\nDELAY : 1\nDELAY : 2\n"
        );
        assert!(state.undo(), "undo paste");
        assert_eq!(
            state.collection().to_lines(),
            "COMMENT : a\nCOMMENT : b\nCOMMENT : c\n"
        );
        assert!(state.undo(), "undo cut");
        assert_eq!(
            state.collection().to_lines(),
            "COMMENT : a\nDELAY : 1\nCOMMENT : b\nDELAY : 2\nCOMMENT : c\n"
        );
        assert!(state.redo(), "redo cut");
        assert!(state.redo(), "redo paste");
        assert_eq!(
            state.collection().to_lines(),
            "COMMENT : a\nCOMMENT : b\nCOMMENT : c\nDELAY : 1\nDELAY : 2\n"
        );
    }

    #[test]
    fn delete_all_undo_redo_restore_rows_indents_selection() {
        let mut state = state_with_commands(&["IF MESSAGE : q", "COMMENT : x", "ENDIF"]);
        state.select_all();
        state.delete_selected(false);
        assert_eq!(state.collection().len(), 0);
        assert!(state.selection().is_empty());
        assert!(state.undo());
        assert_eq!(indents(&state), vec![0, 1, 0]);
        assert_eq!(state.selection(), &[0, 1, 2]);
        assert!(state.redo());
        assert_eq!(state.collection().len(), 0);
        assert!(state.selection().is_empty());
    }

    #[test]
    fn find_repeat_after_delete_and_undo() {
        let mut state =
            state_with_commands(&["COMMENT : needle a", "DELAY : 1", "COMMENT : needle b"]);
        assert_eq!(state.find("needle"), Some(0));
        state.delete_selected(false);
        // Remaining match slid to row 1; repeat find should land on it,
        // not skip past it to wrap to itself only by luck / or miss.
        assert_eq!(state.find("needle"), Some(1));
        assert!(state.undo());
        // Document restored and the undo moved the selection to the
        // restored row 0, so a repeat find restarts from the top
        // (like a hand-moved selection) instead of resuming.
        assert_eq!(state.find("needle"), Some(0));
        assert_eq!(state.find("needle"), Some(2));
        assert_eq!(state.find("needle"), Some(0), "wrap");
    }

    #[test]
    fn paste_multi_then_bulk_edit_undo_redo_both_steps() {
        let mut state = state_with_commands(&["COMMENT : a"]);
        state.set_clipboard_text("DELAY : 10\nDELAY : 20\n");
        state.paste();
        state.bulk_set_delays(DelayResetMode::All, 99);
        assert_eq!(
            state.collection().to_lines(),
            "COMMENT : a\nDELAY : 99\nDELAY : 99\n"
        );
        assert!(state.undo(), "undo bulk");
        assert_eq!(
            state.collection().to_lines(),
            "COMMENT : a\nDELAY : 10\nDELAY : 20\n"
        );
        assert!(state.undo(), "undo paste");
        assert_eq!(state.collection().to_lines(), "COMMENT : a\n");
        assert!(state.redo(), "redo paste");
        assert!(state.redo(), "redo bulk");
        assert_eq!(
            state.collection().to_lines(),
            "COMMENT : a\nDELAY : 99\nDELAY : 99\n"
        );
    }

    /// Edit one row through the replace-Arc dialog path (a single
    /// edit logs no undo entry of its own).
    fn edit_row_to(state: &mut AppState, index: usize, line: &str) {
        let _ = state.edit_command(index);
        let edited = mcr::parse_multiline(line).unwrap().remove(0);
        state.replace_command(index, edited);
        state.confirm_dialog();
    }

    #[test]
    fn paste_many_then_edit_one_undo_redo_keeps_the_edit() {
        // Paste logs the rows as pasted; editing one afterwards
        // logs nothing, so undoing the paste removes the edited
        // row — redoing it must bring back the row as it was when
        // removed, not silently revert it to the pasted value.
        let mut state = state_with_commands(&["COMMENT : a"]);
        state.set_clipboard_text("DELAY : 10\nDELAY : 20\nDELAY : 30\n");
        state.paste();
        edit_row_to(&mut state, 2, "DELAY : 500");
        assert_eq!(
            state.collection().to_lines(),
            "COMMENT : a\nDELAY : 10\nDELAY : 500\nDELAY : 30\n"
        );
        assert!(state.undo(), "undo paste");
        assert_eq!(state.collection().to_lines(), "COMMENT : a\n");
        assert!(state.redo(), "redo paste");
        assert_eq!(
            state.collection().to_lines(),
            "COMMENT : a\nDELAY : 10\nDELAY : 500\nDELAY : 30\n",
            "redo must restore the edited row, not the pasted value"
        );
    }

    #[test]
    fn delete_many_undo_edit_redo_undo_keeps_the_edit() {
        // Mirror: delete a multi-selection, undo, edit a restored
        // row, redo the delete — undoing it again must restore
        // the edited row, not the value it had when first deleted.
        let mut state = state_with_commands(&["DELAY : 10", "COMMENT : mid", "DELAY : 30"]);
        state.set_selection(&[0, 2]);
        state.delete_selected(false);
        assert!(state.undo(), "undo delete");
        edit_row_to(&mut state, 2, "DELAY : 700");
        assert!(state.redo(), "redo delete");
        assert_eq!(state.collection().to_lines(), "COMMENT : mid\n");
        assert!(state.undo(), "undo delete again");
        assert_eq!(
            state.collection().to_lines(),
            "DELAY : 10\nCOMMENT : mid\nDELAY : 700\n",
            "undo must restore the edited row, not the deleted value"
        );
    }

    #[test]
    fn bulk_edit_then_edit_one_undo_redo_keeps_the_edit() {
        // Bulk-set delays, then edit one row in its dialog:
        // undoing the bulk edit reverts both rows, redoing it
        // must re-apply the bulk value to the untouched row and
        // keep the dialog edit on the other.
        let mut state = state_with_commands(&["DELAY : 10", "DELAY : 20"]);
        state.set_selection(&[0, 1]);
        state.bulk_set_delays(DelayResetMode::All, 99);
        edit_row_to(&mut state, 1, "DELAY : 500");
        assert!(state.undo(), "undo bulk edit");
        assert_eq!(state.collection().to_lines(), "DELAY : 10\nDELAY : 20\n");
        assert!(state.redo(), "redo bulk edit");
        assert_eq!(
            state.collection().to_lines(),
            "DELAY : 99\nDELAY : 500\n",
            "redo must keep the dialog edit on the edited row"
        );
    }

    #[test]
    fn paste_replace_edit_both_halves_undo_redo_keeps_the_edits() {
        // Paste over a multi-selection, edit a pasted row, undo
        // the replace, edit a restored row: redo/undo of the
        // replace must keep both edits instead of reverting each
        // half to the values logged at paste time.
        let mut state = state_with_commands(&["COMMENT : a", "DELAY : 10", "COMMENT : b"]);
        state.set_selection(&[0, 1]);
        state.set_clipboard_text("DELAY : 1\nDELAY : 2\n");
        state.paste();
        edit_row_to(&mut state, 0, "DELAY : 111");
        assert!(state.undo(), "undo replace");
        assert_eq!(
            state.collection().to_lines(),
            "COMMENT : a\nDELAY : 10\nCOMMENT : b\n"
        );
        edit_row_to(&mut state, 1, "DELAY : 222");
        assert!(state.redo(), "redo replace");
        assert_eq!(
            state.collection().to_lines(),
            "DELAY : 111\nDELAY : 2\nCOMMENT : b\n",
            "redo must restore the edited pasted row"
        );
        assert!(state.undo(), "undo replace again");
        assert_eq!(
            state.collection().to_lines(),
            "COMMENT : a\nDELAY : 222\nCOMMENT : b\n",
            "undo must restore the edited replaced row"
        );
    }

    #[test]
    fn find_selects_first_match() {
        let mut state = state_with_commands(&["DELAY : 100", "COMMENT : needle here", "DELAY : 5"]);
        let idx = state.find("needle");
        assert_eq!(idx, Some(1));
        assert_eq!(state.selection(), &[1]);
        assert_eq!(state.find("absent"), None);
        // Not-found leaves the selection alone.
        assert_eq!(state.selection(), &[1]);
    }

    #[test]
    fn find_repeat_advances_and_wraps_case_insensitively() {
        let mut state = state_with_commands(&[
            "COMMENT : Needle one",
            "DELAY : 5",
            "COMMENT : another NEEDLE",
            "COMMENT : needle needle",
        ]);
        // First find: first match, any case.
        assert_eq!(state.find("needle"), Some(0));
        // Repeats advance; two matches on the last row are visited in
        // turn, then the search wraps to the first match.
        assert_eq!(state.find("needle"), Some(2));
        assert_eq!(state.find("needle"), Some(3));
        assert_eq!(state.find("needle"), Some(3));
        assert_eq!(state.find("needle"), Some(0));
        // A different query restarts from the top.
        assert_eq!(state.find("another"), Some(2));
        assert_eq!(state.find("needle"), Some(0));
        // Moving the selection by hand restarts the same query too.
        assert_eq!(state.find("needle"), Some(2));
        state.set_selection(&[1]);
        assert_eq!(state.find("needle"), Some(0));
    }

    #[test]
    fn find_case_fold_is_simple_and_repeat_ignores_query_case() {
        // Matching is per-char simple case folding, not full
        // lowercasing: 'İ' (U+0130) has no simple fold, so a plain
        // "i" query must not match it (full lowercasing expands it
        // to 'i' + combining dot and the flattened comparison hit
        // the 'i' half). Conversely 'ſ' folds to 's' and 'µ' to 'μ'
        // even though plain lowercasing leaves both unchanged.
        let mut state = state_with_commands(&["COMMENT : İstanbul", "COMMENT : ſecret µ"]);
        assert_eq!(state.find("i"), None);
        assert_eq!(state.find("secret"), Some(1));
        assert_eq!(state.find("μ"), Some(1));
        // The search itself is case-insensitive, so a repeat that
        // differs only in query case is the same search and must
        // advance to the next match, not restart at the first.
        let mut state = state_with_commands(&["COMMENT : needle one", "COMMENT : needle two"]);
        assert_eq!(state.find("needle"), Some(0));
        assert_eq!(state.find("NEEDLE"), Some(1));
        assert_eq!(state.find("Needle"), Some(0));
    }

    #[test]
    fn find_ignores_invisible_format_chars_on_both_sides() {
        // A query pasted from a web page/email can carry invisible
        // format chars (tag chars, bidi marks, soft hyphen, stray
        // variation selectors, zero-width chars, BOM) that read
        // exactly like the visible text: kept verbatim they
        // poisoned the needle so it could never match. They drop
        // out of needle and haystack alike, so a row whose own
        // text carries one is reachable by its visible spelling
        // too. (Hangul fillers and the braille blank are not in
        // this set: they have width and read as a space — see
        // `find_treats_space_lookalikes_as_space_on_both_sides`.)
        let mut state = state_with_commands(&[
            "COMMENT : needle here",
            "COMMENT : nee\u{200b}dle two",
            "DELAY : 5",
        ]);
        for query in [
            "nee\u{200b}dle",
            "\u{feff}needle",
            "nee\u{00ad}dle",
            "needle\u{e0067}",
            "\u{202e}needle",
            "\u{fe0f}needle",
            "needle\u{2060}",
        ] {
            assert_eq!(state.find(query), Some(0), "{query:?}");
            state.set_selection(&[2]);
        }
        // The visible spelling reaches the row carrying the
        // zero-width char, and a repeat differing only by an
        // invisible char advances like a case-only repeat.
        assert_eq!(state.find("needle"), Some(0));
        assert_eq!(state.find("nee\u{200b}dle"), Some(1));
        assert_eq!(state.find("needle"), Some(0));
        // Script-context spelling stays significant: a variation
        // selector after its base and a joining ZWJ are part of
        // the text, so the plain spelling must not match them and
        // the exact spelling must.
        let mut state = state_with_commands(&[
            "COMMENT : \u{2764}\u{fe0f} heart",
            "COMMENT : \u{1f468}\u{200d}\u{1f469} pair",
        ]);
        assert_eq!(state.find("\u{2764} heart"), None);
        assert_eq!(state.find("\u{2764}\u{fe0f} heart"), Some(0));
        assert_eq!(state.find("\u{1f468}\u{1f469}"), None);
        assert_eq!(state.find("\u{1f468}\u{200d}\u{1f469}"), Some(1));
        // An invisible-only query is the empty query: it matches
        // nothing, leaves the selection and does not replace the
        // prefill with a blank-looking query.
        state.set_selection(&[0]);
        assert_eq!(state.find("\u{200b}\u{fe0f}\u{e0067}"), None);
        assert_eq!(state.selection(), &[0]);
        assert_eq!(state.find_query(), "\u{1f468}\u{200d}\u{1f469}");
    }

    #[test]
    fn find_treats_space_lookalikes_as_space_on_both_sides() {
        // Chars that read as a space match as the plain space, on
        // both sides: a query pasted from a web page/PDF carrying
        // NBSP or an en/em/thin/... space finds the row spelled
        // with a plain space, and a row carrying one (likewise a
        // Hangul filler or the braille blank, which render as a
        // character-wide blank gap outside their script) is found
        // by the plain-space spelling a keyboard produces. Kept
        // verbatim the first could never match; dropped, the
        // placeholder rows read "alpha beta" yet only matched
        // "alphabeta".
        const SPACE_SEPARATORS: [char; 16] = [
            '\u{00a0}', '\u{1680}', '\u{2000}', '\u{2001}', '\u{2002}', '\u{2003}', '\u{2004}',
            '\u{2005}', '\u{2006}', '\u{2007}', '\u{2008}', '\u{2009}', '\u{200a}', '\u{202f}',
            '\u{205f}', '\u{3000}',
        ];
        const BLANK_PLACEHOLDERS: [char; 5] =
            ['\u{115f}', '\u{1160}', '\u{3164}', '\u{ffa0}', '\u{2800}'];
        let mut state = state_with_commands(&[
            "COMMENT : needle here",
            "COMMENT : needle\u{00a0}there",
            "COMMENT : alpha\u{2800}beta",
            "COMMENT : alpha\u{3164}beta",
            "DELAY : 5",
        ]);
        // Query side: every space separator and blank placeholder
        // in the query matches the plain space in the row.
        for c in SPACE_SEPARATORS {
            assert_eq!(state.find(&format!("needle{c}here")), Some(0), "{c:?}");
            state.set_selection(&[4]);
        }
        for c in BLANK_PLACEHOLDERS {
            assert_eq!(state.find(&format!("alpha{c}beta")), Some(2), "{c:?}");
            state.set_selection(&[4]);
        }
        // Row side: the plain-space query reaches rows carrying
        // NBSP / braille blank / Hangul filler.
        assert_eq!(state.find("needle there"), Some(1));
        state.set_selection(&[4]);
        assert_eq!(state.find("alpha beta"), Some(2));
        // A repeat differing only in which space it carries is
        // the same search and advances, then wraps.
        assert_eq!(state.find("alpha\u{00a0}beta"), Some(3));
        assert_eq!(state.find("alpha\u{2800}beta"), Some(2));
        // The gap is real: the joined spelling must not match a
        // row whose text has a blank gap, and a blank-gap query
        // must not match a joined row.
        assert_eq!(state.find("alphabeta"), None);
        let mut joined = state_with_commands(&["COMMENT : needlehere", "COMMENT : a\tb"]);
        assert_eq!(joined.find("needle\u{00a0}here"), None);
        assert_eq!(joined.find("needle\u{2800}here"), None);
        // Tab reads as the space the row shows (see
        // `find_treats_tab_and_line_separators_as_space_on_both_sides`).
        assert_eq!(joined.find("a b"), Some(1));
        assert_eq!(joined.find("a\tb"), Some(1));
        // Row side for every variant: a plain-space query walks
        // rows carrying each separator / placeholder in turn.
        let rows: Vec<String> = SPACE_SEPARATORS
            .iter()
            .chain(&BLANK_PLACEHOLDERS)
            .map(|c| format!("COMMENT : needle{c}here"))
            .collect();
        let row_refs: Vec<&str> = rows.iter().map(String::as_str).collect();
        let mut state = state_with_commands(&row_refs);
        for want in 0..rows.len() {
            assert_eq!(state.find("needle here"), Some(want), "row {want}");
        }
        assert_eq!(state.find("needle here"), Some(0));
        // A lookalike-only query is the space query, not the
        // empty query: it matches the first plain space.
        let mut state = state_with_commands(&["DELAY : 5", "COMMENT : x"]);
        state.set_selection(&[1]);
        assert_eq!(state.find("\u{00a0}"), Some(0));
        state.set_selection(&[1]);
        assert_eq!(state.find("\u{2800}"), Some(0));
        // Script-context spelling stays significant: a braille
        // blank between braille cells and a filler beside a
        // Hangul letter are part of the text, so the plain-space
        // spelling must not match them and the exact one must.
        let mut state = state_with_commands(&[
            "COMMENT : \u{2801}\u{2800}\u{2803}",
            "COMMENT : \u{3131}\u{3164}",
        ]);
        assert_eq!(state.find("\u{2801} \u{2803}"), None);
        assert_eq!(state.find("\u{2801}\u{2800}\u{2803}"), Some(0));
        assert_eq!(state.find("\u{3131} "), None);
        assert_eq!(state.find("\u{3131}\u{3164}"), Some(1));
    }

    #[test]
    fn find_treats_tab_and_line_separators_as_space_on_both_sides() {
        // Tab and the line/paragraph separators join the space
        // lookalikes: the command-list row is one fixed-height
        // line whose detail text flattens tab to a space, and the
        // single-line Find prompt cannot even type a tab (it moves
        // focus), so a tab or U+2028/U+2029 on either side arrived
        // by paste and reads as the gap the row shows. Kept
        // verbatim, a pasted query carrying one could never match
        // the plain-space row, and a row carrying one was
        // unreachable by the spelling a keyboard produces.
        let mut state = state_with_commands(&[
            "COMMENT : needle here",
            "COMMENT : needle\tthere",
            "COMMENT : alpha\u{2028}beta",
            "COMMENT : alpha\u{2029}beta",
            "DELAY : 5",
        ]);
        // Query side: each separator in the query matches the
        // plain space in the row.
        for c in ['\t', '\u{2028}', '\u{2029}'] {
            assert_eq!(state.find(&format!("needle{c}here")), Some(0), "{c:?}");
            state.set_selection(&[4]);
        }
        // Row side: the plain-space query reaches rows carrying
        // tab / line separator / paragraph separator.
        assert_eq!(state.find("needle there"), Some(1));
        state.set_selection(&[4]);
        assert_eq!(state.find("alpha beta"), Some(2));
        // A repeat differing only in which separator it carries
        // is the same search and advances, then wraps.
        assert_eq!(state.find("alpha\tbeta"), Some(3));
        assert_eq!(state.find("alpha\u{2028}beta"), Some(2));
        // The gap is real: the joined spelling must not match,
        // and a separator query must not match a joined row.
        assert_eq!(state.find("alphabeta"), None);
        let mut joined = state_with_commands(&["COMMENT : needlehere"]);
        assert_eq!(joined.find("needle\there"), None);
        assert_eq!(joined.find("needle\u{2028}here"), None);
        assert_eq!(joined.find("needle\u{2029}here"), None);
        // A separator-only query is the space query, not the
        // empty query: it matches the first plain space.
        let mut state = state_with_commands(&["DELAY : 5", "COMMENT : x"]);
        state.set_selection(&[1]);
        assert_eq!(state.find("\t"), Some(0));
        state.set_selection(&[1]);
        assert_eq!(state.find("\u{2028}"), Some(0));
        // The serialization newline stays the row boundary: a
        // space query must not match across rows.
        let mut rows = state_with_commands(&["COMMENT : alpha", "COMMENT : beta"]);
        assert_eq!(rows.find("alpha COMMENT"), None);
    }

    #[test]
    fn find_treats_control_chars_as_space_on_both_sides() {
        // The command-list row flattens every control char to a
        // space (a CRLF pair to one space), so a row carrying a
        // vertical tab, form feed, NEL or any other C0/C1/DEL
        // control reads as two words with a gap, and a query
        // pasted from a PDF/web page routinely carries one where
        // the row has a plain space. Kept verbatim, the
        // plain-space spelling could never reach such a row and
        // a control-carrying query could never match the
        // plain-space row — the same invisible-reason miss the
        // tab/line-separator folding already fixed.
        let mut state = state_with_commands(&[
            "COMMENT : needle here",
            "COMMENT : alpha\u{b}beta",
            "COMMENT : alpha\u{c}beta",
            "COMMENT : alpha\u{85}beta",
            "COMMENT : alpha\u{7}beta",
            "DELAY : 5",
        ]);
        // Query side: each control in the query matches the
        // plain space in the row, including a pasted line break
        // (LF, CR and CRLF each read as the one gap).
        for query in [
            "needle\u{b}here",
            "needle\u{c}here",
            "needle\u{85}here",
            "needle\nhere",
            "needle\rhere",
            "needle\r\nhere",
        ] {
            assert_eq!(state.find(query), Some(0), "{query:?}");
            state.set_selection(&[5]);
        }
        // Row side: the plain-space query walks the
        // control-carrying rows in turn, then wraps past the
        // plain-space row's own earlier match position.
        assert_eq!(state.find("alpha beta"), Some(1));
        assert_eq!(state.find("alpha\u{c}beta"), Some(2));
        assert_eq!(state.find("alpha beta"), Some(3));
        assert_eq!(state.find("alpha\r\nbeta"), Some(4));
        assert_eq!(state.find("alpha beta"), Some(1));
        // The gap is real: the joined spelling must not match,
        // and a control query must not match a joined row.
        assert_eq!(state.find("alphabeta"), None);
        let mut joined = state_with_commands(&["COMMENT : needlehere"]);
        assert_eq!(joined.find("needle\u{b}here"), None);
        assert_eq!(joined.find("needle\nhere"), None);
        // A control-only query is the space query, not the
        // empty query: it matches the first plain space.
        let mut state = state_with_commands(&["DELAY : 5", "COMMENT : x"]);
        state.set_selection(&[1]);
        assert_eq!(state.find("\u{c}"), Some(0));
        state.set_selection(&[1]);
        assert_eq!(state.find("\r\n"), Some(0));
        // The serialization newline stays the row boundary on
        // the document side: a pasted two-line query reads as
        // the space spelling and must not match across rows.
        let mut rows = state_with_commands(&["COMMENT : alpha", "COMMENT : beta"]);
        assert_eq!(rows.find("alpha\nCOMMENT"), None);
        assert_eq!(rows.find("alpha\r\nCOMMENT"), None);
    }

    #[test]
    fn find_matches_decomposed_and_precomposed_on_both_sides() {
        // The same visible word arrives decomposed from one
        // platform and precomposed from another (macOS paste is
        // the everyday case, and Vietnamese text stacks two marks
        // on one letter): both sides decompose canonically, so
        // either spelling finds either row.
        let mut state = state_with_commands(&[
            "COMMENT : caf\u{e9} one",
            "COMMENT : cafe\u{301} two",
            "DELAY : 5",
        ]);
        // Decomposed query, precomposed row; then the precomposed
        // spelling is the same search and advances to the
        // decomposed row, and the decomposed spelling wraps.
        assert_eq!(state.find("cafe\u{301}"), Some(0));
        assert_eq!(state.find("caf\u{e9}"), Some(1));
        assert_eq!(state.find("cafe\u{301}"), Some(0));
        // Case still folds across the decomposition.
        state.set_selection(&[2]);
        assert_eq!(state.find("CAFE\u{301}"), Some(0));
        state.set_selection(&[2]);
        assert_eq!(state.find("CAF\u{c9}"), Some(0));
        // Vietnamese stacked marks: precomposed row, decomposed
        // query in canonical mark order (dot below before the
        // circumflex) and in the order a keyboard produces them
        // (circumflex first) — canonical ordering makes both the
        // same word.
        let mut state = state_with_commands(&[
            "COMMENT : ti\u{1ebf}ng Vi\u{1ec7}t",
            "DELAY : 5",
        ]);
        assert_eq!(state.find("tie\u{302}\u{301}ng Vie\u{323}\u{302}t"), Some(0));
        state.set_selection(&[1]);
        assert_eq!(state.find("tie\u{302}\u{301}ng Vie\u{302}\u{323}t"), Some(0));
        state.set_selection(&[1]);
        // Half-precomposed spellings (circumflex composed, tone
        // separate) are the same word too.
        assert_eq!(state.find("ti\u{ea}\u{301}ng Vi\u{ea}\u{323}t"), Some(0));
        // And the reverse: decomposed row, precomposed query.
        let mut state = state_with_commands(&[
            "COMMENT : tie\u{302}\u{301}ng Vie\u{302}\u{323}t",
            "DELAY : 5",
        ]);
        assert_eq!(state.find("ti\u{1ebf}ng Vi\u{1ec7}t"), Some(0));
        // A combining-mark-only query matches inside a
        // precomposed char, and repeating it advances instead of
        // restarting on the same row (the match starts at a
        // decomposition piece sharing the char's byte offset).
        let mut state = state_with_commands(&[
            "COMMENT : caf\u{e9} one",
            "COMMENT : caf\u{e9} two",
        ]);
        assert_eq!(state.find("\u{301}"), Some(0));
        assert_eq!(state.find("\u{301}"), Some(1));
        assert_eq!(state.find("\u{301}"), Some(0));
        // Canonical equivalence beyond accents: Hangul syllable
        // vs its jamo spelling.
        let mut state = state_with_commands(&["COMMENT : \u{ac01}", "DELAY : 5"]);
        assert_eq!(state.find("\u{1100}\u{1161}\u{11a8}"), Some(0));
        // U+0130 stays verbatim (see `push_canonical`): neither
        // the plain "i" its decomposition starts with nor the
        // decomposed i-plus-dot spelling matches it.
        let mut state = state_with_commands(&["COMMENT : \u{130}stanbul", "DELAY : 5"]);
        assert_eq!(state.find("i"), None);
        assert_eq!(state.find("i\u{307}"), None);
        assert_eq!(state.find("\u{130}stanbul"), Some(0));
        // Compatibility spellings stay distinct: decomposition
        // is canonical only, so "file" does not match the ﬁ
        // ligature row and the exact spelling does.
        let mut state = state_with_commands(&["COMMENT : \u{fb01}le", "DELAY : 5"]);
        assert_eq!(state.find("file"), None);
        assert_eq!(state.find("\u{fb01}le"), Some(0));
    }

    #[test]
    fn find_search_chars_is_canonical_decomposition_with_source_offsets() {
        // The hand-rolled decomposition + canonical ordering in
        // `find_search_chars` must agree with the normalizer's
        // NFD on lowercase text (no case folding in play), and
        // every piece of a precomposed char carries that char's
        // byte offset.
        let nfd = icu_normalizer::DecomposingNormalizerBorrowed::new_nfd();
        for text in [
            "caf\u{e9}",
            "ti\u{1ebf}ng vi\u{1ec7}t",
            "a\u{302}\u{323}",
            "a\u{323}\u{302}",
            "\u{ac01}\u{ac00}",
            "\u{1f71}\u{340}\u{344}",
            "x\u{1ead}y",
        ] {
            let got: Vec<char> = find_search_chars(text, false).into_iter().map(|(c, _)| c).collect();
            let want: Vec<char> = nfd.normalize(text).chars().collect();
            assert_eq!(got, want, "{text:?}");
        }
        // 'x' at 0, U+1EAD (3 bytes) at 1 expanding to
        // a + dot below + circumflex in canonical order, 'y' at 4.
        assert_eq!(
            find_search_chars("x\u{1ead}y", false),
            vec![('x', 0), ('a', 1), ('\u{323}', 1), ('\u{302}', 1), ('y', 4)]
        );
    }

    #[test]
    fn find_overlong_query_matches_nothing_and_stays_bounded() {
        // A pasted query longer than the whole document cannot
        // match; it still becomes the prefill (not-found queries
        // do), and the search must not rescan quadratically.
        let mut state = state_with_commands(&["COMMENT : needle", "DELAY : 5"]);
        let huge = "needle".repeat(50_000);
        assert_eq!(state.find(&huge), None);
        assert_eq!(state.find_query(), huge);
        // A long near-match inside a long row still resolves to
        // the real match past it (linear scan, overlapping
        // fallback), not a prefix false positive.
        let row = format!("COMMENT : {}needle", "n".repeat(20_000));
        let mut state = state_with_commands(&[&row, "DELAY : 5"]);
        assert_eq!(state.find(&"n".repeat(10_000)), Some(0));
        assert_eq!(state.find("needle"), Some(0));
    }

    #[test]
    fn find_query_remembered_for_prefill() {
        let mut state = state_with_commands(&["COMMENT : needle"]);
        // Nothing to prefill before the first Find.
        assert_eq!(state.find_query(), "");
        assert_eq!(state.find("needle"), Some(0));
        assert_eq!(state.find_query(), "needle");
        // A not-found query is still the one to prefill (fix a typo
        // instead of retyping), and an empty submit keeps it.
        assert_eq!(state.find("absent"), None);
        assert_eq!(state.find_query(), "absent");
        assert_eq!(state.find(""), None);
        assert_eq!(state.find_query(), "absent");
    }

    #[test]
    fn find_empty_query_selects_nothing() {
        let mut state = state_with_commands(&["DELAY : 100", "COMMENT : needle"]);
        state.set_selection(&[1]);
        assert_eq!(state.find(""), None);
        assert_eq!(state.selection(), &[1]);
    }

    #[test]
    fn find_empty_case_and_literal_query() {
        // Empty query selects nothing; matching is case-insensitive
        // and literal (regex metachars are plain text); a miss leaves
        // selection and dirty untouched.
        let mut state =
            state_with_commands(&["COMMENT : a+b [x]", "COMMENT : Needle", "DELAY : 5"]);
        let dirty = state.dirty();
        assert_eq!(state.find(""), None);
        assert_eq!(state.find("NEEDLE"), Some(1));
        assert_eq!(state.find("a+b [x]"), Some(0));
        assert_eq!(state.find("a.*b"), None);
        assert_eq!(state.selection(), &[0]);
        assert_eq!(state.dirty(), dirty);
        // Empty document: even the empty query selects nothing.
        let mut empty = AppState::new();
        assert_eq!(empty.find(""), None);
        assert_eq!(empty.find("x"), None);
    }

    #[test]
    fn find_noop_while_transport_live() {
        // The Find prompt's OK callback bypasses menu dispatch, so
        // `find` must guard itself like `type_ahead`: if playback /
        // recording started while the prompt was up (global hotkey),
        // the owner is hidden+disabled for the whole transport and
        // the selection must not move underneath it.
        let mut state = state_with_commands(&["DELAY : 100", "COMMENT : needle here"]);
        state.set_selection(&[0]);
        state.set_transport_live(true);
        assert_eq!(state.find("needle"), None);
        assert_eq!(state.selection(), &[0]);
        state.set_transport_live(false);
        assert_eq!(state.find("needle"), Some(1));
    }

    #[test]
    fn find_repeat_with_stale_offset_restarts_from_top() {
        // The recorded match offset belongs to the document it was
        // found in. If the document was replaced since (open/new)
        // and the user happens to select the same row index, a
        // repeated query must not resume from the stale byte offset
        // and skip matches before it in the new document.
        let mut state = state_with_commands(&["COMMENT : xxxxxxxx needle", "COMMENT : needle"]);
        assert_eq!(state.find("needle"), Some(0));
        state.collection_mut().clear();
        for line in ["COMMENT : needle", "COMMENT : needle"] {
            for cmd in mcr::parse_multiline(line).unwrap() {
                state.collection_mut().add(cmd);
            }
        }
        state.set_selection(&[0]);
        assert_eq!(state.find("needle"), Some(0));
        // A genuine repeat (offset still holds the match) advances.
        assert_eq!(state.find("needle"), Some(1));
    }

    #[test]
    fn find_matches_the_display_spelling_of_a_row() {
        // The row shows the command name and formatted detail
        // columns; the serialization spells several of them
        // differently or not at all. Typing what the row reads
        // must find it — searching only the serialization missed
        // every one of these.
        let mut state = state_with_commands(&[
            "DELAY : 5",
            "ENDIF",
            "ENDREPEAT",
            "RASCONNECT : office",
            "WAIT FOR : Notepad : appear : 0 : 0",
            "SHUTDOWN : 4",
            "FIND PIXEL : 16711680 : 0 : 0 : 0 : 0 : 0 : 0",
            "Keyboard : A : KeyPress",
            "Mouse : R10 : R20 : Click : 0 : 0 : 0",
            "IF WINDOW EXISTS : My :: App : 0",
            "TYPE TEXT : hello{#crlf#}world",
        ]);
        for (query, row) in [
            ("END IF", 1),
            ("END REPEAT", 2),
            ("DIAL-UP/VPN", 3),
            ("DIAL-UP/VPN office", 3),
            ("WAIT FOR WINDOW", 4),
            ("WAIT FOR WINDOW Notepad appear", 4),
            ("SHUTDOWN Lock", 5),
            ("FF0000", 6),
            ("FIND PIXEL FF0000", 6),
            ("KeyPress \"A\"", 7),
            ("Rel X = 10", 8),
            ("Click Rel X = 10 Rel Y = 20", 8),
            // The caption as shown, not its escaped serialization.
            ("My : App", 9),
            // The text body as shown: the line break reads as the
            // one gap the single-line row flattens it to.
            ("hello world", 10),
            ("TYPE TEXT hello world", 10),
        ] {
            state.set_selection(&[0]);
            assert_eq!(state.find(query), Some(row), "{query:?}");
        }
    }

    #[test]
    fn find_still_matches_the_serialized_spelling() {
        // Display search is an addition, not a replacement: the
        // file spelling and fields no column shows stay findable.
        let mut state = state_with_commands(&[
            "DELAY : 5",
            "ENDIF",
            "RASCONNECT : office",
            "FIND PIXEL : 16711680 : 0 : 0 : 0 : 0 : 0 : 0",
            "TYPE TEXT : hello{#crlf#}world",
        ]);
        for (query, row) in [
            ("ENDIF", 1),
            ("RASCONNECT", 2),
            ("16711680", 3),
            ("{#crlf#}", 4),
        ] {
            state.set_selection(&[0]);
            assert_eq!(state.find(query), Some(row), "{query:?}");
        }
    }

    #[test]
    fn find_repeat_does_not_visit_a_row_twice_for_both_spellings() {
        // A word present in both the display text and the
        // serialization of one row is one occurrence: a repeat
        // advances to the next row instead of appearing to stick.
        // Two occurrences in the row still take two visits, and a
        // match only one spelling carries (the second row's
        // serialized keyword here) joins the same walk in row
        // order.
        let mut state = state_with_commands(&[
            "COMMENT : needle needle",
            "COMMENT : needle",
            "ENDIF",
            "ENDREPEAT",
        ]);
        assert_eq!(state.find("needle"), Some(0));
        assert_eq!(state.find("needle"), Some(0));
        assert_eq!(state.find("needle"), Some(1));
        assert_eq!(state.find("needle"), Some(0));
        // "END" is in both spellings of both rows: one visit each.
        assert_eq!(state.find("END"), Some(2));
        assert_eq!(state.find("END"), Some(3));
        assert_eq!(state.find("END"), Some(2));

        let mut state = state_with_commands(&[
            "COMMENT : rasconnect notes",
            "RASCONNECT : office",
            "DELAY : 5",
        ]);
        assert_eq!(state.find("rasconnect"), Some(0));
        assert_eq!(state.find("rasconnect"), Some(1));
        assert_eq!(state.find("rasconnect"), Some(0));
    }

    #[test]
    fn find_display_text_skips_empty_detail_columns() {
        // A row whose first detail column is empty still shows
        // its later columns (a wait with no caption, an open/copy
        // with only the second path filled in), and a detail that
        // starts with a space shows that space as part of the
        // column gap. Joining the columns verbatim put two spaces
        // between the name and the visible text, so typing the
        // row as it reads — one space — matched neither the
        // display text nor the serialization.
        let mut state = state_with_commands(&[
            "DELAY : 5",
            "WAIT FOR :  : appear : 0 : 0",
            "OPEN FILE :  : needle-args : 0",
            "COPY FILE :  : dest-needle.txt",
            "COMMENT :  leading-needle",
        ]);
        for (query, row) in [
            ("WAIT FOR WINDOW appear", 1),
            ("OPEN FILE needle-args", 2),
            ("COPY FILE dest-needle.txt", 3),
            ("COMMENT leading-needle", 4),
        ] {
            state.set_selection(&[0]);
            assert_eq!(state.find(query), Some(row), "{query:?}");
        }
        // Only the column edges are trimmed: a double space
        // inside one detail stays significant.
        let mut state = state_with_commands(&["COMMENT : a  b"]);
        assert_eq!(state.find("a  b"), Some(0));
        assert_eq!(state.find("a b"), None);
    }

    #[test]
    fn type_ahead_from_no_focus_starts_at_first_row() {
        // After open/new the list has neither focus nor selection;
        // incremental search must start at the first row, not after
        // it (navigate_key already treats "nothing focused" as an
        // edge). Skipping row 0 landed on the second DELAY.
        let mut s = state_with_commands(&["DELAY : 1", "COMMENT : x", "DELAY : 2"]);
        assert_eq!(s.current_index(), None);
        assert!(s.selection().is_empty());
        assert!(s.type_ahead("d"));
        assert_eq!(s.current_index(), Some(0));
        assert_eq!(s.selection(), &[0]);
    }

    #[test]
    fn bulk_ops_apply_to_selection() {
        let mut state = state_with_commands(&[
            "DELAY : 100",
            "DELAY : 5",
            "Mouse : 10 : 20 : Click : 0 : 0 : 0",
            "Mouse : C1 : C2 : Move : 0 : 0 : 0",
        ]);
        state.set_selection(&[0, 1, 2, 3]);
        // NotLess: only delays < 50 are reset to 50.
        state.bulk_set_delays(DelayResetMode::NotLess, 50);
        let delays: Vec<i32> = state
            .collection()
            .commands()
            .iter()
            .filter_map(|c| c.lock().unwrap().delay_milliseconds())
            .collect();
        assert_eq!(delays, vec![100, 50]);
        // Bulk edits never rebuild the list — the selection survives.
        // Deliberate deviation: they DO dirty a clean document (the
        // specified handler never set `WasChanged`, silently losing
        // the change on close).
        assert_eq!(state.selection(), &[0, 1, 2, 3]);
        let mut clean = state_with_commands(&["DELAY : 100", "DELAY : 5"]);
        mark_saved(&mut clean);
        clean.set_selection(&[0, 1]);
        clean.bulk_set_delays(DelayResetMode::All, 50);
        assert!(clean.dirty(), "bulk delay change must prompt on close");
        assert_eq!(clean.selection(), &[0, 1]);
        state.bulk_shift_coords(true, 7);
        // Mouse row 2 shifted +7 X; row 3 is RelativeToCurrentMousePosition -> skipped.
        let mouse_x: Vec<i32> = state
            .collection()
            .commands()
            .iter()
            .filter_map(|c| {
                let g = c.lock().unwrap();
                g.describe()
                    .get(2)
                    .and_then(|s| s.strip_prefix("X = "))
                    .and_then(|v| v.parse().ok())
            })
            .collect();
        assert_eq!(mouse_x, vec![17]);
    }

    #[test]
    fn bulk_delay_edit_is_one_undo_step() {
        // A bulk edit rewrites many rows at once; without its own
        // undo entry Ctrl+Z skipped past it and undid (deleted) an
        // earlier insert instead of reverting the delays.
        let mut state = state_with_commands(&["DELAY : 100", "DELAY : 5", "COMMENT : x"]);
        mark_saved(&mut state);
        state.set_selection(&[0, 1]);
        state.bulk_set_delays(DelayResetMode::All, 50);
        assert_eq!(delay_values(&state), vec![50, 50]);
        assert!(state.dirty());
        assert!(state.undo(), "bulk edit must be undoable");
        assert_eq!(delay_values(&state), vec![100, 5]);
        assert_eq!(state.collection().len(), 3, "undo must not delete rows");
        assert!(!state.dirty(), "undo back to the saved content is clean");
        assert_eq!(state.selection(), &[0, 1]);
        assert!(state.redo());
        assert_eq!(delay_values(&state), vec![50, 50]);
        assert!(state.dirty());
    }

    #[test]
    fn bulk_shift_coords_is_one_undo_step() {
        let mut state = state_with_commands(&["Mouse : 10 : 20 : Click : 0 : 0 : 0"]);
        mark_saved(&mut state);
        state.set_selection(&[0]);
        state.bulk_shift_coords(true, 7);
        assert!(state.dirty());
        assert!(state.undo());
        assert!(!state.dirty(), "undo back to the saved content is clean");
        assert!(state.redo());
        assert!(state.dirty());
        let line = state.collection().get(0).unwrap().lock().unwrap().to_line();
        assert!(line.contains("17"), "redo re-applies the shift: {line}");
    }

    #[test]
    fn bulk_edit_after_undo_truncates_redo_but_no_change_bulk_keeps_it() {
        let mut state = state_with_commands(&["DELAY : 100", "DELAY : 5"]);
        state.set_selection(&[1]);
        state.delete_selected(false);
        assert!(state.undo(), "restore the deleted row; redo pending");
        assert!(state.undo_engine().redo_enabled());
        // A bulk edit that changes nothing is not a new edit: the
        // pending redo survives it.
        state.set_selection(&[0]);
        state.bulk_set_delays(DelayResetMode::All, 100);
        assert!(
            state.undo_engine().redo_enabled(),
            "no-change bulk edit must keep the redo tail"
        );
        // A real bulk edit is a new edit: redoing the old delete
        // afterwards would remove a row the user just edited.
        state.bulk_set_delays(DelayResetMode::All, 50);
        assert!(
            !state.undo_engine().redo_enabled(),
            "real bulk edit must truncate the redo tail"
        );
        assert_eq!(delay_values(&state), vec![50, 5]);
        assert!(state.undo());
        assert_eq!(delay_values(&state), vec![100, 5]);
        assert!(state.redo());
        assert_eq!(delay_values(&state), vec![50, 5]);
        assert_eq!(state.collection().len(), 2);
    }

    /// `(pause, randomize, randomize_ms)` of the DELAY row at `index`,
    /// via its edit-dialog fields — the only view that shows the
    /// dormant randomize tail `to_line()` omits when randomize is off.
    fn delay_fields_of(state: &AppState, index: usize) -> (i32, bool, i32) {
        use openrecorder_engine::command::EditDialogFields;
        match state
            .collection()
            .get(index)
            .unwrap()
            .lock()
            .unwrap()
            .edit_dialog_fields()
        {
            Some(EditDialogFields::Delay(f)) => (
                f.pause_in_milliseconds,
                f.randomize,
                f.randomize_milliseconds,
            ),
            other => panic!("row {index} is not a DELAY: {other:?}"),
        }
    }

    #[test]
    fn bulk_delay_undo_redo_restore_dormant_randomize_ms() {
        // `DELAY : 5 : 0 : 999` carries a dormant randomize tail the
        // serialized line drops. Undoing a bulk edit must restore
        // the row as it was in the editor, not as its line re-parses.
        let mut state = state_with_commands(&["DELAY : 5 : 0 : 999", "DELAY : 7 : 1 : 42"]);
        mark_saved(&mut state);
        state.set_selection(&[0, 1]);
        state.bulk_set_delays(DelayResetMode::All, 50);
        assert_eq!(delay_fields_of(&state, 0), (50, false, 999));
        assert!(state.undo(), "undo bulk edit");
        assert_eq!(delay_fields_of(&state, 0), (5, false, 999));
        assert_eq!(delay_fields_of(&state, 1), (7, true, 42));
        assert!(!state.dirty(), "undo back to the saved content is clean");
        assert!(state.redo(), "redo bulk edit");
        assert_eq!(delay_fields_of(&state, 0), (50, false, 999));
        assert_eq!(delay_fields_of(&state, 1), (50, true, 42));
        assert!(state.undo(), "undo again");
        assert_eq!(delay_fields_of(&state, 0), (5, false, 999));
    }

    #[test]
    fn bulk_shift_coords_undo_redo_restore_exact_mouse_fields() {
        // Dormant mouse fields (wheel delta on a Click, ignore-XY)
        // survive a coordinate shift + undo/redo round-trip exactly.
        // The parser normalizes a non-wheel row's wheel delta to 0,
        // but the edit dialog can carry a stale one into the row
        // (event switched away from Wheel), and `to_line()` emits
        // it — so a re-parsed undo payload silently zeroes it.
        let mut state = state_with_commands(&["Mouse : R10 : R20 : Click : 0 : 1 : 3"]);
        {
            use openrecorder_engine::command::{EditDialogFields, MouseDialogFields};
            use openrecorder_engine::primitives::CoordinatesMode;
            let cmd = state.collection().get(0).cloned().unwrap();
            cmd.lock()
                .unwrap()
                .apply_edit_dialog_fields(&EditDialogFields::Mouse(MouseDialogFields {
                    mouse_x: 10,
                    mouse_y: 20,
                    mouse_event_code: MouseEventCodes::Click,
                    wheel_delta: 5,
                    use_current_position_ignore_xy: true,
                    coordinates_mode: CoordinatesMode::RelativeToForegroundWnd,
                    randomize_coordinates_by: 3,
                }));
        }
        mark_saved(&mut state);
        state.set_selection(&[0]);
        state.bulk_shift_coords(true, 7);
        assert_eq!(
            state.collection().get(0).unwrap().lock().unwrap().to_line(),
            "Mouse : R17 : R20 : Click : 5 : 1 : 3"
        );
        assert!(state.undo());
        assert_eq!(
            state.collection().get(0).unwrap().lock().unwrap().to_line(),
            "Mouse : R10 : R20 : Click : 5 : 1 : 3"
        );
        assert!(!state.dirty());
        assert!(state.redo());
        assert_eq!(
            state.collection().get(0).unwrap().lock().unwrap().to_line(),
            "Mouse : R17 : R20 : Click : 5 : 1 : 3"
        );
    }

    #[test]
    fn delete_undo_restores_dormant_randomize_ms() {
        // Same re-parse loss as the bulk edit: the delete payload is
        // the serialized line, which omits the dormant tail.
        let mut state = state_with_commands(&["DELAY : 5 : 0 : 999", "COMMENT : x"]);
        mark_saved(&mut state);
        state.set_selection(&[0]);
        state.delete_selected(false);
        assert_eq!(state.collection().len(), 1);
        assert!(state.undo(), "undo delete");
        assert_eq!(delay_fields_of(&state, 0), (5, false, 999));
        assert!(!state.dirty(), "undo back to the saved content is clean");
        assert!(state.redo(), "redo delete");
        assert_eq!(state.collection().len(), 1);
        assert!(state.undo(), "undo delete again");
        assert_eq!(delay_fields_of(&state, 0), (5, false, 999));
    }

    #[test]
    fn paste_replace_and_add_redo_restore_dormant_randomize_ms() {
        // Paste over a multi-selection (replace entry): undo must
        // bring back the replaced row with its dormant tail.
        let mut state = state_with_commands(&["DELAY : 5 : 0 : 999", "COMMENT : x"]);
        state.set_selection(&[0, 1]);
        state.set_clipboard_text("DELAY : 1\n");
        state.paste();
        assert_eq!(delay_values(&state), vec![1]);
        assert!(state.undo(), "undo replace");
        assert_eq!(delay_fields_of(&state, 0), (5, false, 999));
        assert_eq!(state.collection().len(), 2);
        // Plain paste (add entry): redo re-inserts the pasted row —
        // its dormant tail must survive that re-insert too.
        let mut state = state_with_commands(&["COMMENT : x"]);
        state.set_clipboard_text("DELAY : 5 : 0 : 999\n");
        state.paste();
        assert_eq!(delay_fields_of(&state, 1), (5, false, 999));
        assert!(state.undo(), "undo paste");
        assert_eq!(state.collection().len(), 1);
        assert!(state.redo(), "redo paste");
        assert_eq!(delay_fields_of(&state, 1), (5, false, 999));
    }

    #[test]
    fn delete_undo_restores_dormant_wait_for_user_hotkey() {
        // Editing a WAIT FOR USER row from hotkey mode to
        // wait-for-anything keeps the chosen chord dormant in the
        // row (the dialog apply guard writes key/modifiers only in
        // hotkey mode) and `to_line()` still emits it — but the
        // parser does not read the chord back when anything=1, and
        // applying the field snapshot skips it for the same reason.
        // Restoring a delete by re-parse therefore reset the chord
        // to the parser defaults; undo must bring back the exact
        // row, dormant chord included.
        use openrecorder_engine::command::{EditDialogFields, WaitForUserDialogFields};
        let mut state = state_with_commands(&["WAIT FOR USER : 120 : 2 : 0 : 0", "COMMENT : x"]);
        let cmd = state.collection().get(0).cloned().unwrap();
        cmd.lock()
            .unwrap()
            .apply_edit_dialog_fields(&EditDialogFields::WaitForUser(WaitForUserDialogFields {
                wait_for_anything: true,
                key: 120,
                modifiers: HotkeyModifiers(2),
                pause_in_milliseconds: 0,
            }));
        let wait_fields = |state: &AppState| match state
            .collection()
            .get(0)
            .unwrap()
            .lock()
            .unwrap()
            .edit_dialog_fields()
        {
            Some(EditDialogFields::WaitForUser(f)) => (f.wait_for_anything, f.key, f.modifiers.0),
            other => panic!("row 0 is not WAIT FOR USER: {other:?}"),
        };
        assert_eq!(wait_fields(&state), (true, 120, 2));
        mark_saved(&mut state);
        state.set_selection(&[0]);
        state.delete_selected(false);
        assert_eq!(state.collection().len(), 1);
        assert!(state.undo(), "undo delete");
        assert_eq!(wait_fields(&state), (true, 120, 2));
        assert!(!state.dirty(), "undo back to the saved content is clean");
        assert!(state.redo(), "redo delete");
        assert_eq!(state.collection().len(), 1);
        assert!(state.undo(), "undo delete again");
        assert_eq!(wait_fields(&state), (true, 120, 2));
    }

    #[test]
    fn delete_undo_restores_rows_whose_line_spans_payload_lines() {
        // A PLAY MACRO filename may contain a newline (a legal
        // filename picked from disk); its `to_line()` writes it
        // raw, so the joined delete payload gains a line and
        // re-parsing invents an extra BREAKPOINT row while
        // truncating the filename — shifting even the fieldless
        // ELSE row's slot. Undo must restore the exact rows.
        use openrecorder_engine::command::{EditDialogFields, PlayMacroDialogFields};
        let mut state = state_with_commands(&["ELSE", "PLAY MACRO : a.mcr", "COMMENT : x"]);
        let cmd = state.collection().get(1).cloned().unwrap();
        cmd.lock()
            .unwrap()
            .apply_edit_dialog_fields(&EditDialogFields::PlayMacro(PlayMacroDialogFields {
                filename: "a\nBREAKPOINT".to_string(),
            }));
        state.set_selection(&[0, 1]);
        state.delete_selected(false);
        assert_eq!(state.collection().len(), 1);
        assert!(state.undo(), "undo delete");
        assert_eq!(state.collection().len(), 3);
        let lines: Vec<String> = state
            .collection()
            .commands()
            .iter()
            .map(|c| c.lock().unwrap().to_line())
            .collect();
        assert_eq!(
            lines,
            vec![
                "ELSE".to_string(),
                "PLAY MACRO : a\nBREAKPOINT".to_string(),
                "COMMENT : x".to_string(),
            ]
        );
        assert!(state.redo(), "redo delete");
        assert_eq!(state.collection().len(), 1);
        assert!(state.undo(), "undo delete again");
        assert_eq!(state.collection().len(), 3);
    }

    #[test]
    fn delete_undo_clones_duplicated_snapshot_row_instead_of_reparsing() {
        // The same row object twice in the document (however it got
        // there) makes the delete entry's snapshot hold one object
        // in two slots, so restoring the exact objects would alias
        // two rows to one command. The restore must clone each
        // slot instead: re-parsing the joined payload invents a
        // BREAKPOINT row from the multiline filename and truncates
        // both filenames.
        use openrecorder_engine::command::{EditDialogFields, PlayMacroDialogFields};
        let mut state = state_with_commands(&["PLAY MACRO : a.mcr", "COMMENT : x"]);
        let play = state.collection().get(0).cloned().unwrap();
        play.lock()
            .unwrap()
            .apply_edit_dialog_fields(&EditDialogFields::PlayMacro(PlayMacroDialogFields {
                filename: "a\nBREAKPOINT".to_string(),
            }));
        state.collection_mut().add(play);
        state.set_selection(&[0, 2]);
        state.delete_selected(false);
        assert_eq!(state.collection().len(), 1);
        assert!(state.undo(), "undo delete");
        assert_eq!(state.collection().len(), 3);
        let lines: Vec<String> = state
            .collection()
            .commands()
            .iter()
            .map(|c| c.lock().unwrap().to_line())
            .collect();
        assert_eq!(
            lines,
            vec![
                "PLAY MACRO : a\nBREAKPOINT".to_string(),
                "COMMENT : x".to_string(),
                "PLAY MACRO : a\nBREAKPOINT".to_string(),
            ]
        );
        let first = state.collection().get(0).cloned().unwrap();
        let second = state.collection().get(2).cloned().unwrap();
        assert!(
            !Arc::ptr_eq(&first, &second),
            "restored slots must not alias one row object"
        );
        first
            .lock()
            .unwrap()
            .apply_edit_dialog_fields(&EditDialogFields::PlayMacro(PlayMacroDialogFields {
                filename: "b.mcr".to_string(),
            }));
        assert_eq!(
            second.lock().unwrap().to_line(),
            "PLAY MACRO : a\nBREAKPOINT",
            "editing one restored slot must not rewrite the other"
        );
    }

    #[test]
    fn delete_undo_clones_snapshot_row_already_back_in_document() {
        // A snapshot row already back in the document when its
        // delete is undone (the document was replaced under the
        // entry, or the inverse removal found nothing) cannot be
        // restored as the exact object without aliasing. That slot
        // must be cloned exactly — dormant WAIT FOR USER chord
        // included — and its neighbours restored as themselves,
        // not by re-parsing the joined payload (which invents a
        // BREAKPOINT from the multiline filename, shifts the
        // fieldless ELSE slot, and resets the dormant chord).
        use openrecorder_engine::command::{
            EditDialogFields, PlayMacroDialogFields, WaitForUserDialogFields,
        };
        let mut state = state_with_commands(&[
            "WAIT FOR USER : 120 : 2 : 0 : 0",
            "PLAY MACRO : a.mcr",
            "ELSE",
            "COMMENT : x",
        ]);
        let wait = state.collection().get(0).cloned().unwrap();
        wait.lock()
            .unwrap()
            .apply_edit_dialog_fields(&EditDialogFields::WaitForUser(WaitForUserDialogFields {
                wait_for_anything: true,
                key: 120,
                modifiers: HotkeyModifiers(2),
                pause_in_milliseconds: 0,
            }));
        state
            .collection()
            .get(1)
            .cloned()
            .unwrap()
            .lock()
            .unwrap()
            .apply_edit_dialog_fields(&EditDialogFields::PlayMacro(PlayMacroDialogFields {
                filename: "a\nBREAKPOINT".to_string(),
            }));
        state.set_selection(&[0, 1, 2]);
        state.delete_selected(false);
        assert_eq!(state.collection().len(), 1);
        // The deleted WAIT row is back in the document before the
        // undo runs.
        state.collection_mut().add(wait.clone());
        assert!(state.undo(), "undo delete");
        assert_eq!(state.collection().len(), 5);
        let lines: Vec<String> = state
            .collection()
            .commands()
            .iter()
            .map(|c| c.lock().unwrap().to_line())
            .collect();
        assert_eq!(
            lines,
            vec![
                "WAIT FOR USER : 120 : 2 : 1 : 0".to_string(),
                "PLAY MACRO : a\nBREAKPOINT".to_string(),
                "ELSE".to_string(),
                "COMMENT : x".to_string(),
                "WAIT FOR USER : 120 : 2 : 1 : 0".to_string(),
            ]
        );
        let restored = state.collection().get(0).cloned().unwrap();
        assert!(
            !Arc::ptr_eq(&restored, &wait),
            "the restored slot must be a clone, not the live row object"
        );
        let wait_fields = |cmd: &SharedCommand| match cmd.lock().unwrap().edit_dialog_fields() {
            Some(EditDialogFields::WaitForUser(f)) => (f.wait_for_anything, f.key, f.modifiers.0),
            other => panic!("row is not WAIT FOR USER: {other:?}"),
        };
        assert_eq!(wait_fields(&restored), (true, 120, 2));
        assert_eq!(wait_fields(&wait), (true, 120, 2));
    }

    #[test]
    fn restore_payload_rows_mismatched_fields_restores_exact_snapshot() {
        // No constructor produces a field snapshot whose length
        // differs from the row snapshot (both derive from the
        // same rows), but the restore must not discard exact
        // rows for a joined re-parse if one ever did: the
        // snapshot defines the rows, and a missing field slot
        // leaves that exact object's state as logged. The
        // joined payload here spans an extra line (multiline
        // filename), so re-parsing it would invent a
        // BREAKPOINT row and truncate the filename.
        use openrecorder_engine::command::{EditDialogFields, PlayMacroDialogFields};
        let state = state_with_commands(&["COMMENT : live"]);
        let snapshot = mcr::parse_multiline("ELSE\nPLAY MACRO : a.mcr").unwrap();
        snapshot[1]
            .lock()
            .unwrap()
            .apply_edit_dialog_fields(&EditDialogFields::PlayMacro(PlayMacroDialogFields {
                filename: "a\nBREAKPOINT".to_string(),
            }));
        let payload = AppState::serialize_joined(&snapshot);
        for fields in [Vec::new(), vec![None], vec![None, None, None]] {
            let rows = state.restore_payload_rows(&payload, &fields, &snapshot);
            assert_eq!(rows.len(), 2, "fields len {}", fields.len());
            assert_eq!(rows[0].0, 0);
            assert_eq!(rows[1].0, 1);
            assert!(Arc::ptr_eq(&rows[0].1, &snapshot[0]));
            assert!(Arc::ptr_eq(&rows[1].1, &snapshot[1]));
            assert_eq!(
                rows[1].1.lock().unwrap().to_line(),
                "PLAY MACRO : a\nBREAKPOINT"
            );
        }
    }

    #[test]
    fn restore_payload_rows_empty_snapshot_restores_nothing() {
        // An empty snapshot with a non-empty payload (a recording
        // adopt whose recorded rows left the merged document)
        // must not re-parse the joined payload: its lines cannot
        // distinguish the multiline filename below from an extra
        // BREAKPOINT row, so restoring from text would invent a
        // row and truncate the filename. Restoring nothing is
        // the fail-safe; an empty payload restores nothing too.
        let state = state_with_commands(&["COMMENT : live"]);
        let rows = state.restore_payload_rows("PLAY MACRO : a\nBREAKPOINT\nELSE", &[], &[]);
        assert!(rows.is_empty());
        assert!(state.restore_payload_rows("", &[], &[]).is_empty());
    }

    #[test]
    fn delete_undo_clones_copy_file_row_whose_source_spans_lines() {
        // A COPY FILE source filename may contain a newline (a
        // legal filename picked from disk); its `to_line()` writes
        // it raw before the destination field, so the first line
        // alone ("COPY FILE : a") does not parse back — the
        // destination field is missing — and the continuation is
        // not a command either. When that slot cannot restore as
        // the exact object (the same object is still live at the
        // end of the document), cloning by line alone fails and
        // the slot used to be skipped: the row was lost and its
        // non-contiguous neighbours were paired with the wrong
        // original indices, landing the last neighbour in the
        // skipped row's place. The clone must come back exact
        // from the logged field snapshot instead.
        use openrecorder_engine::command::{CopyFileDialogFields, EditDialogFields};
        let mut state = state_with_commands(&[
            "COMMENT : a",
            "COMMENT : s1",
            "COPY FILE : a.mcr : dest.mcr",
            "COMMENT : s2",
            "COMMENT : c",
        ]);
        let copy = state.collection().get(2).cloned().unwrap();
        copy.lock()
            .unwrap()
            .apply_edit_dialog_fields(&EditDialogFields::CopyFile(CopyFileDialogFields {
                from_filename: "a\nBREAKPOINT".to_string(),
                to_filename: "dest.mcr".to_string(),
            }));
        // The same object stays live past the deleted selection.
        state.collection_mut().add(copy.clone());
        state.set_selection(&[0, 2, 4]);
        state.delete_selected(false);
        assert_eq!(state.collection().len(), 3);
        assert!(state.undo(), "undo delete");
        let lines: Vec<String> = state
            .collection()
            .commands()
            .iter()
            .map(|c| c.lock().unwrap().to_line())
            .collect();
        assert_eq!(
            lines,
            vec![
                "COMMENT : a".to_string(),
                "COMMENT : s1".to_string(),
                "COPY FILE : a\nBREAKPOINT : dest.mcr".to_string(),
                "COMMENT : s2".to_string(),
                "COMMENT : c".to_string(),
                "COPY FILE : a\nBREAKPOINT : dest.mcr".to_string(),
            ]
        );
        assert_eq!(state.selection(), &[0, 2, 4]);
        let restored = state.collection().get(2).cloned().unwrap();
        assert!(
            !Arc::ptr_eq(&restored, &copy),
            "the restored slot must be a clone, not the live row object"
        );
        // Redo removes exactly the restored rows; a second undo
        // brings the same three back at the same indices.
        assert!(state.redo(), "redo delete");
        assert_eq!(state.collection().len(), 3);
        assert!(state.undo(), "undo delete again");
        assert_eq!(state.collection().len(), 6);
        assert_eq!(state.selection(), &[0, 2, 4]);
    }

    #[test]
    fn restore_payload_rows_readback_mismatch_clones_from_own_fields() {
        // A logged field snapshot that does not read back on the
        // clone (here a mismatched variant — no constructor
        // produces one, both snapshots derive from the same
        // rows, but the restore must fail safe) must not drop
        // the slot when the snapshot row's own fields clone it
        // exactly. The COPY FILE source spans lines, so its
        // line does not parse back and the clone goes through
        // the default-row path whose read-back check rejected
        // the mismatched snapshot; the row was lost while its
        // non-contiguous neighbours restored around the hole.
        // The exact row must come back at its own index, with
        // the neighbours keeping theirs.
        use openrecorder_engine::command::{
            CommentDialogFields, CopyFileDialogFields, EditDialogFields, PlayMacroDialogFields,
        };
        let snapshot =
            mcr::parse_multiline("COMMENT : a\nCOPY FILE : a.mcr : dest.mcr\nCOMMENT : c").unwrap();
        snapshot[1]
            .lock()
            .unwrap()
            .apply_edit_dialog_fields(&EditDialogFields::CopyFile(CopyFileDialogFields {
                from_filename: "a\nBREAKPOINT".to_string(),
                to_filename: "dest.mcr".to_string(),
            }));
        // Survivors plus the snapshot COPY row still live, so
        // that slot must clone rather than restore exact.
        let mut state = state_with_commands(&["COMMENT : s1", "COMMENT : s2"]);
        state.collection_mut().add(snapshot[1].clone());
        let fields = vec![
            Some(EditDialogFields::Comment(CommentDialogFields {
                text: "a".to_string(),
            })),
            Some(EditDialogFields::PlayMacro(PlayMacroDialogFields {
                filename: "other.mcr".to_string(),
            })),
            Some(EditDialogFields::Comment(CommentDialogFields {
                text: "c".to_string(),
            })),
        ];
        let payload = AppState::serialize_joined(&snapshot);
        let restored = state.restore_payload_rows(&payload, &fields, &snapshot);
        assert_eq!(
            restored.iter().map(|(slot, _)| *slot).collect::<Vec<_>>(),
            vec![0, 1, 2],
            "no slot may drop out of the restore"
        );
        let (cmds, indices) = AppState::split_restored_rows(restored, &[0, 2, 4]);
        assert_eq!(indices, vec![0, 2, 4]);
        let (_, positions) = state.restore_deleted_rows(&cmds, &indices, 0);
        assert_eq!(positions, vec![0, 2, 4]);
        let lines: Vec<String> = state
            .collection()
            .commands()
            .iter()
            .map(|c| c.lock().unwrap().to_line())
            .collect();
        assert_eq!(
            lines,
            vec![
                "COMMENT : a".to_string(),
                "COMMENT : s1".to_string(),
                "COPY FILE : a\nBREAKPOINT : dest.mcr".to_string(),
                "COMMENT : s2".to_string(),
                "COMMENT : c".to_string(),
                "COPY FILE : a\nBREAKPOINT : dest.mcr".to_string(),
            ]
        );
        assert!(
            !Arc::ptr_eq(&cmds[1], &snapshot[1]),
            "the restored slot must be a clone, not the live row object"
        );
    }

    #[test]
    fn edit_replace_then_undo_redo_delete_restores_row_once() {
        // Insert a FIND IMAGE row (its edit dialog replaces the
        // row object on OK), delete it together with two
        // non-contiguous neighbours, undo the delete, then edit
        // the restored row so its object is swapped. Walking the
        // insert entries back and forth must keep every entry
        // pointing at the live object: redoing the delete removes
        // the row (not just its neighbours), and undoing it again
        // restores each row once at its original index — never a
        // duplicate clone of a row that is still live, and never
        // a neighbour shifted into the edited row's place.
        let mut state = state_with_commands(&["COMMENT : a", "COMMENT : s1"]);
        state.set_current_index(Some(1));
        let _ = state.insert_command("FindImageCommand");
        state.confirm_dialog();
        state.set_clipboard_text("COMMENT : s2\r\nCOMMENT : c\r\n");
        state.paste();
        assert_eq!(
            names(&state),
            vec!["COMMENT", "COMMENT", "FIND IMAGE", "COMMENT", "COMMENT"]
        );
        state.set_selection(&[0, 2, 4]);
        state.delete_selected(false);
        assert_eq!(names(&state), vec!["COMMENT", "COMMENT"]);
        assert!(state.undo(), "undo delete");
        assert_eq!(state.collection().len(), 5);
        // Edit the restored FIND IMAGE row: the dialog swaps in a
        // fresh row object.
        let _ = state.edit_command(2);
        let edited = mcr::parse_multiline("FIND IMAGE :  : 0 : 7 : ")
            .unwrap()
            .remove(0);
        state.replace_command(2, edited);
        state.confirm_dialog();
        assert!(state.undo(), "undo paste");
        assert!(state.undo(), "undo insert");
        assert_eq!(names(&state), vec!["COMMENT", "COMMENT"]);
        assert!(state.redo(), "redo insert");
        assert!(state.redo(), "redo paste");
        assert_eq!(state.collection().len(), 5);
        assert!(state.redo(), "redo delete");
        assert_eq!(
            state.collection().to_lines(),
            "COMMENT : s1\nCOMMENT : s2\n",
            "redo delete must remove the edited row too"
        );
        assert!(state.undo(), "undo delete again");
        assert_eq!(state.collection().len(), 5);
        assert_eq!(names(&state)[2], "FIND IMAGE");
        assert_eq!(state.selection(), &[0, 2, 4]);
    }

    #[test]
    fn calc_duration_sums_selected_delays() {
        let mut state = state_with_commands(&["DELAY : 100", "COMMENT : x", "DELAY : 250"]);
        state.set_selection(&[0, 2]);
        assert_eq!(
            state.calc_duration(),
            "The total duration is 350 milliseconds"
        );
        state.set_selection(&[1]);
        assert_eq!(state.calc_duration(), "No 'delays' found in the selection");

        // A selected DELAY whose total is exactly 0 still IS a delay in
        // the selection — reporting "No 'delays' found" for a lone
        // `DELAY : 0` (the insert default) or a +100/-100 pair is wrong.
        let mut zero = state_with_commands(&["DELAY : 0", "COMMENT : x"]);
        zero.set_selection(&[0]);
        assert_eq!(zero.calc_duration(), "The total duration is 0 milliseconds");
        let mut cancelling = state_with_commands(&["DELAY : 100", "DELAY : -100"]);
        cancelling.set_selection(&[0, 1]);
        assert_eq!(
            cancelling.calc_duration(),
            "The total duration is 0 milliseconds"
        );
    }

    // ---------- undo edge cases ----------

    #[test]
    fn undo_of_add_after_move_removes_inserted_row_not_neighbour() {
        // The move is its own undo entry: the first undo un-moves
        // the ELSE, the second reaches the logged add and removes
        // the inserted row — never the innocent DELAY that slid
        // into the logged index while the ELSE was moved.
        let mut state = state_with_commands(&["DELAY : 1", "DELAY : 2"]);
        state.set_selection(&[1]);
        state.set_current_index(Some(1));
        let _ = state.insert_command("ELSE"); // appended at 2, logged
        state.set_selection(&[2]);
        let _ = state.move_selected(-1); // ELSE 2 -> 1
        assert_eq!(
            state.collection().to_lines(),
            "DELAY : 1\nELSE\nDELAY : 2\n"
        );
        assert!(state.undo()); // un-move
        assert_eq!(
            state.collection().to_lines(),
            "DELAY : 1\nDELAY : 2\nELSE\n"
        );
        assert!(state.undo()); // undo the insert
        assert_eq!(state.collection().to_lines(), "DELAY : 1\nDELAY : 2\n");
        // Redo re-inserts at the logged index, then re-applies the move.
        assert!(state.redo());
        assert_eq!(
            state.collection().to_lines(),
            "DELAY : 1\nDELAY : 2\nELSE\n"
        );
        assert!(state.redo());
        assert_eq!(
            state.collection().to_lines(),
            "DELAY : 1\nELSE\nDELAY : 2\n"
        );
    }

    #[test]
    fn move_after_undo_clears_redo_and_is_itself_undoable() {
        // Moving the restored COMMENT is a new logged action, so
        // the pending redo of its delete is truncated (standard
        // undo semantics) instead of deleting the row at a stale
        // index; the move itself undo/redoes cleanly.
        let mut state = state_with_commands(&["DELAY : 1", "COMMENT : b", "DELAY : 3"]);
        state.set_selection(&[1]);
        state.delete_selected(false);
        assert!(state.undo());
        state.set_selection(&[1]);
        let _ = state.move_selected(1); // COMMENT 1 -> 2
        assert_eq!(
            state.collection().to_lines(),
            "DELAY : 1\nDELAY : 3\nCOMMENT : b\n"
        );
        assert!(!state.redo());
        assert!(state.undo()); // un-move
        assert_eq!(
            state.collection().to_lines(),
            "DELAY : 1\nCOMMENT : b\nDELAY : 3\n"
        );
        assert!(state.redo()); // re-move
        assert_eq!(
            state.collection().to_lines(),
            "DELAY : 1\nDELAY : 3\nCOMMENT : b\n"
        );
    }

    #[test]
    fn undo_of_add_after_edit_removes_edited_row_not_duplicate_on_redo() {
        // Insert logs the pre-edit payload; a later edit-dialog OK
        // (batch-3 dialogs replace the row's Arc) changes the row so
        // its serialization no longer matches the logged payload.
        // Undo must still remove that row (the specified removes by
        // position) — a payload-only match no-ops, leaving the edited
        // row behind, and redo then inserts a second copy.
        let mut state = state_with_commands(&["COMMENT : keep"]);
        state.set_current_index(Some(0));
        let _ = state.insert_command("DelayCommand");
        state.confirm_dialog();
        assert_eq!(state.collection().len(), 2);
        // Edit the inserted row through the replace-Arc dialog path.
        let _ = state.edit_command(1);
        let edited = mcr::parse_multiline("DELAY : 500").unwrap().remove(0);
        state.replace_command(1, edited);
        state.confirm_dialog();
        assert_eq!(
            state.collection().to_lines(),
            "COMMENT : keep\nDELAY : 500\n"
        );
        assert!(state.undo());
        assert_eq!(state.collection().to_lines(), "COMMENT : keep\n");
        // Redo re-inserts the logged payload exactly once.
        assert!(state.redo());
        assert_eq!(state.collection().len(), 2);
        assert_eq!(names(&state), vec!["COMMENT", "DELAY"]);
    }

    #[test]
    fn redo_of_delete_after_editing_restored_row_removes_it() {
        // Same hazard mirrored: delete -> undo restores the row ->
        // edit the restored row -> redo must delete it again, not
        // no-op on the payload mismatch and leave it behind.
        let mut state = state_with_commands(&["DELAY : 1", "COMMENT : b"]);
        state.set_selection(&[1]);
        state.delete_selected(false);
        assert!(state.undo());
        assert_eq!(state.collection().len(), 2);
        let _ = state.edit_command(1);
        let edited = mcr::parse_multiline("COMMENT : edited").unwrap().remove(0);
        state.replace_command(1, edited);
        state.confirm_dialog();
        assert!(state.redo());
        assert_eq!(state.collection().to_lines(), "DELAY : 1\n");
    }

    #[test]
    fn undo_of_add_after_delete_undo_restore_removes_restored_row() {
        // Paste logs AddCommands for both rows; deleting one pasted
        // row and undoing the delete restores it as a FRESH Arc, so
        // the earlier Add entry's identity for that row is dead.
        // Undoing the paste must still remove both rows (the
        // specified removes by position) — removing only the
        // surviving identity leaves the restored row behind, and
        // redoing the paste then duplicates it.
        let mut state = AppState::new();
        state.set_clipboard_text("DELAY : 1\r\nCOMMENT : b\r\n");
        state.paste();
        assert_eq!(state.collection().to_lines(), "DELAY : 1\nCOMMENT : b\n");
        state.set_selection(&[0]);
        state.delete_selected(false);
        assert_eq!(state.collection().to_lines(), "COMMENT : b\n");
        // Undo the delete: DELAY returns as a fresh row object.
        assert!(state.undo());
        assert_eq!(state.collection().to_lines(), "DELAY : 1\nCOMMENT : b\n");
        // Undo the paste: BOTH pasted rows go.
        assert!(state.undo());
        assert_eq!(state.collection().to_lines(), "");
        // Redo the paste: exactly the two rows, no duplicate DELAY.
        assert!(state.redo());
        assert_eq!(state.collection().to_lines(), "DELAY : 1\nCOMMENT : b\n");
        // Redo the delete: the DELAY goes again.
        assert!(state.redo());
        assert_eq!(state.collection().to_lines(), "COMMENT : b\n");
    }

    #[test]
    fn redo_of_delete_after_redo_add_and_edit_removes_row() {
        // Mirror hazard: paste -> delete -> undo delete -> undo
        // paste -> redo paste re-inserts a fresh Arc; editing it
        // replaces the Arc again. Redoing the delete must still
        // remove that row — its logged identity points at the
        // long-gone restore and the payload no longer matches the
        // edited serialization, so it used to no-op.
        let mut state = AppState::new();
        state.set_clipboard_text("COMMENT : b\r\n");
        state.paste();
        state.set_selection(&[0]);
        state.delete_selected(false);
        assert!(state.undo()); // undo delete
        assert!(state.undo()); // undo paste
        assert!(state.collection().is_empty());
        assert!(state.redo()); // redo paste
        assert_eq!(state.collection().to_lines(), "COMMENT : b\n");
        let _ = state.edit_command(0);
        let edited = mcr::parse_multiline("COMMENT : edited").unwrap().remove(0);
        state.replace_command(0, edited);
        state.confirm_dialog();
        assert!(state.redo()); // redo delete
        assert_eq!(state.collection().to_lines(), "");
    }

    #[test]
    fn undo_of_two_identical_adds_after_delete_undo_removes_both() {
        // Two identical rows added by separate actions, deleted
        // together, then restored by undoing the delete as fresh
        // row objects. Each Add entry must follow ITS restored
        // row: re-pointing both at the first restored copy (they
        // serialize identically) makes the second Add undo a
        // no-op and leaves a duplicate behind.
        let mut state = AppState::new();
        let _ = state.insert_command("ELSE");
        state.set_clipboard_text("COMMENT : mid\r\n");
        state.paste();
        state.set_selection(&[1]);
        state.set_current_index(Some(1));
        let _ = state.insert_command("ELSE");
        assert_eq!(state.collection().to_lines(), "ELSE\nCOMMENT : mid\nELSE\n");
        state.set_selection(&[0, 2]);
        state.delete_selected(false);
        assert_eq!(state.collection().to_lines(), "COMMENT : mid\n");
        // Undo the delete: both ELSE rows return at their
        // original indices, either side of the comment.
        assert!(state.undo());
        assert_eq!(state.collection().to_lines(), "ELSE\nCOMMENT : mid\nELSE\n");
        // Undo the second ELSE insert, the paste, and the first
        // ELSE insert — every row must go.
        assert!(state.undo());
        assert!(state.undo());
        assert!(state.undo());
        assert_eq!(state.collection().to_lines(), "");
        // Redo everything: the delete removes both ELSE rows
        // again, leaving only the pasted comment.
        assert!(state.redo());
        assert!(state.redo());
        assert!(state.redo());
        assert_eq!(state.collection().to_lines(), "ELSE\nCOMMENT : mid\nELSE\n");
        assert!(state.redo());
        assert_eq!(state.collection().to_lines(), "COMMENT : mid\n");
    }

    #[test]
    fn redo_of_unrelated_identical_add_does_not_hijack_earlier_entries() {
        // Insert ELSE, delete it, then paste an identical ELSE.
        // Redoing the paste re-inserts a fresh ELSE — the earlier
        // insert/delete entries (whose ELSE is long gone) must
        // NOT be re-pointed at this unrelated copy just because
        // the serialization matches, or undoing the first insert
        // later no-ops and leaves a row behind.
        let mut state = AppState::new();
        let _ = state.insert_command("ELSE");
        state.set_selection(&[0]);
        state.delete_selected(false);
        state.set_clipboard_text("ELSE\r\n");
        state.paste();
        assert_eq!(state.collection().to_lines(), "ELSE\n");
        assert!(state.undo()); // undo paste
        assert!(state.redo()); // redo paste: fresh ELSE row
        state.set_selection(&[0]);
        state.delete_selected(false);
        assert!(state.undo()); // undo that delete: ELSE returns
        assert_eq!(state.collection().to_lines(), "ELSE\n");
        assert!(state.undo()); // undo paste
        assert_eq!(state.collection().to_lines(), "");
        assert!(state.undo()); // undo first delete: ELSE returns
        assert_eq!(state.collection().to_lines(), "ELSE\n");
        assert!(state.undo()); // undo first insert: it must go
        assert_eq!(state.collection().to_lines(), "");
    }

    #[test]
    fn undo_of_add_after_delete_undo_follows_row_retained_outside_document() {
        // The playback engine retains its loaded command snapshot,
        // so a deleted row's `Arc` can stay alive outside the
        // document. Undoing the delete restores a fresh row
        // object; the earlier paste entry must follow it even
        // though its logged identity never died — otherwise
        // undoing the paste removes only the surviving row and
        // strands the restored one.
        let mut state = AppState::new();
        state.set_clipboard_text("DELAY : 1\r\nCOMMENT : b\r\n");
        state.paste();
        // Retain the DELAY row like a playback snapshot would.
        let _retained = state.collection().get(0).cloned().unwrap();
        state.set_selection(&[0]);
        state.delete_selected(false);
        assert!(state.undo()); // undo delete: DELAY returns fresh
        assert_eq!(state.collection().to_lines(), "DELAY : 1\nCOMMENT : b\n");
        assert!(state.undo()); // undo paste: both rows go
        assert_eq!(state.collection().to_lines(), "");
        assert!(state.redo()); // redo paste: exactly the two rows
        assert_eq!(state.collection().to_lines(), "DELAY : 1\nCOMMENT : b\n");
        assert!(state.redo()); // redo delete
        assert_eq!(state.collection().to_lines(), "COMMENT : b\n");
    }

    #[test]
    fn type_ahead_extended_prefix_stays_on_match() {
        // Typing "del" must settle on one DELAY row, not ping-pong
        // between the two on every keystroke; a repeated single
        // char still cycles.
        let mut s = state_with_commands(&["DELAY : 1", "COMMENT : x", "DELAY : 2"]);
        s.set_current_index(Some(0));
        s.set_selection(&[0]);
        assert!(s.type_ahead("d"));
        let landed = s.current_index();
        assert!(landed == Some(0) || landed == Some(2));
        assert!(s.type_ahead("e"));
        assert_eq!(s.current_index(), landed);
        assert!(s.type_ahead("l"));
        assert_eq!(s.current_index(), landed);
        assert_eq!(s.selection(), &[landed.unwrap()]);
    }

    #[test]
    fn type_ahead_space_extends_multiword_name() {
        // Command names contain spaces ("IF FILE EXISTS" vs
        // "IF CLIPBOARD EQUALS"): typing "if c" must narrow to the
        // clipboard row. The plain-Space KeyBinding wins over the
        // list's key-pressed handler in Slint, so `space_key(0)`
        // itself must feed the space into a live type-ahead buffer
        // instead of collapsing the selection mid-search.
        let mut s = state_with_commands(&[
            "IF FILE EXISTS : plain.txt",
            "IF CLIPBOARD EQUALS : x",
            "DELAY : 1",
        ]);
        s.set_current_index(Some(2));
        s.set_selection(&[2]);
        assert!(s.type_ahead("i"));
        assert!(s.type_ahead("f"));
        assert_eq!(s.current_index(), Some(0));
        s.space_key(0);
        assert!(s.type_ahead("c"));
        assert_eq!(s.current_index(), Some(1));
        assert_eq!(s.selection(), &[1]);
    }

    #[test]
    fn type_ahead_space_separator_extends_multiword_name() {
        // Command names spell blanks with a plain Space; a typed
        // space separator (NBSP, ideographic space, ...) is the
        // user spelling that blank and must extend the search as
        // a Space — dropping it left "ifc", which matches nothing
        // until the timeout. A separator with no live search
        // falls through like a leading Space, leaving the next
        // Space as the selection key.
        for sep in [
            "\u{00a0}", "\u{1680}", "\u{2003}", "\u{202f}", "\u{205f}", "\u{3000}",
        ] {
            let mut s = state_with_commands(&[
                "IF FILE EXISTS : plain.txt",
                "IF CLIPBOARD EQUALS : x",
                "DELAY : 1",
            ]);
            s.set_current_index(Some(2));
            s.set_selection(&[2]);
            assert!(s.type_ahead("if"), "{sep:?}");
            assert!(s.type_ahead(sep), "{sep:?} must extend mid-search");
            assert_eq!(s.type_buf, "if ", "{sep:?}");
            assert!(s.type_ahead("c"));
            assert_eq!(s.current_index(), Some(1), "{sep:?}");
        }
        // Inside one multi-char event too.
        let mut s = state_with_commands(&["IF FILE EXISTS : a", "IF CLIPBOARD EQUALS : x"]);
        s.set_current_index(Some(0));
        s.set_selection(&[0]);
        assert!(s.type_ahead("if\u{00a0}c"));
        assert_eq!(s.current_index(), Some(1));
        // No live search: falls through, no buffer left behind.
        let mut s = state_with_commands(&["DELAY : 1", "COMMENT : x"]);
        s.set_current_index(Some(1));
        s.set_selection(&[0, 1]);
        assert!(!s.type_ahead("\u{00a0}"));
        assert!(s.type_buf.is_empty());
        s.space_key(0);
        assert_eq!(s.selection(), &[1]);
    }

    #[test]
    fn type_ahead_buffer_resets_on_user_intervention() {
        // The incremental-search buffer must not survive an
        // intervening user action: typing "de", clicking another
        // row, then typing "c" searches "c" from the clicked row,
        // not "dec" (which matches nothing and leaves the click
        // selection standing). Same for arrow navigation, the
        // Space selection toggle, delete, a modal dialog, and the
        // menu selection ops. Only the 1s timeout used to clear
        // the buffer, so every scenario below kept searching the
        // stale prefix.
        fn fixture() -> AppState {
            // 0 DELAY, 1 COMMENT, 2 PASTE, 3 DELAY
            let mut s = state_with_commands(&["DELAY : 1", "COMMENT : x", "PASTE", "DELAY : 2"]);
            assert!(s.type_ahead("d"));
            assert!(s.type_ahead("e"));
            assert_eq!(s.current_index(), Some(0));
            s
        }

        // Mouse click on another row.
        let mut s = fixture();
        s.on_selection_changed(2, false, false);
        assert!(s.type_ahead("c"));
        assert_eq!(s.current_index(), Some(1), "click must reset the buffer");

        // Right-click focus move on an already-selected row.
        let mut s = fixture();
        s.on_focus_changed(2);
        assert!(s.type_ahead("c"));
        assert_eq!(s.current_index(), Some(1), "focus move must reset");

        // Marquee drag start (empty-area mouse-down).
        let mut s = fixture();
        s.on_marquee_started();
        assert!(s.type_ahead("c"));
        assert_eq!(s.current_index(), Some(1), "marquee must reset");

        // Arrow navigation.
        let mut s = fixture();
        s.navigate_key(1, 0, 10.0, 0);
        assert_eq!(s.current_index(), Some(1));
        assert!(s.type_ahead("p"));
        assert_eq!(s.current_index(), Some(2), "arrow must reset the buffer");

        // Ctrl+Space selection toggle (plain Space mid-search is a
        // search character — pinned by the test above).
        let mut s = fixture();
        s.space_key(1);
        assert!(s.type_ahead("c"));
        assert_eq!(s.current_index(), Some(1), "Space toggle must reset");

        // Delete: rows become COMMENT, PASTE, DELAY; "p" is fresh.
        let mut s = fixture();
        s.delete_selected(false);
        assert!(s.type_ahead("p"));
        assert_eq!(s.current_index(), Some(1), "delete must reset the buffer");

        // Modal dialog open/close.
        let mut s = fixture();
        s.modal_dialog_opened();
        s.modal_dialog_closed();
        assert!(s.type_ahead("c"));
        assert_eq!(s.current_index(), Some(1), "dialog must reset the buffer");

        // Edit-dialog cancel (pending insert removed again).
        let mut s = fixture();
        let _ = s.insert_command("CommentCommand");
        let _ = s.cancel_dialog();
        assert!(s.type_ahead("c"));
        assert_eq!(s.current_index(), Some(1), "dialog close must reset");

        // Menu selection op.
        let mut s = fixture();
        s.select_all();
        assert!(s.type_ahead("c"));
        assert_eq!(s.current_index(), Some(1), "select-all must reset");
    }

    #[test]
    fn type_ahead_backspace_leaves_buffer_untouched() {
        // Backspace is not a search character and does not edit
        // the buffer either (native incremental search only
        // accumulates printable chars until the timeout or an
        // intervening action): it falls through unconsumed and
        // the next char keeps extending the same prefix.
        let mut s = state_with_commands(&["DELAY : 1", "COMMENT : x"]);
        assert!(s.type_ahead("d"));
        assert!(s.type_ahead("e"));
        assert!(!s.type_ahead("\u{8}"));
        assert_eq!(s.type_buf, "de");
        assert!(s.type_ahead("l"));
        assert_eq!(s.current_index(), Some(0));
    }

    #[test]
    fn type_ahead_drops_invisible_set_instead_of_poisoning_prefix() {
        // Command names are plain ASCII, so no typed invisible
        // char (soft hyphen, bidi mark, tag char, Hangul filler,
        // braille blank, variation selector, ...) can ever match:
        // it must drop out of the event rather than enter the
        // prefix and kill the search until the 1s timeout, and an
        // invisible-only key must fall through unconsumed without
        // touching the buffer or its timer. Script-context
        // spellings (a variation selector after its base, ZWNJ/ZWJ
        // between letters, a well-formed flag tag sequence) drop
        // as well — unlike menu/launcher labels, command names
        // never carry them. Private-use named-key text drops the
        // same way. (Space separators are NOT here: they fold to
        // the blank in multi-word names — pinned separately.)
        let mut s = state_with_commands(&["DELAY : 1", "COMMENT : x"]);
        assert!(s.type_ahead("d"));
        assert!(s.type_ahead("e"));
        for invisible in [
            "\u{00ad}",
            "\u{034f}",
            "\u{061c}",
            "\u{17b4}",
            "\u{180e}",
            "\u{200b}",
            "\u{200e}",
            "\u{2060}",
            "\u{2800}",
            "\u{3164}",
            "\u{fe0f}",
            "\u{feff}",
            "\u{e0041}",
            "\u{e000}",
            "\u{f0000}",
        ] {
            assert!(!s.type_ahead(invisible), "{invisible:?} must fall through");
            assert_eq!(s.type_buf, "de", "{invisible:?} must not poison");
            assert_eq!(s.current_index(), Some(0));
        }
        // The live prefix still extends normally afterwards.
        assert!(s.type_ahead("l"));
        assert_eq!(s.type_buf, "del");
        assert_eq!(s.current_index(), Some(0));

        // An invisible-only key neither revives an expired buffer
        // nor moves its timer.
        s.type_at = std::time::Instant::now() - std::time::Duration::from_secs(2);
        let expired_at = s.type_at;
        assert!(!s.type_ahead("\u{00ad}"));
        assert_eq!(s.type_at, expired_at);
        assert!(!s.type_ahead_active());

        // With no live search, an invisible-only key leaves no
        // buffer behind, so the next Space is the selection key
        // (collapse), not a search character.
        let mut s = state_with_commands(&["DELAY : 1", "COMMENT : x"]);
        s.set_current_index(Some(1));
        s.set_selection(&[0, 1]);
        assert!(!s.type_ahead("\u{200b}"));
        s.space_key(0);
        assert_eq!(s.selection(), &[1]);

        // Invisible chars mixed into a typed event drop out; the
        // visible chars still search, including script-context
        // spellings between/after them.
        let mut s = state_with_commands(&["DELAY : 1", "COMMENT : x"]);
        assert!(s.type_ahead("d\u{00ad}e\u{200d}"));
        assert_eq!(s.type_buf, "de");
        assert_eq!(s.current_index(), Some(0));
        let mut s = state_with_commands(&["DELAY : 1", "COMMENT : x"]);
        assert!(s.type_ahead("d\u{200c}e"));
        assert_eq!(s.type_buf, "de");
        assert!(!s.type_ahead("\u{1f3f4}\u{e0067}\u{e0062}\u{e0065}\u{e006e}\u{e0067}\u{e007f}"));
        assert_eq!(s.type_buf, "de");
    }

    #[test]
    fn type_ahead_buffer_resets_on_content_and_transport_actions() {
        // Second half of the intervention audit: move/reorder,
        // undo/redo, paste, Find, playback/record finish, insert
        // and new/open all move the selection or change the rows
        // under a live search prefix, so the next typed char must
        // start fresh there instead of extending the stale prefix
        // ("de" + action + "c" searches "c", not "dec"). Actions
        // that touch neither selection nor rows (copy, no-op
        // paste/Find, empty undo) keep the buffer — the anchor is
        // unchanged, so extending the prefix is still correct.
        fn fixture() -> AppState {
            // 0 DELAY, 1 COMMENT, 2 PASTE, 3 DELAY
            let mut s = state_with_commands(&["DELAY : 1", "COMMENT : x", "PASTE", "DELAY : 2"]);
            assert!(s.type_ahead("d"));
            assert!(s.type_ahead("e"));
            assert_eq!(s.current_index(), Some(0));
            s
        }

        // Move selected down: COMMENT, DELAY, PASTE, DELAY.
        let mut s = fixture();
        let _ = s.move_selected(1);
        assert!(s.type_ahead("c"));
        assert_eq!(s.selection(), &[0], "move must reset the buffer");

        // Drag-reorder row 0 after row 2: COMMENT, PASTE, DELAY, DELAY.
        let mut s = fixture();
        s.reorder_drag(2, true);
        assert!(s.type_ahead("c"));
        assert_eq!(s.selection(), &[0], "reorder must reset the buffer");

        // Undo of an insert removes the row again.
        let mut s = fixture();
        let _ = s.insert_command("BREAKPOINT");
        assert!(s.type_ahead("d"));
        assert!(s.type_ahead("e"));
        assert!(s.undo());
        assert!(s.type_buf.is_empty(), "undo must reset the buffer");
        assert!(s.type_ahead("c"));
        assert_eq!(s.selection(), &[1], "undo must reset the buffer");

        // Redo re-adds and reselects the inserted row.
        let mut s = fixture();
        let _ = s.insert_command("BREAKPOINT");
        assert!(s.undo());
        assert!(s.type_ahead("d"));
        assert!(s.type_ahead("e"));
        assert!(s.redo());
        assert!(s.type_ahead("c"));
        assert_eq!(s.selection(), &[2], "redo must reset the buffer");

        // Paste inserts after the selection and selects the paste:
        // DELAY, PASTE, COMMENT, PASTE, DELAY.
        let mut s = fixture();
        s.set_clipboard_text("PASTE\n");
        let _ = s.paste();
        assert!(s.type_ahead("c"));
        assert_eq!(s.selection(), &[2], "paste must reset the buffer");

        // Find hit moves the selection to the match.
        let mut s = fixture();
        assert_eq!(s.find("PASTE"), Some(2));
        assert!(s.type_ahead("c"));
        // Fresh "c" from the focused row 0 lands on COMMENT (1);
        // a stale "dec" would leave the Find selection [2] standing.
        assert_eq!(s.selection(), &[1], "Find hit must reset the buffer");

        // Playback finish restores the selection to the last-played
        // row (start 0, last played 3 -> row 2).
        let mut s = fixture();
        let _ = s.playback_finished(3, 0, false);
        assert_eq!(s.current_index(), Some(2));
        assert!(s.type_ahead("c"));
        assert_eq!(s.selection(), &[1], "playback finish must reset");

        // Immediate (non-editable) insert has no dialog to reset:
        // DELAY, BREAKPOINT, COMMENT, PASTE, DELAY.
        let mut s = fixture();
        let _ = s.insert_command("BREAKPOINT");
        assert!(s.type_ahead("c"));
        assert_eq!(s.selection(), &[2], "insert must reset the buffer");

        // Activating a non-editable row collapses the selection
        // onto it without a dialog.
        let mut s = state_with_commands(&["DELAY : 1", "COMMENT : x", "ENDIF"]);
        assert!(s.type_ahead("d"));
        assert!(s.type_ahead("e"));
        let _ = s.edit_command(2);
        assert!(s.type_ahead("c"));
        assert_eq!(s.selection(), &[1], "edit-activate must reset");

        // New/open rebuild the list wholesale.
        let mut s = fixture();
        s.new_macro();
        assert!(s.type_buf.is_empty(), "new must reset the buffer");

        // Record finish merges rows into the list.
        let mut s = fixture();
        let _ = s.finish_recording(Vec::new());
        assert!(s.type_buf.is_empty(), "record finish must reset");

        // --- Deliberately kept: anchor and rows unchanged. ---

        // Copy touches neither selection nor rows.
        let mut s = fixture();
        assert!(s.copy());
        assert!(s.type_ahead("l"));
        assert_eq!(s.type_buf, "del", "copy must keep the buffer");
        assert_eq!(s.current_index(), Some(0));

        // Paste of non-macro text inserts nothing.
        let mut s = fixture();
        s.set_clipboard_text("hello\nworld\n");
        let _ = s.paste();
        assert!(s.type_ahead("l"));
        assert_eq!(s.type_buf, "del", "no-op paste must keep the buffer");

        // Find with no match leaves the selection standing.
        let mut s = fixture();
        assert_eq!(s.find("qqqq"), None);
        assert!(s.type_ahead("l"));
        assert_eq!(s.type_buf, "del", "no-match Find must keep buffer");

        // Undo with an empty stack changes nothing.
        let mut s = fixture();
        assert!(!s.undo());
        assert!(s.type_ahead("l"));
        assert_eq!(s.type_buf, "del", "empty undo must keep the buffer");
    }

    #[test]
    fn type_ahead_buffer_resets_on_remaining_mutators() {
        // Third pass over the intervention audit: the mutators the
        // first two passes missed — import (insert-branch load),
        // bulk delay/coordinate apply, standalone command replace,
        // marquee drag move/release/cancel, and the programmatic
        // selection/focus/collection handles. Each moves the
        // selection/focus or changes the rows under a live prefix,
        // so "de" + action + "c" must search "c", not "dec" (which
        // matches nothing and leaves the post-action state standing).
        // A no-op variant (empty import) keeps the buffer.
        fn fixture() -> AppState {
            // 0 DELAY, 1 COMMENT, 2 PASTE, 3 DELAY
            let mut s = state_with_commands(&["DELAY : 1", "COMMENT : x", "PASTE", "DELAY : 2"]);
            assert!(s.type_ahead("d"));
            assert!(s.type_ahead("e"));
            assert_eq!(s.current_index(), Some(0));
            s
        }

        // Import inserts after the selection:
        // DELAY, PASTE(imported), COMMENT, PASTE, DELAY.
        let dir = std::env::temp_dir().join(format!("orr-ef-ta3-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let inc = dir.join("inc.mcr");
        fs::write(&inc, "PASTE\n").unwrap();
        let mut s = fixture();
        assert!(matches!(
            s.import_file(&inc),
            FileOutcome::Loaded { count: 1 }
        ));
        assert!(s.type_ahead("c"));
        assert_eq!(s.selection(), &[2], "import must reset the buffer");

        // Empty import inserts nothing — buffer kept.
        let empty = dir.join("empty.mcr");
        fs::write(&empty, "").unwrap();
        let mut s = fixture();
        assert!(matches!(
            s.import_file(&empty),
            FileOutcome::Loaded { count: 0 }
        ));
        assert!(s.type_ahead("l"));
        assert_eq!(s.type_buf, "del", "empty import must keep the buffer");
        let _ = fs::remove_dir_all(&dir);

        // Bulk delay apply rewrites the selected row.
        let mut s = fixture();
        s.bulk_set_delays(DelayResetMode::All, 50);
        assert!(s.type_ahead("c"));
        assert_eq!(s.selection(), &[1], "bulk delays must reset");

        // Bulk coordinate apply likewise.
        let mut s = fixture();
        s.bulk_shift_coords(true, 5);
        assert!(s.type_ahead("c"));
        assert_eq!(s.selection(), &[1], "bulk coords must reset");

        // Standalone replace swaps the anchored row's content.
        let mut s = fixture();
        let replacement = mcr::parse_multiline("COMMENT : y").unwrap().remove(0);
        s.replace_command(0, replacement);
        assert!(s.type_ahead("c"));
        assert_eq!(s.selection(), &[1], "replace must reset the buffer");

        // Marquee drag move: prefix typed mid-drag, then the
        // rectangle lands on row 2.
        let mut s = fixture();
        s.on_marquee_started();
        assert!(s.type_ahead("d"));
        assert!(s.type_ahead("e"));
        s.on_marquee_changed(2, 2, false);
        assert!(s.type_ahead("c"));
        assert_eq!(s.selection(), &[1], "marquee move must reset");

        // Marquee release after typing mid-drag.
        let mut s = fixture();
        s.on_marquee_started();
        s.on_marquee_changed(2, 2, false);
        assert!(s.type_ahead("d"));
        assert!(s.type_ahead("e"));
        assert_eq!(s.current_index(), Some(3));
        s.on_marquee_finished();
        assert!(s.type_ahead("c"));
        assert_eq!(s.selection(), &[1], "marquee release must reset");

        // Marquee cancel restores the pre-drag selection.
        let mut s = fixture();
        s.on_marquee_started();
        s.on_marquee_changed(2, 2, false);
        assert!(s.type_ahead("d"));
        assert!(s.type_ahead("e"));
        assert_eq!(s.current_index(), Some(3));
        s.on_marquee_cancelled();
        assert_eq!(s.selection(), &[0]);
        assert!(s.type_ahead("c"));
        assert_eq!(s.selection(), &[1], "marquee cancel must reset");

        // Programmatic selection / focus moves.
        let mut s = fixture();
        s.set_selection(&[2]);
        assert!(s.type_ahead("c"));
        assert_eq!(s.selection(), &[1], "set_selection must reset");

        let mut s = fixture();
        s.set_current_index(Some(2));
        assert!(s.type_ahead("c"));
        assert_eq!(s.current_index(), Some(1), "set_current_index must reset");

        // Taking the mutable collection handle.
        let mut s = fixture();
        let extra = mcr::parse_multiline("COMMENT : z").unwrap().remove(0);
        s.collection_mut().add(extra);
        assert!(s.type_ahead("c"));
        assert_eq!(s.selection(), &[1], "collection_mut must reset");
    }

    #[test]
    fn undo_redo_tail_truncation() {
        let mut state = AppState::new();
        let _ = state.insert_command("ENDIF"); // non-editable: logged
        let _ = state.insert_command("ELSE");
        assert!(state.undo()); // undo ELSE
                               // New action truncates the redo tail.
        let _ = state.insert_command("CommentCommand");
        state.confirm_dialog();
        assert!(!state.undo_engine().redo_enabled());
        assert!(state.undo());
        assert!(state.undo());
        assert!(!state.undo());
    }

    #[test]
    fn undo_history_entry_cap_evicts_oldest() {
        // Logging past MAX_UNDO_ENTRIES evicts oldest-first; the
        // survivors undo/redo in the usual order and the evicted
        // prefix is simply no longer reachable.
        let mut engine = UndoEngine::default();
        let total = MAX_UNDO_ENTRIES + 50;
        for i in 0..total {
            engine.log(UndoActionKind::AddCommands, i, format!("CMD {i}\n"), &[]);
        }
        assert_eq!(engine.actions.len(), MAX_UNDO_ENTRIES);
        assert_eq!(engine.actions[0].index, 50, "oldest 50 evicted");
        assert!(engine.undo_enabled());
        assert!(!engine.redo_enabled());
        // Undo walks exactly the surviving entries, newest first.
        for expected in (50..total).rev() {
            let (_, action) = engine.undo().expect("surviving entry undoable");
            assert_eq!(action.index, expected);
        }
        assert!(engine.undo().is_none());
        assert!(!engine.undo_enabled());
        // Redo replays them oldest-surviving first.
        for expected in 50..total {
            let (_, action) = engine.redo().expect("surviving entry redoable");
            assert_eq!(action.index, expected);
        }
        assert!(engine.redo().is_none());
    }

    #[test]
    fn undo_history_byte_cap_evicts_oldest() {
        // A few bulk/image-sized payloads must trip the byte budget
        // long before the entry cap: oldest entries evict until the
        // estimated retained payload fits again.
        let mut engine = UndoEngine::default();
        let chunk = MAX_UNDO_PAYLOAD_BYTES / 4 + 1;
        for i in 0..6 {
            engine.log(UndoActionKind::DeleteCommands, i, "x".repeat(chunk), &[]);
        }
        assert!(
            engine.payload_bytes <= MAX_UNDO_PAYLOAD_BYTES,
            "retained {} bytes over budget",
            engine.payload_bytes
        );
        assert_eq!(engine.actions.len(), 3, "only the newest entries fit");
        assert_eq!(engine.actions[0].index, 3, "oldest evicted first");
        // Undo/redo within the surviving history still work.
        let (_, action) = engine.undo().unwrap();
        assert_eq!(action.index, 5);
        let (_, action) = engine.redo().unwrap();
        assert_eq!(action.index, 5);
    }

    #[test]
    fn undo_history_byte_cap_counts_snapshot_and_field_copies() {
        // A delete entry retains three payload-sized copies of a
        // text/image row: the serialized payload, the exact row
        // object in `row_snapshot`, and its edit-dialog field
        // snapshot. Counting only the payload string let two
        // quarter-budget deletes retain roughly one and a half
        // budgets while the estimate read half a budget, so the
        // byte cap did not bound retained memory as documented.
        let mut engine = UndoEngine::default();
        let chunk = MAX_UNDO_PAYLOAD_BYTES / 4 + 1;
        for i in 0..2 {
            let row = mcr::parse_multiline(&format!("COMMENT : {}", "x".repeat(chunk)))
                .unwrap()
                .remove(0);
            let payload = row.lock().unwrap().to_line();
            engine.log_delete(vec![i], payload, &[row]);
        }
        assert!(
            engine.payload_bytes <= MAX_UNDO_PAYLOAD_BYTES,
            "retained {} bytes over budget",
            engine.payload_bytes
        );
        assert_eq!(engine.actions.len(), 1, "oldest entry evicted");
        assert_eq!(engine.actions[0].index, 1, "newest entry kept");
    }

    #[test]
    fn undo_history_keeps_single_oversized_entry() {
        // One entry bigger than the whole budget (delete-all of a
        // huge macro) stays undoable rather than being evicted by
        // its own logging; the next log evicts it as usual.
        let mut engine = UndoEngine::default();
        engine.log(
            UndoActionKind::DeleteCommands,
            0,
            "x".repeat(MAX_UNDO_PAYLOAD_BYTES + 1),
            &[],
        );
        assert_eq!(engine.actions.len(), 1);
        assert!(engine.undo_enabled());
        engine.log(UndoActionKind::AddCommands, 1, "ENDIF\n".to_string(), &[]);
        assert_eq!(engine.actions.len(), 1, "oversized entry evicted next log");
        assert_eq!(engine.actions[0].index, 1);
        let (_, action) = engine.undo().unwrap();
        assert_eq!(action.index, 1);
        assert!(engine.undo().is_none());
    }

    #[test]
    fn undo_new_edit_clears_redo_within_cap() {
        let mut engine = UndoEngine::default();
        engine.log(UndoActionKind::AddCommands, 0, "A\n".to_string(), &[]);
        engine.log(UndoActionKind::AddCommands, 1, "B\n".to_string(), &[]);
        assert_eq!(engine.undo().unwrap().1.index, 1);
        assert!(engine.redo_enabled());
        // A fresh edit after undo truncates the redo tail.
        engine.log(UndoActionKind::AddCommands, 2, "C\n".to_string(), &[]);
        assert!(!engine.redo_enabled());
        assert!(engine.redo().is_none());
        assert_eq!(engine.undo().unwrap().1.index, 2);
        assert_eq!(engine.undo().unwrap().1.index, 0);
        assert!(engine.undo().is_none());
    }

    #[test]
    fn undo_cap_end_to_end_through_app_state() {
        // Inserting past the entry cap through the real flow: the
        // oldest inserts stop being undoable, the newest
        // MAX_UNDO_ENTRIES undo/redo exactly.
        let mut state = AppState::new();
        let total = MAX_UNDO_ENTRIES + 5;
        for _ in 0..total {
            let _ = state.insert_command("ENDIF");
        }
        assert_eq!(state.collection().len(), total);
        for _ in 0..MAX_UNDO_ENTRIES {
            assert!(state.undo());
        }
        assert!(!state.undo(), "evicted inserts are not undoable");
        assert_eq!(state.collection().len(), 5);
        for _ in 0..MAX_UNDO_ENTRIES {
            assert!(state.redo());
        }
        assert!(!state.redo());
        assert_eq!(state.collection().len(), total);
    }

    /// A non-UTF-8 macro path from argv (legal on Unix) opens and
    /// saves byte-for-byte: the lossy argv used to open the
    /// U+FFFD-mangled namesake instead, and a lossy `file_path`
    /// would save back over that namesake. Recent records the
    /// verbatim path too.
    #[cfg(unix)]
    #[test]
    fn non_utf8_path_opens_and_saves_verbatim() {
        use std::os::unix::ffi::OsStringExt;
        let dir = std::env::temp_dir().join(format!("orr-ef-nonutf8-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let name = std::ffi::OsString::from_vec(b"bad-\xff-name.mcr".to_vec());
        let path = dir.join(&name);
        let mangled = dir.join("bad-\u{fffd}-name.mcr");
        fs::write(&path, "DELAY : 5\n").unwrap();
        fs::write(&mangled, "DELAY : 9\n").unwrap();
        let mut state = AppState::new();
        assert!(matches!(
            state.open_file_startup(&path),
            FileOutcome::Loaded { count: 1 }
        ));
        assert_eq!(state.file_path(), Some(path.as_path()));
        assert_eq!(
            state.recent_files(),
            [path.clone()],
            "recent must record the verbatim non-UTF-8 path"
        );
        // Edit + save: bytes land in the verbatim file only.
        state.set_clipboard_text("DELAY : 7\n");
        let _ = state.paste();
        assert!(matches!(state.save(), MenuOutcome::Handled));
        assert!(fs::read_to_string(&path).unwrap().contains("DELAY : 7"));
        assert_eq!(fs::read_to_string(&mangled).unwrap(), "DELAY : 9\n");
        let _ = fs::remove_dir_all(&dir);
    }

    /// Opening a non-UTF-8 macro records it in Recent like any
    /// other macro — silently skipping it left the file the user
    /// just opened missing from the Recent menu and the Welcome
    /// list, with no indication why.
    #[cfg(unix)]
    #[test]
    fn non_utf8_path_is_recorded_in_recent() {
        use std::os::unix::ffi::OsStringExt;
        let dir = std::env::temp_dir().join(format!("orr-ef-nonutf8-recent-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let name = std::ffi::OsString::from_vec(b"bad-\xff-name.mcr".to_vec());
        let path = dir.join(&name);
        fs::write(&path, "DELAY : 5\n").unwrap();
        let mut state = AppState::new();
        assert!(matches!(
            state.open_file(&path),
            FileOutcome::Loaded { count: 1 }
        ));
        assert_eq!(
            state.recent_files(),
            [path.clone()],
            "non-UTF-8 macro was not recorded verbatim in Recent"
        );
        // Picking it from Recent reopens the same verbatim file.
        let mut reopened = AppState::new();
        reopened.recent_files = state.recent_files().to_vec();
        assert!(matches!(
            reopened.menu_action("file.open-recent-index:0"),
            MenuOutcome::Handled
        ));
        assert_eq!(reopened.file_path(), Some(path.as_path()));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn undo_redo_dirty_tracks_saved_content() {
        let dir = std::env::temp_dir().join(format!("orr-ef-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.mcr");
        fs::write(&path, "DELAY : 5\n").unwrap();
        let mut state = AppState::new();
        assert!(matches!(
            state.open_file(&path),
            FileOutcome::Loaded { .. }
        ));
        assert!(!state.dirty());

        // Delete -> undo restores exactly the saved content -> clean
        // again (no spurious "Changes are not saved!" prompt).
        state.set_selection(&[0]);
        state.delete_selected(false);
        assert!(state.dirty());
        state.undo();
        assert!(!state.dirty());

        // Redo deletes again -> content differs from disk -> dirty.
        state.redo();
        assert!(state.dirty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn undo_past_a_save_marks_dirty_and_redo_back_is_clean() {
        // Regression: insert -> save -> undo removed the saved row
        // while `dirty` stayed false (C# DeleteAt asymmetry), so
        // closing discarded the change with no prompt. Same for
        // delete -> save -> undo restoring a row the file lacks.
        let dir = std::env::temp_dir().join(format!("orr-ef-undo-save-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.mcr");
        let path_str = path.to_str().unwrap().to_string();
        fs::write(&path, "DELAY : 5\n").unwrap();
        let mut state = AppState::new();
        assert!(matches!(
            state.open_file(Path::new(&path_str)),
            FileOutcome::Loaded { .. }
        ));

        // Paste a row, save it, then undo past the save.
        state.set_clipboard_text("DELAY : 9\n");
        let _ = state.paste();
        assert!(state.dirty());
        state.save_file(Path::new(&path_str)).unwrap();
        assert!(!state.dirty());
        assert!(state.undo());
        assert!(state.dirty(), "undo past save must prompt on close");
        assert!(state.redo());
        assert!(!state.dirty(), "redo back to saved content is clean");

        // Delete a row, save, then undo restores it -> dirty; redo
        // deletes it again -> back to the saved content, clean.
        state.set_selection(&[0]);
        state.delete_selected(false);
        state.save_file(Path::new(&path_str)).unwrap();
        assert!(!state.dirty());
        assert!(state.undo());
        assert!(state.dirty());
        assert!(state.redo());
        assert!(!state.dirty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn undo_of_add_and_redo_of_delete_after_save_mark_dirty() {
        // Saved-state data loss: insert -> save -> undo removes the
        // saved row from a CLEAN document. `UndoDeleteAt` leaving
        // `_dirty` clear meant closing discarded the undo with no
        // "Changes are not saved!" prompt. Same mirrored hazard:
        // delete -> undo -> save -> redo.
        let dir = std::env::temp_dir().join(format!("orr-ef-ud-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.mcr");
        let path_str = path.to_str().unwrap().to_string();

        let mut state = AppState::new();
        let _ = state.insert_command("ELSE"); // non-editable: logged
        state.save_file(Path::new(&path_str)).unwrap();
        assert!(!state.dirty());
        assert!(state.undo()); // removes the saved ELSE
        assert!(state.collection().is_empty());
        assert!(state.dirty(), "undo past the saved state must dirty");

        // Redo re-adds, save again, then delete/undo/save/redo.
        assert!(state.redo());
        state.save_file(Path::new(&path_str)).unwrap();
        assert!(!state.dirty());
        state.set_selection(&[0]);
        state.delete_selected(false);
        assert!(state.undo()); // ELSE restored
        state.save_file(Path::new(&path_str)).unwrap();
        assert!(!state.dirty());
        assert!(state.redo()); // deletes the saved ELSE again
        assert!(state.collection().is_empty());
        assert!(state.dirty(), "redo past the saved state must dirty");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_save_as_to_new_path_never_reads_clean_after_undo() {
        // Save-As re-points the document at the picked path before
        // writing. When that write fails, the saved-content snapshot
        // still describes the OLD file — undoing back to the old
        // content must not clear `dirty`, or closing skips the save
        // prompt while the new file was never written.
        let dir = std::env::temp_dir().join(format!("orr-ef-saveas-fail-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.mcr");
        fs::write(&path, "DELAY : 5\n").unwrap();
        // Parent directory does not exist: the write cannot land.
        let bad = dir.join("missing").join("b.mcr");

        let mut state = AppState::new();
        assert!(matches!(state.open_file(&path), FileOutcome::Loaded { .. }));
        assert!(!state.dirty());

        // Even a clean document is unsaved w.r.t. the new path once
        // Save-As to it has failed.
        assert!(state.save_as_file(&bad).is_err());
        assert!(state.dirty(), "failed save-as must not read clean");

        // Delete + undo returns to the old file's exact content;
        // that is still not what the current (new) path holds.
        state.set_selection(&[0]);
        state.delete_selected(false);
        assert!(state.undo());
        assert_eq!(state.collection().to_lines(), "DELAY : 5\n");
        assert!(
            state.dirty(),
            "undo to the old file's content is not saved to the new path"
        );

        // A later successful Save-As re-anchors the snapshot: clean
        // now, dirty after undoing past it, clean again on redo.
        let good = dir.join("c.mcr");
        state.save_as_file(&good).unwrap();
        assert!(!state.dirty());
        state.set_selection(&[0]);
        state.delete_selected(false);
        assert!(state.dirty());
        assert!(state.undo());
        assert!(!state.dirty(), "undo back to the save-as content is clean");
        assert!(state.redo());
        assert!(state.dirty(), "redo away from the save-as content is dirty");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn undo_cap_eviction_keeps_dirty_honest() {
        // Past the entry cap the oldest edits stop being undoable,
        // so undoing every surviving entry cannot reach the saved
        // content — `dirty` must stay set (no silent clean), and
        // redoing back to the saved content clears it again.
        let dir = std::env::temp_dir().join(format!("orr-ef-cap-dirty-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.mcr");

        let mut state = AppState::new();
        let total = MAX_UNDO_ENTRIES + 5;
        for _ in 0..total {
            let _ = state.insert_command("ENDIF");
        }
        state.save_file(&path).unwrap();
        assert!(!state.dirty());
        for _ in 0..MAX_UNDO_ENTRIES {
            assert!(state.undo());
        }
        assert!(!state.undo(), "evicted inserts are not undoable");
        assert_eq!(state.collection().len(), 5);
        assert!(
            state.dirty(),
            "undo stopped short of the saved content: still dirty"
        );
        for _ in 0..MAX_UNDO_ENTRIES {
            assert!(state.redo());
        }
        assert_eq!(state.collection().len(), total);
        assert!(!state.dirty(), "redo back to the saved content is clean");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn dirty_tracks_saved_content_across_mutators() {
        // Non-undo mutators recompute `dirty` against the saved
        // snapshot: bulk edits (which never marked dirty at all, so
        // closing silently discarded them) now prompt, and restoring
        // the exact saved content by any path reads clean again
        // instead of prompting over an unchanged document.
        let mut state = state_with_commands(&[
            "DELAY : 100",
            "DELAY : 5",
            "Mouse : 10 : 20 : Click : 0 : 0 : 0",
        ]);
        mark_saved(&mut state);

        // Bulk-set to the saved values: no change, stays clean.
        state.set_selection(&[0]);
        state.bulk_set_delays(DelayResetMode::All, 100);
        assert!(!state.dirty(), "bulk-set to saved value is no change");
        // Bulk change prompts; bulk back to the saved value is clean.
        state.set_selection(&[0, 1]);
        state.bulk_set_delays(DelayResetMode::All, 50);
        assert!(state.dirty(), "bulk delay change must prompt on close");
        state.set_selection(&[0]);
        state.bulk_set_delays(DelayResetMode::All, 100);
        state.set_selection(&[1]);
        state.bulk_set_delays(DelayResetMode::All, 5);
        assert!(!state.dirty(), "bulk-edited back to saved content");
        // Coordinate shift prompts; shifting back is clean.
        state.set_selection(&[2]);
        state.bulk_shift_coords(true, 7);
        assert!(state.dirty(), "bulk coordinate shift must prompt");
        state.bulk_shift_coords(true, -7);
        assert!(!state.dirty(), "shifted back to saved content");

        // Paste prompts; deleting the pasted row restores clean.
        state.set_selection(&[2]);
        state.set_clipboard_text("DELAY : 9\n");
        let _ = state.paste();
        assert!(state.dirty());
        state.delete_selected(false); // pasted row is the selection
        assert!(!state.dirty(), "paste then delete restores saved content");

        // Move prompts; moving back is clean.
        state.set_selection(&[0]);
        let _ = state.move_selected(1);
        assert!(state.dirty());
        let _ = state.move_selected(-1);
        assert!(!state.dirty(), "moved back to saved order");

        // Edit OK with no change stays clean; a changed edit prompts
        // and editing back to the saved value is clean again.
        assert!(matches!(
            state.edit_command(0),
            MenuOutcome::ShowEditDialog { .. }
        ));
        let _ = state.confirm_dialog();
        assert!(!state.dirty(), "unchanged edit OK must not prompt");
        assert!(matches!(
            state.edit_command(0),
            MenuOutcome::ShowEditDialog { .. }
        ));
        let edited = mcr::parse_multiline("DELAY : 42").unwrap().pop().unwrap();
        state.replace_command(0, edited);
        let _ = state.confirm_dialog();
        assert!(state.dirty(), "changed edit must prompt");
        assert!(matches!(
            state.edit_command(0),
            MenuOutcome::ShowEditDialog { .. }
        ));
        let restored = mcr::parse_multiline("DELAY : 100").unwrap().pop().unwrap();
        state.replace_command(0, restored);
        let _ = state.confirm_dialog();
        assert!(!state.dirty(), "edited back to saved content");

        // Cut prompts; pasting the row back at the end of a
        // single-row tail restores the saved content.
        state.set_selection(&[2]);
        state.cut();
        assert!(state.dirty(), "cut must prompt");
        state.set_selection(&[1]);
        let _ = state.paste();
        assert!(!state.dirty(), "cut then paste back restores saved content");

        // Empty import is no change; a real import prompts and
        // deleting the imported rows restores clean.
        let dir = std::env::temp_dir().join(format!("orr-ef-dirtymut-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let empty = dir.join("empty.mcr");
        fs::write(&empty, "").unwrap();
        state.set_selection(&[]);
        assert!(matches!(
            state.import_file(&empty),
            FileOutcome::Loaded { count: 0 }
        ));
        assert!(!state.dirty(), "empty import must not prompt");
        let extra = dir.join("extra.mcr");
        fs::write(&extra, "DELAY : 3\n").unwrap();
        assert!(matches!(
            state.import_file(&extra),
            FileOutcome::Loaded { count: 1 }
        ));
        assert!(state.dirty(), "import must prompt");
        state.set_selection(&[0]); // imported at 0 (no selection)
        state.delete_selected(false);
        assert!(!state.dirty(), "import then delete restores saved content");

        // A failed Save-As to a new path invalidates the snapshot:
        // even a no-change bulk edit stays dirty afterwards.
        let bad = dir.join("missing").join("b.mcr");
        assert!(state.save_as_file(&bad).is_err());
        assert!(state.dirty());
        state.set_selection(&[0]);
        state.bulk_set_delays(DelayResetMode::All, 100);
        assert!(
            state.dirty(),
            "no snapshot after failed save-as: never reads clean"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn shift_arrow_after_insert_cancel_extends_from_current() {
        // Insert-Cancel clears the selection anchor but keeps
        // focus/selection on the pre-insert row. Shift+Down must
        // extend from that focused row, not collapse the selection
        // onto the target row alone.
        let mut state = state_with_commands(&["DELAY : 1", "DELAY : 2", "DELAY : 3"]);
        state.on_selection_changed(1, false, false);
        assert_eq!(state.selection(), &[1]);
        let _ = state.insert_command("DelayCommand"); // pending row at 2
        let _ = state.cancel_dialog();
        assert_eq!(state.current_index(), Some(1));
        assert_eq!(state.selection(), &[1]);
        state.navigate_key(1, 2, 3.0, 0); // Shift+Down
        assert_eq!(state.selection(), &[1, 2]);
        assert_eq!(state.current_index(), Some(2));
    }

    #[test]
    fn marquee_escape_after_document_replaced_restores_nothing_stale() {
        // The document can be replaced under a marquee drag
        // (file-watch reload / forwarded open are ungated). Escape
        // must not restore the pre-drag selection indices into the
        // new document — index 2 does not even exist there, and a
        // later Delete/Move would act on an innocent row.
        let dir = std::env::temp_dir().join(format!("orr-ef-mq-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let other = dir.join("other.mcr");
        fs::write(&other, "DELAY : 7\nDELAY : 8\n").unwrap();

        let mut state = state_with_commands(&["DELAY : 1", "DELAY : 2", "DELAY : 3"]);
        state.on_selection_changed(2, false, false);
        state.on_marquee_started();
        state.on_selection_changed(usize::MAX, false, false); // sentinel
        assert!(matches!(
            state.open_file(&other),
            FileOutcome::Loaded { .. }
        ));
        state.on_marquee_cancelled();
        assert!(state.selection().is_empty());
        assert_eq!(state.current_index(), None);
        let _ = fs::remove_dir_all(&dir);
    }

    // ---------- file ops ----------

    #[test]
    fn save_load_roundtrip_and_dirty() {
        let dir = std::env::temp_dir().join(format!("orr-ef-rt-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("macro.mcr");
        let path_str = path.to_str().unwrap().to_string();

        let mut state = AppState::new();
        let _ = state.insert_command("DelayCommand");
        state.confirm_dialog();
        // Untitled + non-empty -> PickSaveFile.
        assert!(matches!(state.save(), MenuOutcome::PickSaveFile));
        assert!(matches!(state.save_as(), MenuOutcome::PickSaveFile));
        // save_file writes + sets path + clears dirty.
        state.save_file(Path::new(&path_str)).unwrap();
        assert!(!state.dirty());
        assert_eq!(state.file_path(), Some(Path::new(&path_str)));
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("DELAY"));
        // `StreamWriter.WriteLine` -> `Environment.NewLine`.
        let expected_nl = if cfg!(windows) { "\r\n" } else { "\n" };
        assert!(text.ends_with(expected_nl));
        if cfg!(windows) {
            assert!(!text.contains("\n\r"));
        }

        // save() on a named file writes directly.
        state.touch();
        assert!(matches!(state.save(), MenuOutcome::Handled));
        assert!(!state.dirty());

        // Open into a fresh state.
        let mut state2 = AppState::new();
        assert!(matches!(
            state2.open_file(Path::new(&path_str)),
            FileOutcome::Loaded { count: 1 }
        ));
        assert_eq!(names(&state2), vec!["DELAY"]);
        assert!(!state2.dirty());
        assert_eq!(state2.file_path(), Some(Path::new(&path_str)));

        // Missing file -> NotFound, state untouched.
        assert!(matches!(
            state2.open_file(Path::new("/nonexistent/dir/x.mcr")),
            FileOutcome::NotFound
        ));
        assert_eq!(state2.collection().len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A hand-edited `.mcr` (BOM, CRLF, blank and unknown lines,
    /// non-canonical spellings the parser accepts) must survive
    /// open -> Save untouched while the document is clean: the
    /// canonical rewrite is only for a genuinely changed
    /// document, where blank/unknown lines drop by design and
    /// `COMMENT` rows are the preserved comment form.
    #[test]
    fn clean_save_preserves_hand_edited_file_bytes() {
        let dir = std::env::temp_dir().join(format!("orr-ef-clean-save-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("macro.mcr");
        let original: &[u8] = b"\xef\xbb\xbf# my note\r\n\r\nCOMMENT : keep\r\n\
                                500 : DELAY\r\nUNKNOWN THING\r\nDELAY : 0005\r\n";
        fs::write(&path, original).unwrap();

        let mut state = AppState::new();
        assert!(matches!(
            state.open_file(&path),
            FileOutcome::Loaded { count: 3 }
        ));
        assert!(!state.dirty());
        assert!(matches!(state.save(), MenuOutcome::Handled));
        assert_eq!(fs::read(&path).unwrap(), original);

        // A dirty flag with unchanged content (e.g. a rejected
        // edit-dialog validation) still must not rewrite.
        state.touch();
        assert!(matches!(state.save(), MenuOutcome::Handled));
        assert!(!state.dirty());
        assert_eq!(fs::read(&path).unwrap(), original);

        // A real edit writes the canonical form.
        state.set_clipboard_text("DELAY : 7\n");
        let _ = state.paste();
        assert!(state.dirty());
        assert!(matches!(state.save(), MenuOutcome::Handled));
        let nl = if cfg!(windows) { "\r\n" } else { "\n" };
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            format!("COMMENT : keep{nl}DELAY : 500{nl}DELAY : 5{nl}DELAY : 7{nl}")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// The clean-save no-op must not skip a write that is still
    /// owed: a deleted current file is recreated, and Save-As to
    /// a different existing file overwrites that file (its bytes
    /// are not the document, however clean the document is).
    #[test]
    fn clean_save_recreates_missing_and_save_as_still_writes() {
        let dir = std::env::temp_dir().join(format!("orr-ef-clean-save2-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.mcr");
        let other = dir.join("b.mcr");
        fs::write(&path, "DELAY : 5\n").unwrap();
        fs::write(&other, "# someone else's notes\nDELAY : 9\n").unwrap();

        let mut state = AppState::new();
        assert!(matches!(state.open_file(&path), FileOutcome::Loaded { .. }));
        fs::remove_file(&path).unwrap();
        assert!(matches!(state.save(), MenuOutcome::Handled));
        assert!(fs::read_to_string(&path).unwrap().contains("DELAY : 5"));

        assert!(!state.dirty());
        state.save_as_file(&other).unwrap();
        let nl = if cfg!(windows) { "\r\n" } else { "\n" };
        assert_eq!(
            fs::read_to_string(&other).unwrap(),
            format!("DELAY : 5{nl}")
        );
        assert!(!state.dirty());
        let _ = fs::remove_dir_all(&dir);
    }

    /// A clean document whose file vanished (or was replaced by a
    /// directory) still owes a write: plain Save and Save-As onto
    /// that same path attempt it, and when the write fails the
    /// document must read dirty — otherwise closing skips the save
    /// prompt and the only copy is lost. Undoing back to the exact
    /// loaded content must not clear it either, because that
    /// content is no longer what the current path holds. A later
    /// successful save re-anchors clean, and neither the failed
    /// nor the successful save-as touches the recent list (only
    /// opening a file records it).
    #[test]
    fn failed_save_of_clean_document_stays_dirty() {
        let dir =
            std::env::temp_dir().join(format!("orr-ef-clean-save-fail-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.mcr");
        fs::write(&path, "DELAY : 5\n").unwrap();

        // Plain Save: file replaced by a directory, write cannot land.
        let mut state = AppState::new();
        assert!(matches!(state.open_file(&path), FileOutcome::Loaded { .. }));
        assert!(!state.dirty());
        let recent_before = state.recent_files().to_vec();
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(
            matches!(state.save(), MenuOutcome::Notify(_)),
            "failed plain save must surface an error"
        );
        assert!(state.dirty(), "failed save of a clean document is unsaved");
        state.set_selection(&[0]);
        state.delete_selected(false);
        assert!(state.undo());
        assert!(
            state.dirty(),
            "undo to the loaded content is not saved while the path holds no file"
        );
        fs::remove_dir(&path).unwrap();
        assert!(matches!(state.save(), MenuOutcome::Handled));
        assert!(!state.dirty());
        assert!(fs::read_to_string(&path).unwrap().contains("DELAY : 5"));
        assert_eq!(state.recent_files(), recent_before.as_slice());

        // Save-As onto the currently open file itself, same failure.
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(state.save_as_file(&path).is_err());
        assert!(
            state.dirty(),
            "failed save-as onto the open file must not read clean"
        );
        assert_eq!(state.file_path(), Some(path.as_path()));
        assert_eq!(state.recent_files(), recent_before.as_slice());
        fs::remove_dir(&path).unwrap();
        state.save_as_file(&path).unwrap();
        assert!(!state.dirty());
        assert_eq!(state.recent_files(), recent_before.as_slice());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_file_inserts_after_selection_or_at_zero() {
        let dir = std::env::temp_dir().join(format!("orr-ef-imp-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let inc = dir.join("inc.mcr");
        fs::write(&inc, "COMMENT : imported\n").unwrap();
        let inc_str = inc.to_str().unwrap().to_string();

        let mut state = state_with_commands(&["DELAY : 1", "DELAY : 2"]);
        state.set_selection(&[0]);
        assert!(matches!(
            state.import_file(Path::new(&inc_str)),
            FileOutcome::Loaded { count: 1 }
        ));
        assert_eq!(names(&state), vec!["DELAY", "COMMENT", "DELAY"]);
        assert!(state.dirty());
        // Undo removes the imported command.
        assert!(state.undo());
        assert_eq!(names(&state), vec!["DELAY", "DELAY"]);

        // No selection -> inserts at index 0 (C# quirk, not the end).
        let mut state2 = state_with_commands(&["DELAY : 1"]);
        state2.select_none();
        let _ = state2.import_file(Path::new(&inc_str));
        assert_eq!(names(&state2), vec!["COMMENT", "DELAY"]);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Save-As overwrite-confirm audit: the picker's snapshot is
    /// taken before the overwrite prompt, so a file that appears
    /// (or is swapped in) while that prompt is open was never the
    /// file the user confirmed replacing. The save must refuse,
    /// leave the current file untouched and keep the document
    /// dirty; an unchanged confirmed target still saves.
    #[test]
    fn save_as_expecting_refuses_target_changed_after_pick() {
        let dir = std::env::temp_dir().join(format!("orr-ef-saveas-snap-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // Absent at the pick, created while the confirm is open.
        let appeared = dir.join("appeared.mcr");
        let snapshot = crate::file_watch::capture_disk_snapshot(&appeared);
        fs::write(&appeared, "COMMENT : created during confirm\n").unwrap();
        let mut state = state_with_commands(&["DELAY : 1"]);
        assert!(state.dirty());
        assert!(state.save_as_file_expecting(&appeared, &snapshot).is_err());
        assert_eq!(
            fs::read_to_string(&appeared).unwrap(),
            "COMMENT : created during confirm\n",
            "file created after the pick must not be clobbered unasked"
        );
        assert!(state.dirty(), "refused save-as must keep the document dirty");

        // Existing file confirmed, then swapped before the write.
        let swapped = dir.join("swapped.mcr");
        fs::write(&swapped, "COMMENT : confirmed\n").unwrap();
        let snapshot = crate::file_watch::capture_disk_snapshot(&swapped);
        fs::write(&swapped, "COMMENT : swapped after confirm\n").unwrap();
        assert!(state.save_as_file_expecting(&swapped, &snapshot).is_err());
        assert_eq!(
            fs::read_to_string(&swapped).unwrap(),
            "COMMENT : swapped after confirm\n"
        );
        assert!(state.dirty());

        // Unchanged confirmed target: the save proceeds.
        let snapshot = crate::file_watch::capture_disk_snapshot(&swapped);
        state.save_as_file_expecting(&swapped, &snapshot).unwrap();
        assert_eq!(fs::read_to_string(&swapped).unwrap(), "DELAY : 1\n");
        assert!(!state.dirty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_import_logs_no_undo_and_preserves_redo() {
        // Importing a file with no commands (empty, or only
        // blank/unknown lines) changes nothing, so it must not log
        // a phantom undo entry: that enabled Undo for a no-op
        // Ctrl+Z and truncated a pending redo tail, unlike the
        // empty-paste no-op. Selection, dirty and the scroll
        // position stay untouched too.
        let dir = std::env::temp_dir().join(format!("orr-ef-impempty-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let empty = dir.join("empty.mcr");
        fs::write(&empty, "\nnot a command\n").unwrap();

        let mut state = state_with_commands(&["DELAY : 1", "DELAY : 2", "DELAY : 3"]);
        mark_saved(&mut state);
        // No history yet: the empty import must not create any.
        state.set_selection(&[0]);
        assert!(matches!(
            state.import_file(&empty),
            FileOutcome::Loaded { count: 0 }
        ));
        assert!(!state.undo_engine().undo_enabled());
        assert!(!state.undo_engine().redo_enabled());
        assert!(!state.dirty());
        assert_eq!(state.selection(), &[0]);
        assert_eq!(state.take_ensure_visible(), None);

        // A pending redo survives the empty import and still
        // replays afterwards.
        let _ = state.insert_command("ENDIF");
        assert!(state.undo());
        assert!(state.undo_engine().redo_enabled());
        assert!(matches!(
            state.import_file(&empty),
            FileOutcome::Loaded { count: 0 }
        ));
        assert!(state.undo_engine().redo_enabled(), "redo tail truncated");
        assert!(state.redo());
        assert_eq!(names(&state), vec!["DELAY", "DELAY", "DELAY", "END IF"]);
        let _ = fs::remove_dir_all(&dir);
    }

    // ---------- W3-M5: forwarded/programmatic open vs pending dialog ----
    //
    // `WM_SHOWME` is dispatched inside whatever nested message loop
    // is active — including a command edit/insert form's `ShowDialog`
    // — so `ShowMe -> OpenFile -> LoadFile`
    // and the FileSystemWatcher
    // `Changed -> LoadFile` handler run
    // UNGATED while a dialog is up. `LoadFile`'s `Items.Clear()`
    // detaches the pending dialog's row; `load_file` mirrors that by
    // clearing `pending_dialog`, and the shell's stale `dialog_id`
    // check then drops the orphaned dialog's confirm/cancel.

    #[test]
    fn open_file_loads_while_edit_dialog_pending() {
        let dir = std::env::temp_dir().join(format!("orr-ef-w3m5e-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let other = dir.join("other.mcr");
        fs::write(&other, "COMMENT : forwarded\n").unwrap();
        let other_str = other.to_str().unwrap().to_string();

        let mut state = state_with_commands(&["DELAY : 5"]);
        assert!(matches!(
            state.edit_command(0),
            MenuOutcome::ShowEditDialog { .. }
        ));
        assert!(state.pending_dialog_blocks());

        // The forwarded open must NOT be dropped as NotFound — C#
        // `LoadFile` runs inside the modal's nested message loop.
        assert!(matches!(
            state.open_file(Path::new(&other_str)),
            FileOutcome::Loaded { count: 1 }
        ));
        assert_eq!(names(&state), vec!["COMMENT"]);
        assert!(!state.dirty());
        // `Items.Clear()` detached the pending dialog's row — the
        // pending state is consumed so the still-open dialog's
        // OK/Cancel become stale no-ops (C# writes into orphaned
        // objects; nothing reaches the new document).
        assert!(state.pending_dialog_id().is_none());
        assert!(matches!(state.confirm_dialog(), MenuOutcome::Unhandled));
        assert!(matches!(state.cancel_dialog(), MenuOutcome::Unhandled));
        assert_eq!(names(&state), vec!["COMMENT"]);
        assert!(!state.dirty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_file_loads_while_insert_dialog_pending() {
        let dir = std::env::temp_dir().join(format!("orr-ef-w3m5i-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let other = dir.join("other.mcr");
        fs::write(&other, "COMMENT : forwarded\nDELAY : 9\n").unwrap();
        let other_str = other.to_str().unwrap().to_string();

        let mut state = AppState::new();
        assert!(matches!(
            state.insert_command("DelayCommand"),
            MenuOutcome::ShowEditDialog { .. }
        ));
        assert_eq!(state.collection().len(), 1); // phantom insert row

        // `Items.Clear()` removes the phantom `ListViewItem` too —
        // the still-open insert form's OK does NOT re-add it.
        assert!(matches!(
            state.open_file(Path::new(&other_str)),
            FileOutcome::Loaded { count: 2 }
        ));
        assert_eq!(names(&state), vec!["COMMENT", "DELAY"]);
        assert!(!state.dirty());
        assert!(state.pending_dialog_id().is_none());
        // Orphaned-dialog OK/Cancel: no row resurrected, no undo entry.
        // (C# still sets `WasChanged` on the form's OK click via
        // `BaseEditForm.btnOk_Click` — `note_dialog_ok_attempt` covers
        // that independently of pending state.)
        assert!(matches!(state.confirm_dialog(), MenuOutcome::Unhandled));
        assert_eq!(names(&state), vec!["COMMENT", "DELAY"]);
        assert!(matches!(state.cancel_dialog(), MenuOutcome::Unhandled));
        assert_eq!(names(&state), vec!["COMMENT", "DELAY"]);
        assert!(!state.dirty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_file_loads_while_modal_dialog_open() {
        // `modal_dialogs_open` counts the MiscDialog `ShowDialog`s —
        // `WM_SHOWME` reaches `WndProc` inside those nested loops
        // too, so the forwarded open proceeds there as well.
        let dir = std::env::temp_dir().join(format!("orr-ef-w3m5m-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let other = dir.join("other.mcr");
        fs::write(&other, "COMMENT : forwarded\n").unwrap();
        let other_str = other.to_str().unwrap().to_string();

        let mut state = state_with_commands(&["DELAY : 5"]);
        state.modal_dialog_opened();
        assert!(state.pending_dialog_blocks());
        assert!(matches!(
            state.open_file(Path::new(&other_str)),
            FileOutcome::Loaded { count: 1 }
        ));
        assert_eq!(names(&state), vec!["COMMENT"]);
        // The counted modal is untouched — its own close path still
        // releases the count normally.
        state.modal_dialog_closed();
        assert!(!state.pending_dialog_blocks());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_file_failure_keeps_pending_dialog() {
        // A failed forwarded open must leave the pending edit dialog
        // fully intact — only a SUCCESSFUL `LoadFile` detaches it
        // (`Items.Clear()` runs after the exists/read checks).
        let mut state = state_with_commands(&["DELAY : 5"]);
        assert!(matches!(
            state.edit_command(0),
            MenuOutcome::ShowEditDialog { .. }
        ));
        let dialog_id = state.pending_dialog_id();
        assert!(matches!(
            state.open_file(Path::new("/nonexistent/dir/x.mcr")),
            FileOutcome::NotFound
        ));
        assert_eq!(state.pending_dialog_id(), dialog_id);
        assert!(state.pending_dialog_blocks());
        // The dialog can still confirm normally.
        assert!(matches!(state.confirm_dialog(), MenuOutcome::Handled));
        assert_eq!(names(&state), vec!["DELAY"]);
        assert!(state.dirty());
    }

    #[test]
    fn menu_open_still_blocked_while_dialog_pending() {
        // Removing `open_file`'s guard must NOT open a menu bypass —
        // `menu_action`/`dispatch` still refuse while a dialog pends
        // (C# owner-disabled), including the dirty-confirm re-dispatch.
        let dir = std::env::temp_dir().join(format!("orr-ef-w3m5g-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let other = dir.join("other.mcr");
        fs::write(&other, "COMMENT : forwarded\n").unwrap();
        let other_str = other.to_str().unwrap().to_string();

        let mut state = state_with_commands(&["DELAY : 5"]);
        state.touch(); // dirty document behind the pending dialog
        assert!(matches!(
            state.edit_command(0),
            MenuOutcome::ShowEditDialog { .. }
        ));
        assert!(matches!(
            state.menu_action("file.open"),
            MenuOutcome::Unhandled
        ));
        assert!(matches!(
            state.menu_action_confirmed("file.new"),
            MenuOutcome::Unhandled
        ));
        assert_eq!(names(&state), vec!["DELAY"]);
        assert!(state.dirty());
        // Recent-file opens funnel through `dispatch` — same guard.
        assert!(matches!(
            state.menu_action(&format!("file.open-recent:{other_str}")),
            MenuOutcome::Unhandled
        ));
        assert_eq!(names(&state), vec!["DELAY"]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ensure_visible_pending_matches_bulkaddcommands() {
        // `BulkAddCommands` -> `EnsureVisible(index)` only when the
        // insert point isn't the last row.
        let dir = std::env::temp_dir().join(format!("orr-ef-ev-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let inc = dir.join("inc.mcr");
        fs::write(&inc, "COMMENT : imported\n").unwrap();
        let inc_str = inc.to_str().unwrap().to_string();

        // Open: index 0 — fires only when the file has more than 1 row.
        let mut opened = AppState::new();
        let _ = opened.open_file(Path::new(&inc_str));
        assert_eq!(opened.take_ensure_visible(), None);
        let two = dir.join("two.mcr");
        fs::write(&two, "COMMENT : a\nCOMMENT : b\n").unwrap();
        let _ = opened.open_file(&two);
        assert_eq!(opened.take_ensure_visible(), Some(0));

        // Import after selection row 0 of 2 -> index 1, final len 3.
        let mut state = state_with_commands(&["DELAY : 1", "DELAY : 2"]);
        state.set_selection(&[0]);
        let _ = state.import_file(Path::new(&inc_str));
        assert_eq!(state.take_ensure_visible(), Some(1));

        // Import after the last row -> index == final len - 1 -> skip.
        let mut state2 = state_with_commands(&["DELAY : 1"]);
        state2.set_selection(&[0]);
        let _ = state2.import_file(Path::new(&inc_str));
        assert_eq!(state2.take_ensure_visible(), None);

        // Paste uses the same insert-point rule.
        let mut p = state_with_commands(&["DELAY : 1", "DELAY : 2", "DELAY : 3"]);
        p.set_selection(&[0]);
        p.set_clipboard_text("COMMENT : x\n");
        p.paste();
        assert_eq!(p.take_ensure_visible(), Some(1));

        // Record-adopt: `undo_index` is the resolved `index`.
        let mut merged = p.collection().commands().to_vec();
        merged.extend(mcr::parse_multiline("COMMENT : r1\nCOMMENT : r2").unwrap());
        p.adopt_recording(merged, 1, String::new(), RecordMergeMode::Append, 2);
        assert_eq!(p.take_ensure_visible(), Some(1));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn recent_files_swap_quirk_in_memory() {
        let mut state = AppState::new();
        for p in ["a", "b", "c"] {
            state.record_recent(Path::new(p));
        }
        assert_eq!(
            state.recent_files(),
            [PathBuf::from("a"), PathBuf::from("b"), PathBuf::from("c")]
        );
        // Re-record "c": swap slots 0 and 2.
        state.record_recent(Path::new("c"));
        assert_eq!(
            state.recent_files(),
            [PathBuf::from("c"), PathBuf::from("b"), PathBuf::from("a")]
        );
        state.clear_recent_files();
        assert!(state.recent_files().is_empty());
    }

    #[test]
    fn open_recent_missing_file_notifies_and_prunes_entry() {
        let mut state = AppState::new();
        state.record_recent(Path::new("/nonexistent/dir/gone.mcr"));
        state.record_recent(Path::new("/nonexistent/dir/other.mcr"));
        // Picking a recent entry whose file was deleted/moved must not
        // be a silent dead click: surface the failure and drop the
        // stale entry so it stops occupying one of the five slots.
        let outcome = state.menu_action("file.open-recent:/nonexistent/dir/gone.mcr");
        assert!(
            matches!(outcome, MenuOutcome::FileOpenFailed { .. }),
            "missing recent file must notify"
        );
        assert_eq!(
            state.recent_files(),
            [PathBuf::from("/nonexistent/dir/other.mcr")]
        );
    }

    #[test]
    fn open_recent_missing_file_prunes_every_spelling() {
        // Two spellings of one missing file can both hold Recent
        // slots (they keyed lexically while missing). Picking one
        // must prune both, not leave the second as a dead row that
        // errors again on its own click. A relative entry and its
        // absolute form are the same file the same way.
        let mut state = AppState::new();
        state.record_recent(Path::new("/nonexistent/dir/sub/../gone.mcr"));
        state.record_recent(Path::new("/nonexistent/dir/gone.mcr"));
        state.record_recent(Path::new("/nonexistent/dir/other.mcr"));
        let outcome = state.menu_action("file.open-recent:/nonexistent/dir/gone.mcr");
        assert!(matches!(outcome, MenuOutcome::FileOpenFailed { .. }));
        assert_eq!(
            state.recent_files(),
            [PathBuf::from("/nonexistent/dir/other.mcr")]
        );

        let mut state = AppState::new();
        state.record_recent(Path::new("orr-gone-relative.mcr"));
        let absolute = std::env::current_dir()
            .unwrap()
            .join("orr-gone-relative.mcr");
        state.record_recent(&absolute);
        state.record_recent(Path::new("/nonexistent/dir/other.mcr"));
        assert_eq!(state.recent_files().len(), 3);
        let outcome = state.open_recent_file(&absolute);
        assert!(matches!(outcome, FileOutcome::NotFound));
        assert_eq!(
            state.recent_files(),
            [PathBuf::from("/nonexistent/dir/other.mcr")]
        );
    }

    #[test]
    fn dirty_gate_not_prompted_for_unloadable_recent_pick() {
        // A recent pick whose target was deleted/moved (or replaced
        // by a directory) since listing cannot replace the document,
        // so the dirty gate must not ask "Changes are not saved!"
        // first: Yes would then only produce the not-found error,
        // reading as a discard that never happened, and No would
        // suppress the error (and the stale-entry prune) entirely.
        // The pick must go straight to the not-found surface with
        // the dirty document untouched.
        let dir = std::env::temp_dir().join(format!("orr-ef-recent-gone-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let mut state = state_with_commands(&["DELAY : 100"]);
        assert!(state.dirty());
        state.record_recent(&dir.join("gone.mcr"));
        let outcome = state.menu_action("file.open-recent-index:0");
        assert!(
            matches!(outcome, MenuOutcome::FileOpenFailed { .. }),
            "missing recent pick must report not-found, not prompt discard"
        );
        assert_eq!(state.collection().len(), 1);
        assert!(state.dirty());
        assert!(state.recent_files().is_empty(), "stale entry pruned");

        // Same for a target that became a directory: kept in the
        // list (it may come back), still no discard prompt.
        let mut state = state_with_commands(&["DELAY : 100"]);
        state.record_recent(&dir);
        let outcome = state.menu_action("file.open-recent-index:0");
        assert!(matches!(outcome, MenuOutcome::FileOpenFailed { .. }));
        assert_eq!(state.collection().len(), 1);
        assert!(state.dirty());
        assert_eq!(state.recent_files(), [dir.clone()]);

        // A loadable recent target still passes the dirty gate.
        let present = dir.join("present.mcr");
        fs::write(&present, "DELAY : 5\n").unwrap();
        let mut state = state_with_commands(&["DELAY : 100"]);
        state.record_recent(&present);
        assert!(matches!(
            state.menu_action("file.open-recent-index:0"),
            MenuOutcome::ConfirmDiscard(_)
        ));
        assert_eq!(state.collection().len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn dirty_gate_not_prompted_for_unreadable_or_unparseable_recent_pick() {
        // Same hazard as a deleted target, one step later in the
        // load: the file exists but cannot be read (here: past the
        // macro size cap, the deterministic stand-in for an
        // unreadable file) or cannot be parsed. Neither outcome
        // replaces the document, so prompting "Changes are not
        // saved!" first reads as a discard on Yes and suppresses
        // the load error entirely on No. The pick must surface
        // the error straight away, dirty document untouched.
        let dir = std::env::temp_dir().join(format!("orr-ef-recent-bad-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let unparseable = dir.join("unparseable.mcr");
        fs::write(&unparseable, "DELAY : notanint\n").unwrap();
        let mut state = state_with_commands(&["DELAY : 100"]);
        assert!(state.dirty());
        state.record_recent(&unparseable);
        let outcome = state.menu_action("file.open-recent-index:0");
        assert!(
            matches!(outcome, MenuOutcome::FileOpenFailed { .. }),
            "unparseable recent pick must report the load error, not prompt discard"
        );
        assert_eq!(state.collection().len(), 1);
        assert!(state.dirty());

        // Sparse file one byte past the read cap: exists and stats
        // fine, but the loader's read fails before any replace.
        let oversized = dir.join("oversized.mcr");
        let file = fs::File::create(&oversized).unwrap();
        file.set_len(mcr::MAX_MACRO_FILE_BYTES + 1).unwrap();
        drop(file);
        let mut state = state_with_commands(&["DELAY : 100"]);
        assert!(state.dirty());
        state.record_recent(&oversized);
        let outcome = state.menu_action("file.open-recent-index:0");
        assert!(
            matches!(outcome, MenuOutcome::FileOpenFailed { .. }),
            "unreadable recent pick must report the load error, not prompt discard"
        );
        assert_eq!(state.collection().len(), 1);
        assert!(state.dirty());
        let _ = fs::remove_dir_all(&dir);
    }

    // ---------- play ----------

    #[test]
    fn play_variants_slice_the_collection() {
        let mut state = state_with_commands(&["DELAY : 1", "DELAY : 2", "DELAY : 3", "DELAY : 4"]);
        state.set_selection(&[1, 2]);

        // Each Play/PlayStep outcome latches `transport_live`
        // synchronously (the shell tick re-derives it); reset between
        // calls to simulate that tick.
        state.set_transport_live(false);
        match state.play_selection() {
            MenuOutcome::Play(req) => assert_eq!(req.commands.len(), 2),
            _ => panic!("expected Play"),
        }
        state.set_transport_live(false);
        match state.play_from_cursor() {
            MenuOutcome::Play(req) => {
                assert_eq!(req.commands.len(), 3); // skip(1)
                assert_eq!(req.start_index, 1);
            }
            _ => panic!("expected Play"),
        }
        state.set_transport_live(false);
        match state.play_to_cursor() {
            MenuOutcome::Play(req) => {
                assert_eq!(req.commands.len(), 2); // take(1 + 1)
            }
            _ => panic!("expected Play"),
        }
        state.set_transport_live(false);
        match state.play_step() {
            MenuOutcome::PlayStep => {}
            _ => panic!("expected PlayStep"),
        }
        state.set_transport_live(false);
        match state.play_all() {
            MenuOutcome::Play(req) => assert_eq!(req.commands.len(), 4),
            _ => panic!("expected Play"),
        }
        // Empty collection -> plain Handled (C# Replay guard).
        let mut empty = AppState::new();
        assert!(matches!(empty.play_all(), MenuOutcome::Handled));
    }

    /// Step-by-step finish tail: the highlight must land on the row
    /// AFTER the one just played (that row is what the next step
    /// runs), including the degenerate no-selection step, which
    /// selects row 0 without playing anything. Stepping the last
    /// row leaves the highlight on it — there is no next row, so
    /// the bounds check keeps the selection where it was instead
    /// of clearing it or wrapping to the top.
    #[test]
    fn step_finish_advances_highlight_to_next_row() {
        let mut state =
            state_with_commands(&["DELAY : 1", "DELAY : 2", "DELAY : 3", "DELAY : 4"]);
        state.set_selection(&[1]);
        let done = state.playback_finished(1, 1, true);
        assert_eq!(done.selected, Some(2));
        assert_eq!(state.selection(), &[2]);
        assert_eq!(state.current_index(), Some(2));

        // Last row: no advance, no wrap, selection untouched.
        state.set_selection(&[3]);
        let done = state.playback_finished(1, 3, true);
        assert_eq!(done.selected, None);
        assert_eq!(state.selection(), &[3]);

        // No-selection step plays nothing and selects row 0, so the
        // following step runs the first command.
        state.set_selection(&[]);
        let done = state.playback_finished(0, 0, true);
        assert_eq!(done.selected, Some(0));
        assert_eq!(state.selection(), &[0]);
    }

    /// Empty-selection / single-row play specials and the
    /// double-start latch: an empty selection still produces the
    /// degenerate empty-slice request (the shell flashes the strip
    /// and the finish tail decides the highlight), a one-row
    /// selection plays exactly that row, play-from-cursor with no
    /// selection on a one-row list slices past the end, and a
    /// second step while transport is live is refused.
    #[test]
    fn play_specials_empty_selection_and_double_step() {
        let mut state = state_with_commands(&["DELAY : 1", "DELAY : 2", "DELAY : 3"]);
        state.set_selection(&[]);
        match state.play_selection() {
            MenuOutcome::Play(req) => {
                assert!(req.commands.is_empty());
                assert_eq!(req.start_index, 0);
                assert!(!req.is_current);
            }
            _ => panic!("expected Play"),
        }
        state.set_transport_live(false);
        state.set_selection(&[2]);
        match state.play_selection() {
            MenuOutcome::Play(req) => {
                assert_eq!(req.commands.len(), 1);
                assert_eq!(req.start_index, 2);
            }
            _ => panic!("expected Play"),
        }

        // Double step: the first latches transport, the second is a
        // silent no-op until the finish tail releases the latch.
        state.set_transport_live(false);
        assert!(matches!(state.play_step(), MenuOutcome::PlayStep));
        assert!(matches!(state.play_step(), MenuOutcome::Handled));
        let _ = state.playback_finished(1, 2, true);
        assert!(matches!(state.play_step(), MenuOutcome::PlayStep));

        // One-row list, no selection: from-cursor starts at index 1
        // (past the only row), so the slice is empty and the finish
        // tail re-selects row 0.
        let mut single = state_with_commands(&["DELAY : 1"]);
        single.set_selection(&[]);
        match single.play_from_cursor() {
            MenuOutcome::Play(req) => {
                assert!(req.commands.is_empty());
                assert_eq!(req.start_index, 1);
            }
            _ => panic!("expected Play"),
        }
        let done = single.playback_finished(0, 1, false);
        assert_eq!(done.selected, Some(0));

        // Step on an empty list is refused without latching
        // transport, so a later insert + step still works.
        let mut empty = AppState::new();
        assert!(matches!(empty.play_step(), MenuOutcome::Handled));
        assert!(matches!(empty.play_selection(), MenuOutcome::Handled));
        assert!(matches!(empty.play_from_cursor(), MenuOutcome::Handled));
    }

    #[test]
    fn play_then_record_and_x_times_restore() {
        let mut state = state_with_commands(&["DELAY : 1"]);
        state.settings.number_of_playbacks = 3;
        // Play X times: prompt -> play_x_times.
        assert!(matches!(
            state.menu_action("actions.play.x-times"),
            MenuOutcome::PromptInteger(IntegerPrompt::PlayCount)
        ));
        match state.play_x_times(7) {
            MenuOutcome::Play(_) => {}
            _ => panic!("expected Play"),
        }
        assert_eq!(state.settings.number_of_playbacks, 7);
        // Finish restores the previous count.
        let done = state.playback_finished(1, 0, false);
        assert_eq!(state.settings.number_of_playbacks, 3);
        assert_eq!(done.selected, Some(0));

        // Play-then-record rides the whole-list Play request with its
        // flag set — the shell routes it to `play_all_then_record`
        // (`PlayMode::PlayAllThenRecord`), which chains into Append
        // recording inside `finish_playback`; `playback_finished` is
        // never consulted for that mode.
        match state.play_then_record() {
            MenuOutcome::Play(request) => assert!(request.play_then_record),
            _ => panic!("expected Play"),
        }
    }

    /// W4-M12 / BG19: `playXTimesToolStripMenuItem_Click` has NO
    /// empty-list guard — the "Enter the number of playbacks" prompt is
    /// shown even on an empty list, `NumberOfPlaybacks` is persisted on
    /// OK, `_tmpXTimesPlayback` stays latched until the NEXT
    /// `PlaybackFinished`, and `Replay()` no-ops on `IsListEmpty()`.
    /// The Ctrl+Shift+F5 shortcut reaches the handler because the child
    /// item's `Enabled` is never cleared (only the "Play special" parent
    /// is). This implementation pins the same bug-for-bug behaviour.
    #[test]
    fn play_x_times_on_empty_list_still_prompts_and_persists() {
        let mut state = AppState::new();
        state.settings.number_of_playbacks = 4;
        // The prompt fires unconditionally — C# shows it on empty lists.
        assert!(matches!(
            state.menu_action("actions.play.x-times"),
            MenuOutcome::PromptInteger(IntegerPrompt::PlayCount)
        ));
        // Apply step: latches restore + persists the count, then the
        // playback request no-ops (`Replay()` `IsListEmpty` guard).
        assert!(matches!(state.play_x_times(9), MenuOutcome::Handled));
        assert_eq!(state.settings.number_of_playbacks, 9);
        // The latched restore is released by the NEXT playback finish —
        // even one belonging to a later, unrelated play (C#
        // `_tmpXTimesPlayback` survives until `PlaybackFinished`).
        let done = state.playback_finished(0, 0, false);
        assert_eq!(state.settings.number_of_playbacks, 4);
        assert_eq!(done.selected, None);
    }

    /// The latched X-times restore is a settings-level obligation, not
    /// document state: `NewMacro`/`LoadFile` must not drop it, or the
    /// persisted X-times count becomes the permanent
    /// `NumberOfPlaybacks` and every later PLAY repeats that many
    /// times. `_tmpXTimesPlayback` survives until `PlaybackFinished`
    /// regardless of document switches in between.
    #[test]
    fn x_times_restore_survives_new_macro() {
        let mut state = AppState::new();
        state.settings.number_of_playbacks = 4;
        assert!(matches!(state.play_x_times(9), MenuOutcome::Handled));
        assert_eq!(state.settings.number_of_playbacks, 9);
        state.new_macro();
        let done = state.playback_finished(0, 0, false);
        assert_eq!(state.settings.number_of_playbacks, 4);
        assert_eq!(done.selected, None);
    }

    // ---------- recording merge ----------

    #[test]
    fn record_merge_modes_wire_through() {
        let mut state = state_with_commands(&["DELAY : 1", "DELAY : 2"]);

        // Append.
        let _ = state.begin_record(RecordMergeMode::Append);
        let recorded = mcr::parse_multiline("COMMENT : rec").unwrap();
        assert!(matches!(
            state.finish_recording(recorded),
            MenuOutcome::Handled
        ));
        assert_eq!(names(&state), vec!["DELAY", "DELAY", "COMMENT"]);
        assert!(state.undo_engine().undo_enabled());

        // InsertAtCursor with selection -> after first selected.
        state.set_selection(&[0]);
        let _ = state.begin_record(RecordMergeMode::InsertAtCursor);
        let recorded = mcr::parse_multiline("COMMENT : at").unwrap();
        let _ = state.finish_recording(recorded);
        assert_eq!(names(&state)[1], "COMMENT");

        // Replace over non-empty -> overwrite confirm, then confirmed clears.
        let outcome = state.begin_record(RecordMergeMode::Replace);
        assert!(matches!(
            outcome,
            MenuOutcome::ConfirmRecordOverwrite(RecordMergeMode::Replace)
        ));
        assert!(!state.collection().is_empty()); // not cleared before confirm
        let _ = state.begin_record_confirmed(RecordMergeMode::Replace);
        assert!(state.collection().is_empty());
        let recorded = mcr::parse_multiline("DELAY : 9").unwrap();
        let _ = state.finish_recording(recorded);
        assert_eq!(names(&state), vec!["DELAY"]);
        assert!(state.dirty());
    }

    #[test]
    fn replace_clear_does_not_dirty_until_record_stop() {
        // w9-low-triage `dirty`: `Items.Clear()` in `Record()` does
        // NOT set `WasChanged` — only `BulkAddCommands` at stop does
        //. A quit mid-record must exit silently like
        // the specified behaviour, and a failed record start leaves a clean empty
        // document.
        // Clean loaded document: commands present, WasChanged=false —
        // `state_with_commands` can't be used (it touches → dirty).
        let mut state = AppState::new();
        for cmd in mcr::parse_multiline("DELAY : 1\nDELAY : 2").unwrap() {
            state.collection_mut().add(cmd);
        }
        assert!(!state.dirty());
        let _ = state.begin_record_confirmed(RecordMergeMode::Replace);
        assert!(state.collection().is_empty());
        // Still clean mid-record — the quit prompt must NOT fire.
        assert!(!state.dirty());
        // Stop marks dirty via the `BulkAddCommands` equivalent — even
        // for an empty recording (`WasChanged = true` first line).
        let _ = state.finish_recording(Vec::new());
        assert!(state.dirty());
        assert!(state.collection().is_empty());
    }

    #[test]
    fn menu_replace_tap_failure_restores_document() {
        // Menu/toolbar Record Replace clears the document up front
        // (`begin_record_confirmed`) and the shell syncs the empty
        // document into the recorder BEFORE the tap install outcome
        // is known. A tap refusal must give the macro back — the
        // hotkey path never clears before the tap succeeds, and a
        // failed start otherwise loses the document with dirty=false
        // and no undo entry.
        use openrecorder_engine::backends::MockHost;
        use openrecorder_engine::PlatformHost;
        let mut state = AppState::new();
        for cmd in mcr::parse_multiline("DELAY : 1\nCOMMENT : keep").unwrap() {
            state.collection_mut().add(cmd);
        }
        state.set_selection(&[1]);
        assert!(!state.dirty());

        let mut host = MockHost::new();
        host.hotkey_registration_ok = true;
        let host: Arc<MockHost> = Arc::new(host);
        let dyn_host: Arc<dyn PlatformHost> = host;
        let recorder = crate::record_play::RecorderApp::with_host(
            dyn_host,
            openrecorder_engine::Settings::default(),
        );
        // Shell sequence: document cleared, synced into the recorder,
        // then the record start is attempted and the tap refuses.
        let _ = state.begin_record_confirmed(RecordMergeMode::Replace);
        assert!(state.collection().is_empty());
        recorder.with_collection_mut(|c| c.clear());
        recorder.fail_next_record_tap_start();
        assert_eq!(
            recorder.record_start(RecordMergeMode::Replace, None),
            crate::record_play::RecordStartOutcome::Failed
        );
        // The shell reports the failed start back to the document.
        state.rollback_failed_record_start();
        assert_eq!(names(&state), vec!["DELAY", "COMMENT"]);
        assert_eq!(state.selection(), &[1]);
        assert!(!state.dirty());
        assert!(!state.transport_live);
    }

    #[test]
    fn finish_recording_replace_appends_after_mid_record_load() {
        // W9-N1 (AppState side): a `LoadFile` during the session
        // repopulates the document; the stop merge must APPEND the
        // recorded commands after the surviving rows — C#
        // `BulkAddCommands(.., RecordAt == -1)` — not clear+add.
        let mut state = state_with_commands(&["DELAY : 1"]);
        state.settings.hide_recording_confirmation = true;
        let _ = state.begin_record(RecordMergeMode::Replace);
        assert!(state.collection().is_empty());
        // Simulate the mid-record `open_file` repopulating the doc.
        let loaded = mcr::parse_multiline("COMMENT : loaded\nDELAY : 7").unwrap();
        for cmd in loaded {
            state.collection_mut().add(cmd);
        }
        // Dirty flag isn't under test here (helper already left it
        // set); undo reset etc. handled inside open_file — we only
        // need the rows present at finish.
        let recorded = mcr::parse_multiline("COMMENT : rec").unwrap();
        let _ = state.finish_recording(recorded);
        assert_eq!(
            names(&state),
            vec!["COMMENT", "DELAY", "COMMENT"],
            "loaded rows must survive; recorded command appends at end"
        );
        assert!(state.dirty());
        // Undo removes ONLY the recorded tail at the append index.
        state.undo();
        assert_eq!(names(&state), vec!["COMMENT", "DELAY"]);
    }

    #[test]
    fn adopt_recording_replaces_document_and_logs_undo() {
        // The runtime path: RecorderApp merges into its own collection,
        // then the UI adopts the result — dirty even for an empty merge
        // (`WasChanged = true` unconditionally) and one AddCommands
        // undo entry carrying the recorded-only payload.
        let mut state = state_with_commands(&["DELAY : 1", "DELAY : 2"]);
        // RecorderApp's Append merge result: existing + recorded tail.
        let mut merged = state.collection().commands().to_vec();
        merged.extend(mcr::parse_multiline("COMMENT : a\nCOMMENT : b").unwrap());
        state.adopt_recording(
            merged,
            2,
            "COMMENT : a\nCOMMENT : b\n".to_string(),
            RecordMergeMode::Append,
            2,
        );
        assert_eq!(names(&state), vec!["DELAY", "DELAY", "COMMENT", "COMMENT"]);
        assert!(state.dirty());
        assert!(state.undo_engine().undo_enabled());
        // Undo removes the appended tail at the recorded index.
        state.undo();
        assert_eq!(names(&state), vec!["DELAY", "DELAY"]);
    }

    #[test]
    fn adopt_recording_stale_undo_index_still_captures_recorded_rows() {
        // `undo_index` was resolved against the document at
        // merge time; if that document shrank before the adopt
        // (a load landing mid-recording), the recorded slice
        // falls outside `merged`. The entry must still capture
        // the exact recorded rows — an empty snapshot left redo
        // to re-parse the joined payload, inventing a
        // BREAKPOINT row from the multiline filename below and
        // truncating it, while undo's payload-text removal
        // could not even find the rows to remove.
        use openrecorder_engine::command::{EditDialogFields, PlayMacroDialogFields};
        let mut state = state_with_commands(&["DELAY : 1"]);
        let recorded = mcr::parse_multiline("PLAY MACRO : a.mcr\nELSE").unwrap();
        recorded[0]
            .lock()
            .unwrap()
            .apply_edit_dialog_fields(&EditDialogFields::PlayMacro(PlayMacroDialogFields {
                filename: "a\nBREAKPOINT".to_string(),
            }));
        let payload = AppState::serialize_commands(&recorded);
        let mut merged = state.collection().commands().to_vec();
        merged.extend(recorded);
        state.adopt_recording(merged, 9, payload, RecordMergeMode::Append, 2);
        let lines = |state: &AppState| {
            state
                .collection()
                .commands()
                .iter()
                .map(|c| c.lock().unwrap().to_line())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            lines(&state),
            vec![
                "DELAY : 1".to_string(),
                "PLAY MACRO : a\nBREAKPOINT".to_string(),
                "ELSE".to_string(),
            ]
        );
        assert!(state.undo(), "undo removes the recorded rows");
        assert_eq!(lines(&state), vec!["DELAY : 1".to_string()]);
        assert!(state.redo(), "redo restores the exact recorded rows");
        assert_eq!(
            lines(&state),
            vec![
                "DELAY : 1".to_string(),
                "PLAY MACRO : a\nBREAKPOINT".to_string(),
                "ELSE".to_string(),
            ]
        );
    }

    #[test]
    fn adopt_recording_insert_at_cursor_remaps_selection_by_recorded_count() {
        // AG5: `recorded_count` — NOT the merged length — drives the
        // InsertAtCursor selection shift. `merged.len()` (6) would
        // over-shift every index at/past the insert point.
        let mut state = state_with_commands(&["DELAY : 1", "DELAY : 2", "DELAY : 3", "DELAY : 4"]);
        // Selection straddles the insert point: index 1 stays put,
        // indices >= 2 shift by the recorded count.
        state.set_selection(&[1, 2, 3]);
        state.selection_anchor = Some(3);
        state.set_current_index(Some(3));

        // RecorderApp's InsertAtCursor merge: recorded commands land
        // after the first selected row (selection[0] + 1 = 2).
        let mut merged = state.collection().commands().to_vec();
        let recorded = mcr::parse_multiline("COMMENT : a\nCOMMENT : b").unwrap();
        for (offset, cmd) in recorded.into_iter().enumerate() {
            merged.insert(2 + offset, cmd);
        }
        state.adopt_recording(
            merged,
            2,
            "COMMENT : a\nCOMMENT : b\n".to_string(),
            RecordMergeMode::InsertAtCursor,
            2,
        );

        assert_eq!(
            names(&state),
            vec!["DELAY", "DELAY", "COMMENT", "COMMENT", "DELAY", "DELAY"]
        );
        // remap_after_insert(2, recorded_count=2): [1,2,3] -> [1,4,5],
        // current 3 -> 5; index 1 below the insert point is untouched.
        assert_eq!(state.selection(), &[1, 4, 5]);
        assert_eq!(state.selection_anchor, Some(5));
        assert_eq!(state.current_index(), Some(5));
        // `BulkAddCommands` -> EnsureVisible fires for a mid-list insert.
        assert_eq!(state.take_ensure_visible(), Some(2));
        assert!(state.dirty());

        // Undo removes the recorded pair at the insert index and shifts
        // the surviving selection/focus back down.
        state.undo();
        assert_eq!(names(&state), vec!["DELAY", "DELAY", "DELAY", "DELAY"]);
        assert_eq!(state.selection(), &[1, 2, 3]);
        assert_eq!(state.selection_anchor, Some(3));
        assert_eq!(state.current_index(), Some(3));
    }

    #[test]
    fn adopt_replace_does_not_resurrect_pre_replace_history() {
        // Two adopts in a row: Append, then Replace. The Replace
        // adopt swaps the whole document, so undo history logged
        // against the pre-replace rows must not survive it —
        // otherwise undoing past the recorded rows walks phantom
        // entries whose rows are gone, and redoing them re-inserts
        // the replaced macro alongside the new recording.
        let mut state = state_with_commands(&["DELAY : 1", "DELAY : 2"]);
        let mut merged = state.collection().commands().to_vec();
        merged.extend(mcr::parse_multiline("COMMENT : a").unwrap());
        state.adopt_recording(
            merged,
            2,
            "COMMENT : a\n".to_string(),
            RecordMergeMode::Append,
            1,
        );
        state.set_selection(&[2]);
        let recorded = mcr::parse_multiline("COMMENT : b").unwrap();
        state.adopt_recording(
            recorded,
            0,
            "COMMENT : b\n".to_string(),
            RecordMergeMode::Replace,
            1,
        );
        assert_eq!(names(&state), vec!["COMMENT"]);
        assert!(state.selection().is_empty());
        assert!(state.dirty());
        assert!(state.needs_discard_confirm());

        // Undo removes only the recorded row; nothing older is
        // left to undo, and redo brings back only that row.
        assert!(state.undo());
        assert!(state.collection().is_empty());
        assert!(!state.undo_engine().undo_enabled());
        assert!(!state.undo());
        assert!(state.redo());
        assert_eq!(names(&state), vec!["COMMENT"]);
        assert!(!state.undo_engine().redo_enabled());
        assert!(state.dirty());
    }

    #[test]
    fn finish_recording_replace_does_not_resurrect_pre_replace_history() {
        // Same history boundary on the AppState merge path: a
        // confirmed Replace clears the document at record start, so
        // the finish merge starts a fresh undo history.
        let mut state = state_with_commands(&["DELAY : 1"]);
        let mut merged = state.collection().commands().to_vec();
        merged.extend(mcr::parse_multiline("COMMENT : a").unwrap());
        state.adopt_recording(
            merged,
            1,
            "COMMENT : a\n".to_string(),
            RecordMergeMode::Append,
            1,
        );
        let _ = state.begin_record_confirmed(RecordMergeMode::Replace);
        let recorded = mcr::parse_multiline("COMMENT : b").unwrap();
        let _ = state.finish_recording(recorded);
        assert_eq!(names(&state), vec!["COMMENT"]);

        assert!(state.undo());
        assert!(state.collection().is_empty());
        assert!(!state.undo_engine().undo_enabled());
        assert!(state.redo());
        assert_eq!(names(&state), vec!["COMMENT"]);
        assert!(!state.undo_engine().redo_enabled());
    }

    #[test]
    fn adopt_append_twice_keeps_selection_and_undo_redo_round_trips() {
        // Clean saved document: two Append adopts leave the
        // selection/anchor/focus on the same rows, mark dirty, and
        // undoing both returns to the exact saved content (clean,
        // no unsaved prompt); redoing both re-applies in order.
        let mut state = AppState::new();
        for cmd in mcr::parse_multiline("DELAY : 1\nDELAY : 2").unwrap() {
            state.collection_mut().add(cmd);
        }
        state.saved_text = Some(AppState::serialize_commands(state.collection().commands()));
        assert!(!state.dirty());
        state.set_selection(&[1]);
        state.selection_anchor = Some(1);
        state.set_current_index(Some(1));

        for (index, line) in [(2, "COMMENT : a"), (3, "COMMENT : b")] {
            let mut merged = state.collection().commands().to_vec();
            merged.extend(mcr::parse_multiline(line).unwrap());
            state.adopt_recording(
                merged,
                index,
                format!("{line}\n"),
                RecordMergeMode::Append,
                1,
            );
            assert_eq!(state.selection(), &[1]);
            assert_eq!(state.selection_anchor, Some(1));
            assert_eq!(state.current_index(), Some(1));
            assert!(state.dirty());
            assert!(state.needs_discard_confirm());
        }
        assert_eq!(names(&state), vec!["DELAY", "DELAY", "COMMENT", "COMMENT"]);

        assert!(state.undo());
        assert!(state.undo());
        assert_eq!(names(&state), vec!["DELAY", "DELAY"]);
        assert_eq!(state.selection(), &[1]);
        assert!(!state.dirty());
        assert!(!state.needs_discard_confirm());

        assert!(state.redo());
        assert!(state.redo());
        assert_eq!(names(&state), vec!["DELAY", "DELAY", "COMMENT", "COMMENT"]);
        assert!(state.dirty());
    }

    #[test]
    fn adopt_empty_append_keeps_document_and_selection_but_marks_dirty() {
        // A recording whose commands were all filtered/trimmed
        // adopts as a no-op merge: rows and selection untouched,
        // dirty still set so the unsaved prompt fires.
        let mut state = AppState::new();
        for cmd in mcr::parse_multiline("DELAY : 1\nDELAY : 2").unwrap() {
            state.collection_mut().add(cmd);
        }
        state.saved_text = Some(AppState::serialize_commands(state.collection().commands()));
        state.set_selection(&[0, 1]);
        state.selection_anchor = Some(0);
        state.set_current_index(Some(1));
        let merged = state.collection().commands().to_vec();
        state.adopt_recording(merged, 2, String::new(), RecordMergeMode::Append, 0);
        assert_eq!(names(&state), vec!["DELAY", "DELAY"]);
        assert_eq!(state.selection(), &[0, 1]);
        assert_eq!(state.selection_anchor, Some(0));
        assert_eq!(state.current_index(), Some(1));
        assert!(state.dirty());
        assert!(state.needs_discard_confirm());
    }

    #[test]
    fn title_set_tracks_csharp_title_rewrites() {
        // C# starts at designer "Macro Recorder"; only New/Open/SaveAs
        // rewrite it to "OpenMacroRecorder - …".
        let mut state = AppState::new();
        assert!(!state.menu_state().title_set);
        state.new_macro();
        assert!(state.menu_state().title_set);
        assert_eq!(state.menu_state().file_path, "");
    }

    #[test]
    fn menu_state_file_path_is_bounded_escaped_title_line() {
        // The `file-path` property feeds the OS window title and
        // the custom caption verbatim in the shell, so the display
        // form must be one bounded escaped line: a hostile name
        // cannot forge/reorder/hide inside the title, and an
        // extreme-length path cannot overflow it. The stored path
        // and the license suffix stay untouched.
        let mut state = AppState::new();
        state.file_path = Some(PathBuf::from("/home/user/macros/daily.mcr"));
        assert_eq!(state.menu_state().file_path, "/home/user/macros/daily.mcr");

        let evil = PathBuf::from(
            "/tmp/evil\nOpenMacroRecorder - fake\r\t\u{1b}[31m\u{202e}\u{200b}x\u{2060}.mcr",
        );
        state.file_path = Some(evil.clone());
        let ms = state.menu_state();
        assert_eq!(ms.file_path.lines().count(), 1, "{:?}", ms.file_path);
        assert!(
            ms.file_path
                .contains(
                    "evil\\nOpenMacroRecorder - fake\\r\\t\\u{1b}[31m\\u{202e}\\u{200b}x\\u{2060}.mcr"
                ),
            "{:?}",
            ms.file_path
        );
        assert!(!ms.file_path.contains(['\u{200b}', '\u{2060}']));
        assert_eq!(state.file_path(), Some(evil.as_path()));
        assert_eq!(ms.title_suffix, " (UNLICENSED)");

        state.file_path = Some(PathBuf::from(format!("/{}/tail.mcr", "a".repeat(5000))));
        let shown = state.menu_state().file_path;
        assert!(shown.chars().count() <= 384, "{}", shown.len());
        assert!(shown.ends_with("tail.mcr"), "{shown:?}");
    }

    #[test]
    fn title_license_suffix_lifecycle() {
        // C# appends `_titleSuffix` once in Load AFTER the argv
        // LoadFile — the startup file title keeps it; the first later
        // New/Open/SaveAs `Text =` rewrite drops it for good.
        let dir = std::env::temp_dir().join(format!("mrsuffix{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.mcr");
        std::fs::write(&file, "DELAY : 1\n").unwrap();

        let mut state = AppState::new();
        assert!(state.menu_state().title_license_suffix);
        assert!(!state.menu_state().title_set);

        // Startup argv load keeps the suffix.
        assert!(matches!(
            state.open_file_startup(&file),
            FileOutcome::Loaded { .. }
        ));
        let ms = state.menu_state();
        assert!(ms.title_set && ms.title_license_suffix);

        // A later Open drops it permanently.
        let file2 = dir.join("b.mcr");
        std::fs::write(&file2, "DELAY : 2\n").unwrap();
        state.open_file(&file2);
        assert!(!state.menu_state().title_license_suffix);

        // New also drops it (and stays dropped).
        state.open_file_startup(&file);
        assert!(state.menu_state().title_license_suffix);
        state.new_macro();
        let ms = state.menu_state();
        assert!(ms.title_set && !ms.title_license_suffix && ms.file_path.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plain_save_keeps_suffix_saveas_drops_it() {
        // `SaveFile` writes bytes only — `Text` is untouched, so a
        // plain `Save` keeps the startup `_titleSuffix`; only `SaveAS`
        // rewrites `Text`.
        let dir = std::env::temp_dir().join(format!("mrsave{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.mcr");
        std::fs::write(&file, "DELAY : 1\n").unwrap();

        let mut state = AppState::new();
        assert!(matches!(
            state.open_file_startup(&file),
            FileOutcome::Loaded { .. }
        ));
        assert!(state.menu_state().title_license_suffix);

        // Plain `Save` (named file -> `save_file`) keeps the suffix.
        state.save_file(&file).unwrap();
        assert!(state.menu_state().title_license_suffix);

        // `SaveAS` to a new path drops it permanently.
        let file2 = dir.join("b.mcr");
        state.save_as_file(&file2).unwrap();
        assert!(!state.menu_state().title_license_suffix);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_relative_path_with_colon_is_stored_absolute() {
        // `resolve_path` mirrors the specified colon check: a path
        // containing `:` is assumed drive-qualified and used verbatim.
        // On Unix `:` is a legal file-name character, so a relative
        // `sub/a:b.mcr` was stored relative as `_strCurrentFile` (and
        // in Recent) — title/scheduler/edit-in-notepad then carried a
        // cwd-relative spelling that breaks outside this process's
        // cwd, the same bug class the Save As absolutize fixed.
        let resolved = resolve_path(Path::new("sub/a:b.mcr"));
        assert!(
            std::path::Path::new(&resolved).is_absolute(),
            "resolved relative path {resolved:?}"
        );
        assert!(resolved.ends_with("a:b.mcr"), "resolved {resolved:?}");
        // An already-absolute colon path keeps its exact spelling.
        let abs = std::env::temp_dir().join("a:b.mcr");
        let abs_str = abs.to_str().unwrap();
        assert_eq!(resolve_path(Path::new(abs_str)), abs);
    }

    #[test]
    fn open_dot_slash_relative_path_resolves_to_clean_spelling() {
        // `openrecorder ./a.mcr` (or a forwarded `./a.mcr`) used to
        // store `<cwd>/./a.mcr` as `_strCurrentFile` and in Recent —
        // a second, uglier entry for the same file next to the clean
        // spelling the picker produces, wasting one of five slots.
        assert_eq!(
            resolve_path(Path::new("./a.mcr")),
            resolve_path(Path::new("a.mcr"))
        );
        assert_eq!(
            resolve_path(Path::new("sub//a.mcr")),
            resolve_path(Path::new("sub/a.mcr"))
        );
        assert!(!resolve_path(Path::new("./a.mcr"))
            .to_string_lossy()
            .contains("/./"));
    }

    #[test]
    fn save_as_relative_path_is_stored_absolute() {
        // The native save picker always returns an absolute path, but
        // the typed-path fallback (Linux without portal/zenity) passes
        // whatever was typed. `open_file` absolutizes via
        // `resolve_path`; Save As stored the relative spelling as
        // `_strCurrentFile`, so the title, scheduler and
        // edit-in-notepad all carried a cwd-relative path that breaks
        // outside this process's cwd.
        let name = format!("orw-rel-save-{}.mcr", std::process::id());
        let mut state = state_with_commands(&["DELAY : 1"]);
        let result = state.save_as_file(Path::new(&name));
        let stored = state.file_path().map(|p| p.to_string_lossy().into_owned());
        let dirty = state.dirty();
        // Clean up before asserting so a failure leaves no litter in
        // the crate directory (the test cwd).
        let _ = std::fs::remove_file(&name);
        if let Some(p) = &stored {
            let _ = std::fs::remove_file(p);
        }
        result.unwrap();
        let stored = stored.expect("file_path set after save-as");
        assert!(
            std::path::Path::new(&stored).is_absolute(),
            "save-as stored relative path {stored:?}"
        );
        assert!(stored.ends_with(&name), "stored {stored:?}");
        assert!(!dirty);
    }

    /// Watcher arm failure (e.g. inotify limit, or here a parent
    /// directory that does not exist yet) must not stick: the next
    /// Save retries arming for the same path instead of keeping the
    /// failed `None` for the rest of the session.
    #[test]
    fn file_watch_arm_failure_retries_on_next_save() {
        let dir = std::env::temp_dir().join(format!("orw-arm-retry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("macro.mcr");
        let path_str = path.to_string_lossy().into_owned();
        let mut state = state_with_commands(&["DELAY : 1"]);

        // Parent missing: the write fails and no watcher could arm.
        assert!(state.save_file(Path::new(&path_str)).is_err());
        assert!(state.file_watch.is_none(), "watcher armed without parent");

        // Parent appears; the next Save arms the watcher and an
        // external modify queues a reload prompt.
        std::fs::create_dir_all(&dir).unwrap();
        state.save_file(Path::new(&path_str)).unwrap();
        assert!(state.file_watch.is_some(), "arm not retried on next save");
        let _ = state.take_file_watch_events();
        std::fs::write(&path, "DELAY : 9\n").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut events = Vec::new();
        while events.is_empty() && std::time::Instant::now() < deadline {
            events = state.take_file_watch_events();
            if events.is_empty() {
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
        }
        assert!(!events.is_empty(), "retried watcher never delivered");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An external-change event queued while the shell tick is blocked
    /// (native file picker / reload prompt up) must not prompt after
    /// the user has reloaded the file: the queued prompt is stale,
    /// and answering Yes would reload the just-loaded content over
    /// any edits made since. A clean Save, by contrast, no longer
    /// writes over the external change, so its prompt stays live.
    /// A genuinely new external change afterwards must still prompt.
    #[test]
    fn stale_file_watch_prompt_cleared_by_save_and_reload() {
        for reload in [false, true] {
            let dir = std::env::temp_dir().join(format!(
                "orw-stale-{}-{}",
                std::process::id(),
                if reload { "reload" } else { "save" }
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("macro.mcr");
            let path_str = path.to_string_lossy().into_owned();
            std::fs::write(&path, "DELAY : 1\n").unwrap();

            let mut state = AppState::new();
            assert!(matches!(
                state.open_file(Path::new(&path_str)),
                FileOutcome::Loaded { .. }
            ));
            let _ = state.take_file_watch_events();

            // External change queues while the tick is "blocked".
            std::fs::write(&path, "DELAY : 2\n").unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while state
                .file_watch
                .as_ref()
                .map(|w| w.pending_len())
                .unwrap_or(0)
                == 0
                && std::time::Instant::now() < deadline
            {
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            assert!(
                state
                    .file_watch
                    .as_ref()
                    .map(|w| w.pending_len())
                    .unwrap_or(0)
                    > 0,
                "external change never queued"
            );

            if reload {
                // User reopens the same file: fresh content loaded.
                assert!(matches!(
                    state.open_file(Path::new(&path_str)),
                    FileOutcome::Loaded { .. }
                ));
                assert!(
                    state.take_file_watch_events().is_empty(),
                    "stale reload prompt survived reload"
                );
            } else {
                // Clean save must not clobber the external change;
                // the reload prompt for it is still live.
                state.save_file(Path::new(&path_str)).unwrap();
                assert_eq!(std::fs::read_to_string(&path).unwrap(), "DELAY : 2\n");
                assert!(
                    !state.take_file_watch_events().is_empty(),
                    "reload prompt lost after clean save"
                );
            }

            // Sentinel: a new external change still queues a prompt.
            std::fs::write(&path, "DELAY : 3\n").unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            let mut events = Vec::new();
            while events.is_empty() && std::time::Instant::now() < deadline {
                events = state.take_file_watch_events();
                if events.is_empty() {
                    std::thread::sleep(std::time::Duration::from_millis(25));
                }
            }
            assert!(
                !events.is_empty(),
                "external change after save/reload missed"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// A dirty Save must not silently overwrite an external change
    /// the reload prompt has not resolved yet (prompt deferred by a
    /// modal/transport, or the watcher event missed): the guarded
    /// writer only rechecks against a snapshot taken at save start,
    /// so without a known-content check the external version is
    /// clobbered and the queued prompt cleared as stale. The first
    /// Save refuses (document stays dirty, external bytes stay, the
    /// reload prompt stays queued); saving again — after the error
    /// told the user — deliberately overwrites, as does a Save
    /// after the user declined the reload prompt.
    #[test]
    fn dirty_save_refuses_unseen_external_change_until_acknowledged() {
        let dir = std::env::temp_dir().join(format!("orw-unseen-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("macro.mcr");
        let path_str = path.to_string_lossy().into_owned();
        std::fs::write(&path, "DELAY : 1\n").unwrap();

        let mut state = AppState::new();
        assert!(matches!(
            state.open_file(Path::new(&path_str)),
            FileOutcome::Loaded { .. }
        ));
        let _ = state.take_file_watch_events();

        // External change lands; the prompt has not been answered
        // (here: not even drained). The user edits and saves.
        std::fs::write(&path, "DELAY : 2\n").unwrap();
        for cmd in mcr::parse_multiline("DELAY : 5").unwrap() {
            state.collection_mut().add(cmd);
        }
        state.touch();
        assert!(state.dirty());

        let refused = state.save_file(Path::new(&path_str));
        assert!(
            refused.is_err(),
            "dirty save clobbered unseen external change"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "DELAY : 2\n");
        assert!(state.dirty(), "refused save cleared dirty");
        assert!(
            !state.take_file_watch_events().is_empty(),
            "reload prompt for the external change was dropped"
        );

        // Second Save, after the refusal surfaced it, overwrites.
        state.save_file(Path::new(&path_str)).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "DELAY : 1\nDELAY : 5\n"
        );
        assert!(!state.dirty());

        // Declining the reload prompt acknowledges the external
        // bytes: the next dirty Save overwrites without refusing.
        std::fs::write(&path, "DELAY : 3\n").unwrap();
        state.note_file_watch_declined(&path, b"DELAY : 3\n");
        for cmd in mcr::parse_multiline("DELAY : 6").unwrap() {
            state.collection_mut().add(cmd);
        }
        state.touch();
        state.save_file(Path::new(&path_str)).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "DELAY : 1\nDELAY : 5\nDELAY : 6\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The watched file's parent directory is renamed away and a
    /// fresh directory recreated at the same path (sync tools,
    /// `git clean` + checkout, tmp cleaners): the OS watch stays on
    /// the old inode, so without re-arming, external changes in the
    /// recreated directory never prompt again — `sync_file_watch`
    /// kept the stranded watcher because the path still matched.
    /// The next Save must re-arm onto the new directory.
    #[cfg(unix)]
    #[test]
    fn file_watch_rearms_after_parent_dir_recreated() {
        let dir = std::env::temp_dir().join(format!("orw-recreated-{}", std::process::id()));
        let moved =
            std::env::temp_dir().join(format!("orw-recreated-moved-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&moved);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("macro.mcr");
        let path_str = path.to_string_lossy().into_owned();
        std::fs::write(&path, "DELAY : 1\n").unwrap();

        let mut state = AppState::new();
        assert!(matches!(
            state.open_file(Path::new(&path_str)),
            FileOutcome::Loaded { .. }
        ));
        let _ = state.take_file_watch_events();

        // Parent renamed away, fresh directory recreated in place.
        std::fs::rename(&dir, &moved).unwrap();
        std::fs::create_dir_all(&dir).unwrap();

        // Save writes into the recreated directory and must re-arm
        // the watcher onto it.
        state.save_file(Path::new(&path_str)).unwrap();
        let _ = state.take_file_watch_events();

        std::fs::write(&path, "DELAY : 9\n").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut events = Vec::new();
        while events.is_empty() && std::time::Instant::now() < deadline {
            events = state.take_file_watch_events();
            if events.is_empty() {
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
        }
        assert!(
            !events.is_empty(),
            "external change in recreated parent dir missed (watcher stranded)"
        );
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&moved);
    }

    /// Same-path re-arm (parent renamed away and recreated, here
    /// already holding a different external version) must carry the
    /// old watcher's known content over: a clean Save re-arms onto
    /// the recreated directory, and if the known bytes are dropped
    /// with the stranded watcher, the next dirty Save has nothing
    /// to compare against and silently overwrites the external
    /// version nobody was prompted about.
    #[cfg(unix)]
    #[test]
    fn file_watch_rearm_preserves_known_content_for_dirty_save() {
        let dir = std::env::temp_dir().join(format!("orw-rearm-known-{}", std::process::id()));
        let moved =
            std::env::temp_dir().join(format!("orw-rearm-known-moved-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&moved);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("macro.mcr");
        let path_str = path.to_string_lossy().into_owned();
        std::fs::write(&path, "DELAY : 1\n").unwrap();

        let mut state = AppState::new();
        assert!(matches!(
            state.open_file(Path::new(&path_str)),
            FileOutcome::Loaded { .. }
        ));
        let _ = state.take_file_watch_events();

        // Parent renamed away; a fresh directory recreated at the
        // same path already holds a different external version.
        // The stranded watcher never sees it.
        std::fs::rename(&dir, &moved).unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&path, "DELAY : 2\n").unwrap();

        // Clean Save: no write (the external version is preserved),
        // but it re-arms the watcher onto the recreated directory.
        state.save_file(Path::new(&path_str)).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "DELAY : 2\n");
        let _ = state.take_file_watch_events();

        // Edit and save: the external version was never prompted
        // about, so this Save must refuse like any other unseen
        // external change instead of clobbering it.
        for cmd in mcr::parse_multiline("DELAY : 5").unwrap() {
            state.collection_mut().add(cmd);
        }
        state.touch();
        assert!(state.dirty());
        assert!(
            state.save_file(Path::new(&path_str)).is_err(),
            "dirty save after re-arm clobbered unseen external change"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "DELAY : 2\n");
        assert!(state.dirty(), "refused save cleared dirty");
        assert!(
            !state.take_file_watch_events().is_empty(),
            "reload prompt for the external change was not queued"
        );
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&moved);
    }

    /// Opened through a symlink, then the link is retargeted to a
    /// different file: the reload prompt queues (alias watch), but
    /// answering No must still acknowledge the new target's bytes
    /// once the open-time canonicalisation cache has lapsed — the
    /// decline was keyed on the canonical target, which the
    /// retarget changed, so it was dropped entirely. The watcher
    /// must also move onto the new target: a later edit there (in
    /// another directory) prompts, and a dirty Save refuses to
    /// clobber it unseen instead of writing through the link.
    #[cfg(unix)]
    #[test]
    fn file_watch_symlink_retarget_decline_reprompts_and_guards_save() {
        let dir = std::env::temp_dir().join(format!("orw-retarget-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let one_dir = dir.join("one");
        let two_dir = dir.join("two");
        let link_dir = dir.join("links");
        for d in [&one_dir, &two_dir, &link_dir] {
            std::fs::create_dir_all(d).unwrap();
        }
        let one = one_dir.join("macro.mcr");
        let two = two_dir.join("macro.mcr");
        std::fs::write(&one, "DELAY : 1\n").unwrap();
        std::fs::write(&two, "DELAY : 2\n").unwrap();
        let link = link_dir.join("macro.mcr");
        std::os::unix::fs::symlink(&one, &link).unwrap();
        let link_str = link.to_string_lossy().into_owned();

        let mut state = AppState::new();
        assert!(matches!(
            state.open_file(Path::new(&link_str)),
            FileOutcome::Loaded { .. }
        ));
        let _ = state.take_file_watch_events();

        // Retarget the link at the second file; the prompt queues.
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&two, &link).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut events = Vec::new();
        while events.is_empty() && std::time::Instant::now() < deadline {
            events = state.take_file_watch_events();
            if events.is_empty() {
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
        }
        assert!(!events.is_empty(), "symlink retarget never queued a prompt");

        // The user answers No after the canon cache from the open
        // has lapsed, so the link now canonicalises to `two`.
        crate::file_watch::forget_canon_cache_for_test(&link);
        state.note_file_watch_declined(&link, b"DELAY : 2\n");
        let _ = state.take_file_watch_events();

        // A later edit to the new target itself must prompt: the
        // watcher has to follow the retarget, not stay on `one`.
        std::fs::write(&two, "DELAY : 3\n").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut events = Vec::new();
        while events.is_empty() && std::time::Instant::now() < deadline {
            events = state.take_file_watch_events();
            if events.is_empty() {
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
        }
        assert!(
            !events.is_empty(),
            "edit to the retargeted file never queued a prompt"
        );

        // Edit and save: DELAY 3 was never acknowledged (the
        // decline covered DELAY 2), so the Save refuses rather
        // than writing through the link over it.
        for cmd in mcr::parse_multiline("DELAY : 5").unwrap() {
            state.collection_mut().add(cmd);
        }
        state.touch();
        assert!(state.dirty());
        assert!(
            state.save_file(Path::new(&link_str)).is_err(),
            "dirty save after retarget+decline clobbered unseen change"
        );
        assert_eq!(std::fs::read_to_string(&two).unwrap(), "DELAY : 3\n");
        assert_eq!(std::fs::read_to_string(&one).unwrap(), "DELAY : 1\n");
        assert!(state.dirty(), "refused save cleared dirty");
        assert!(
            !state.take_file_watch_events().is_empty(),
            "reload prompt for the unseen change was not queued"
        );

        // Saving again, after the refusal surfaced it, writes
        // through the link to the new target only.
        state.save_file(Path::new(&link_str)).unwrap();
        assert_eq!(
            std::fs::read_to_string(&two).unwrap(),
            "DELAY : 1\nDELAY : 5\n"
        );
        assert_eq!(std::fs::read_to_string(&one).unwrap(), "DELAY : 1\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Retarget + clean Save (no prompt answered yet): the Save
    /// re-arms the watcher onto the new target, and that re-arm
    /// must carry the known loaded content over even though the
    /// canonical target changed — the opened path is the same.
    /// Dropping it left the next dirty Save with nothing to
    /// compare against, silently overwriting the new target.
    #[cfg(unix)]
    #[test]
    fn file_watch_symlink_retarget_clean_save_preserves_known_content() {
        let dir = std::env::temp_dir().join(format!("orw-retarget-clean-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let one_dir = dir.join("one");
        let two_dir = dir.join("two");
        let link_dir = dir.join("links");
        for d in [&one_dir, &two_dir, &link_dir] {
            std::fs::create_dir_all(d).unwrap();
        }
        let one = one_dir.join("macro.mcr");
        let two = two_dir.join("macro.mcr");
        std::fs::write(&one, "DELAY : 1\n").unwrap();
        std::fs::write(&two, "DELAY : 2\n").unwrap();
        let link = link_dir.join("macro.mcr");
        std::os::unix::fs::symlink(&one, &link).unwrap();
        let link_str = link.to_string_lossy().into_owned();

        let mut state = AppState::new();
        assert!(matches!(
            state.open_file(Path::new(&link_str)),
            FileOutcome::Loaded { .. }
        ));
        let _ = state.take_file_watch_events();

        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&two, &link).unwrap();
        crate::file_watch::forget_canon_cache_for_test(&link);

        // Clean Save: no write (the new target is preserved), but
        // it re-arms the watcher onto it.
        state.save_file(Path::new(&link_str)).unwrap();
        assert_eq!(std::fs::read_to_string(&two).unwrap(), "DELAY : 2\n");
        let _ = state.take_file_watch_events();

        // Edit and save: the retargeted content was never
        // acknowledged, so this Save must refuse.
        for cmd in mcr::parse_multiline("DELAY : 5").unwrap() {
            state.collection_mut().add(cmd);
        }
        state.touch();
        assert!(state.dirty());
        assert!(
            state.save_file(Path::new(&link_str)).is_err(),
            "dirty save after retarget re-arm clobbered unseen content"
        );
        assert_eq!(std::fs::read_to_string(&two).unwrap(), "DELAY : 2\n");
        assert!(state.dirty(), "refused save cleared dirty");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn adopt_recording_empty_still_marks_dirty() {
        let mut state = AppState::new();
        state.adopt_recording(Vec::new(), 0, String::new(), RecordMergeMode::Replace, 0);
        assert!(state.dirty());
        assert!(state.collection().is_empty());
    }

    #[test]
    fn record_replace_with_hide_confirmation_skips_prompt() {
        let mut state = state_with_commands(&["DELAY : 1"]);
        state.settings.hide_recording_confirmation = true;
        assert!(matches!(
            state.begin_record(RecordMergeMode::Replace),
            MenuOutcome::Record(RecordMergeMode::Replace)
        ));
        assert!(state.collection().is_empty());
    }

    // ---------- menu state ----------

    #[test]
    fn menu_state_reflects_collection_and_flags() {
        let state = AppState::new();
        let ms = state.menu_state();
        assert!(!ms.has_commands && !ms.undo_enabled && !ms.redo_enabled);
        assert_eq!(ms.file_path, "");
        assert!(ms.standard_toolbar_visible && ms.insert_toolbar_visible);

        let mut state = state_with_commands(&["ENDIF"]);
        state.is_admin = true;
        state.is_licensed = true;
        let _ = state.insert_command("ELSE"); // adds + undo log
        let ms = state.menu_state();
        assert!(ms.has_commands && ms.undo_enabled);
        assert!(ms.is_admin && ms.is_licensed);
        state.undo();
        let ms = state.menu_state();
        assert!(ms.redo_enabled);
    }

    #[test]
    fn navigate_key_matches_listview_semantics() {
        let mut state = state_with_commands(&[
            "DELAY : 1",
            "DELAY : 2",
            "DELAY : 3",
            "DELAY : 4",
            "DELAY : 5",
        ]);
        // Plain Down from nothing -> first row, selection collapses.
        state.navigate_key(1, 0, 3.0, 0);
        assert_eq!(state.current_index(), Some(0));
        assert_eq!(state.selection(), &[0]);
        // Plain Down again -> next row only.
        state.navigate_key(1, 0, 3.0, 0);
        assert_eq!(state.current_index(), Some(1));
        assert_eq!(state.selection(), &[1]);
        // PageDown jumps to the last visible row (top + page - 1).
        state.navigate_key(3, 0, 3.0, 0);
        assert_eq!(state.current_index(), Some(2));
        // Already on the last visible row -> one more page down.
        state.navigate_key(3, 0, 3.0, 0);
        assert_eq!(state.current_index(), Some(4));
        // Up clamps at 0.
        state.navigate_key(0, 0, 3.0, 0);
        assert_eq!(state.current_index(), Some(3));
        // Ctrl+Home moves focus only — selection stays.
        state.navigate_key(4, 1, 3.0, 0);
        assert_eq!(state.current_index(), Some(0));
        assert_eq!(state.selection(), &[3]);
        // Shift+End extends the range from the anchor (row 3) to the end.
        state.navigate_key(5, 2, 3.0, 0);
        assert_eq!(state.current_index(), Some(4));
        assert_eq!(state.selection(), &[3, 4]);
        // Shift+Home shrinks back to anchor..0.
        state.navigate_key(4, 2, 3.0, 0);
        assert_eq!(state.current_index(), Some(0));
        assert_eq!(state.selection(), &[0, 1, 2, 3]);
        // Empty list is a no-op.
        let mut empty = AppState::new();
        empty.navigate_key(1, 0, 3.0, 0);
        assert_eq!(empty.current_index(), None);
    }

    #[test]
    fn navigate_key_ctrl_shift_extends_like_shift() {
        // comctl32 LISTVIEW_KeySelection: Ctrl+Shift+nav extends the
        // selection from the anchor (Shift wins over Ctrl), it does NOT
        // move focus only like Ctrl+nav.
        let mut state = state_with_commands(&[
            "DELAY : 1",
            "DELAY : 2",
            "DELAY : 3",
            "DELAY : 4",
            "DELAY : 5",
        ]);
        // Focus row 1, selection collapsed, anchor on row 1.
        state.navigate_key(1, 0, 3.0, 0);
        state.navigate_key(1, 0, 3.0, 0);
        assert_eq!(state.current_index(), Some(1));
        assert_eq!(state.selection(), &[1]);
        // Ctrl+Shift+Down extends anchor..=2.
        state.navigate_key(1, 3, 3.0, 0);
        assert_eq!(state.current_index(), Some(2));
        assert_eq!(state.selection(), &[1, 2]);
        // Ctrl+Shift+End extends anchor..=last.
        state.navigate_key(5, 3, 3.0, 0);
        assert_eq!(state.current_index(), Some(4));
        assert_eq!(state.selection(), &[1, 2, 3, 4]);
        // Ctrl+Shift+Home extends anchor..=0 (shrinks back past anchor).
        state.navigate_key(4, 3, 3.0, 0);
        assert_eq!(state.current_index(), Some(0));
        assert_eq!(state.selection(), &[0, 1]);
        // Plain Ctrl+Down still moves focus only (regression guard for
        // the Shift-first reorder above).
        state.navigate_key(1, 1, 3.0, 0);
        assert_eq!(state.current_index(), Some(1));
        assert_eq!(state.selection(), &[0, 1]);
    }

    #[test]
    fn navigate_key_pageup_pagedown_anchor_on_top_visible_row() {
        // Wine comctl32 LISTVIEW_KeySelection: PageUp/PageDown anchor
        // on `topidx` (first visible row), not the focused row.
        // 10 rows, page = 3 visible rows, scrolled so rows 4..=6 show.
        let mut state = state_with_commands(&[
            "DELAY : 1",
            "DELAY : 2",
            "DELAY : 3",
            "DELAY : 4",
            "DELAY : 5",
            "DELAY : 6",
            "DELAY : 7",
            "DELAY : 8",
            "DELAY : 9",
            "DELAY : 10",
        ]);
        state.set_current_index(Some(5));
        state.set_selection(&[5]);
        // PageUp with focus inside the page -> jump to topidx (4).
        state.navigate_key(2, 0, 3.0, 4);
        assert_eq!(state.current_index(), Some(4));
        // Focus == topidx -> one page above it: 4 - 3 + 1 = 2.
        state.navigate_key(2, 0, 3.0, 4);
        assert_eq!(state.current_index(), Some(2));
        // PageDown -> topidx + cnt - 1 = 6.
        state.navigate_key(3, 0, 3.0, 4);
        assert_eq!(state.current_index(), Some(6));
        // Focus on the last visible row -> one more page: 6 + 3 - 1 = 8.
        state.navigate_key(3, 0, 3.0, 4);
        assert_eq!(state.current_index(), Some(8));
        // EnsureVisible scrolled the list: rows 6..=8 are now visible,
        // so topidx=6 and the focus sits on the last visible row ->
        // 8 + 3 - 1 = 10, clamped to the last row.
        state.navigate_key(3, 0, 3.0, 6);
        assert_eq!(state.current_index(), Some(9));
    }

    #[test]
    fn space_key_matches_listview_selection_semantics() {
        let mut state = state_with_commands(&[
            "DELAY : 1",
            "DELAY : 2",
            "DELAY : 3",
            "DELAY : 4",
            "DELAY : 5",
        ]);
        // Nothing focused -> no-op.
        state.space_key(0);
        assert!(state.selection().is_empty());
        assert_eq!(state.current_index(), None);

        // Focus row 2 with a wide selection, then plain Space collapses.
        state.set_current_index(Some(2));
        state.set_selection(&[0, 1, 3]);
        state.space_key(0);
        assert_eq!(state.selection(), &[2]);

        // Ctrl+Space on an unselected focused row adds it (sorted) and
        // moves the anchor; again deselects it.
        state.set_current_index(Some(4));
        state.set_selection(&[0, 2]);
        state.space_key(1);
        assert_eq!(state.selection(), &[0, 2, 4]);
        state.space_key(1);
        assert_eq!(state.selection(), &[0, 2]);

        // Ctrl+Space on an already-selected focused row removes it.
        state.set_current_index(Some(0));
        state.space_key(1);
        assert_eq!(state.selection(), &[2]);

        // Shift+Space range-selects anchor..=focused; Shift wins over
        // Ctrl (mods=3 behaves like Shift).
        state.set_current_index(Some(3));
        state.set_selection(&[1]);
        state.selection_anchor = Some(1);
        state.space_key(2);
        assert_eq!(state.selection(), &[1, 2, 3]);
        // Anchor stays 1: Shift+Ctrl+Space back to row 0 gives 0..=1.
        state.set_current_index(Some(0));
        state.space_key(3);
        assert_eq!(state.selection(), &[0, 1]);
    }

    #[test]
    fn type_ahead_jumps_to_matching_command_name() {
        fn fixture() -> AppState {
            state_with_commands(&[
                "DELAY : 1",       // 0
                "PASTE",           // 1
                "DELAY : 2",       // 2
                "CLEAR CLIPBOARD", // 3
            ])
        }
        // 'p' -> PASTE at index 1.
        let mut s = fixture();
        assert!(s.type_ahead("p"));
        assert_eq!(s.current_index(), Some(1));
        assert_eq!(s.selection(), &[1]);
        // 'c' -> CLEAR CLIPBOARD at index 3.
        let mut s = fixture();
        assert!(s.type_ahead("c"));
        assert_eq!(s.current_index(), Some(3));
        // 'd' with nothing focused -> first DELAY (index 0); a
        // repeated 'd' restarts the buffer and cycles to index 2.
        let mut s = fixture();
        assert!(s.type_ahead("d"));
        assert_eq!(s.current_index(), Some(0));
        assert!(s.type_ahead("d"));
        assert_eq!(s.current_index(), Some(2));
        // Printable-but-unmatched still consumes the key.
        let mut s = fixture();
        assert!(s.type_ahead("z"));
        assert_eq!(s.current_index(), None);
        // Named-key text (PUA) is not printable -> rejected, no move.
        let mut s = fixture();
        assert!(!s.type_ahead("\u{f700}"));
        assert_eq!(s.current_index(), None);
    }

    // ---------- misc outcomes ----------

    #[test]
    fn guarded_outcomes_match_csharp() {
        // Schedule/bind-hotkeys/notepad guards.
        let mut state = AppState::new();
        assert!(matches!(
            state.menu_action("tools.schedule"),
            MenuOutcome::Notify(_)
        )); // untitled
        let mut state = state_with_commands(&["DELAY : 1"]);
        state.file_path = Some(PathBuf::from("/tmp/x.mcr"));
        state.touch();
        assert!(matches!(
            state.menu_action("tools.schedule"),
            MenuOutcome::Notify(_)
        )); // dirty
        assert!(matches!(
            state.menu_action("edit.in-notepad"),
            MenuOutcome::Notify(_)
        ));
        let _ = state.save_file(Path::new("/tmp/x.mcr"));
        match state.edit_in_notepad() {
            MenuOutcome::OpenExternal(p) => assert_eq!(p, PathBuf::from("/tmp/x.mcr")),
            _ => panic!("expected OpenExternal"),
        }
        // URLs.
        assert!(matches!(
            state.menu_action("help.contents"),
            MenuOutcome::OpenUrl(_)
        ));
        // check-updates flips the setting.
        let _ = state.menu_action("help.check-updates");
        assert!(state.settings().check_for_updates);
        // bulk/calc with empty selection are silent/Handled.
        state.select_none();
        assert!(matches!(
            state.menu_action("edit.bulk-delays"),
            MenuOutcome::Handled
        ));
        assert!(matches!(
            state.menu_action("edit.calc-duration"),
            MenuOutcome::Notify(_)
        ));
    }

    #[test]
    fn restart_admin_refuses_while_dirty() {
        // The elevated relaunch exits this instance without a dirty
        // prompt and reopens the on-disk file — dispatching it with
        // unsaved changes would silently discard them.
        let mut state = state_with_commands(&["DELAY : 1"]);
        state.file_path = Some(PathBuf::from("/tmp/x.mcr"));
        state.touch();
        assert!(matches!(
            state.menu_action("tools.restart-admin"),
            MenuOutcome::Notify(_)
        ));
        // Clean document relaunches as before.
        state.dirty = false;
        assert!(matches!(
            state.menu_action("tools.restart-admin"),
            MenuOutcome::RestartAsAdmin
        ));
    }

    #[test]
    fn on_selection_changed_click_semantics() {
        let mut state = state_with_commands(&["ENDIF", "ELSE", "DELAY : 1"]);
        state.on_selection_changed(1, false, false);
        assert_eq!(state.selection(), &[1]);
        state.on_selection_changed(2, true, false);
        assert_eq!(state.selection(), &[1, 2]);
        state.on_selection_changed(0, false, true);
        // shift from anchor=2 -> range 0..=2? anchor was last click (2).
        assert_eq!(state.selection(), &[0, 1, 2]);
    }

    #[test]
    fn marquee_selection_plain_additive_and_escape_restore() {
        // comctl32 ListView marquee (drag from empty client area):
        // plain replaces the selection with the intersected range,
        // Ctrl adds to the pre-drag selection, Escape restores it.
        let mut state =
            state_with_commands(&["ENDIF", "ELSE", "DELAY : 1", "DELAY : 2", "DELAY : 3"]);
        state.on_selection_changed(0, false, false);
        // Plain empty-area press: snapshot, then the -1 sentinel clears.
        state.on_marquee_started();
        state.on_selection_changed(usize::MAX, false, false);
        assert!(state.selection().is_empty());
        state.on_marquee_changed(2, 4, false);
        assert_eq!(state.selection(), &[2, 3, 4]);
        assert_eq!(state.current_index(), Some(2));
        // Dragging back below the last row empties the range again.
        state.on_marquee_changed(-1, -1, false);
        assert!(state.selection().is_empty());
        assert_eq!(state.current_index(), None);
        state.on_marquee_finished();

        // Ctrl marquee unions with the pre-drag selection.
        state.on_selection_changed(0, false, false);
        state.on_marquee_started();
        state.on_marquee_changed(3, 4, true);
        assert_eq!(state.selection(), &[0, 3, 4]);
        state.on_marquee_finished();

        // Escape mid-marquee restores selection/anchor/current.
        state.on_selection_changed(1, false, false);
        state.on_marquee_started();
        state.on_selection_changed(usize::MAX, false, false);
        state.on_marquee_changed(3, 4, false);
        assert_eq!(state.selection(), &[3, 4]);
        state.on_marquee_cancelled();
        assert_eq!(state.selection(), &[1]);
        assert_eq!(state.current_index(), Some(1));

        // Additive (Ctrl/Shift) rectangle shrinking back to empty
        // returns to exactly the snapshot, anchor/current included;
        // growing again re-unions from that same snapshot.
        state.on_selection_changed(1, false, false);
        state.on_marquee_started();
        state.on_marquee_changed(3, 4, true);
        assert_eq!(state.selection(), &[1, 3, 4]);
        assert_eq!(state.current_index(), Some(3));
        state.on_marquee_changed(-1, -1, true);
        assert_eq!(state.selection(), &[1]);
        assert_eq!(state.current_index(), Some(1));
        state.on_marquee_changed(0, 0, true);
        assert_eq!(state.selection(), &[0, 1]);
        state.on_marquee_finished();
        // After release the snapshot is gone: a stray changed/cancel
        // event must not resurrect or alter the kept selection.
        state.on_marquee_changed(2, 4, false);
        assert_eq!(state.selection(), &[0, 1]);
        state.on_marquee_cancelled();
        assert_eq!(state.selection(), &[0, 1]);
    }

    #[test]
    fn marquee_modifier_toggled_mid_drag_reselects_from_snapshot() {
        // The Slint side samples Ctrl/Shift live during the drag and
        // re-reports the SAME range when the modifier flips, so the
        // selection must recompute from the pre-drag snapshot in both
        // directions — pressing Ctrl mid-drag restores the union,
        // releasing it mid-drag drops back to plain replace.
        let mut state =
            state_with_commands(&["ENDIF", "ELSE", "DELAY : 1", "DELAY : 2", "DELAY : 3"]);
        state.on_selection_changed(0, false, false);
        // Plain press: snapshot, sentinel clears, plain drag replaces.
        state.on_marquee_started();
        state.on_selection_changed(usize::MAX, false, false);
        state.on_marquee_changed(2, 3, false);
        assert_eq!(state.selection(), &[2, 3]);
        // Ctrl pressed mid-drag, rectangle unmoved: union with snapshot.
        state.on_marquee_changed(2, 3, true);
        assert_eq!(state.selection(), &[0, 2, 3]);
        // Ctrl released again mid-drag: back to plain replace.
        state.on_marquee_changed(2, 3, false);
        assert_eq!(state.selection(), &[2, 3]);
        state.on_marquee_finished();

        // Opposite order: Ctrl at mouse-down, released mid-drag.
        state.on_selection_changed(1, false, false);
        state.on_marquee_started();
        state.on_marquee_changed(3, 4, true);
        assert_eq!(state.selection(), &[1, 3, 4]);
        state.on_marquee_changed(3, 4, false);
        assert_eq!(state.selection(), &[3, 4]);
        // Re-pressing Ctrl over an empty rectangle restores exactly
        // the snapshot (anchor/current included).
        state.on_marquee_changed(-1, -1, true);
        assert_eq!(state.selection(), &[1]);
        assert_eq!(state.current_index(), Some(1));
        state.on_marquee_finished();
    }

    #[test]
    fn verbatim_insert_ids_cover_pause_menu() {
        for id in ["BREAKPOINT", "PAUSE PLAYBACK"] {
            let mut state = AppState::new();
            assert!(matches!(state.insert_command(id), MenuOutcome::Handled));
            assert_eq!(state.collection().len(), 1);
        }
    }

    #[test]
    fn chord_action_matches_configured_hotkeys() {
        let mut state = AppState::new();
        // Defaults: Record=Ctrl+R(82), Play/Pause=Ctrl+P(80), Step=Ctrl+Alt+F10(121).
        assert_eq!(
            state.chord_action("r", true, false, false, false),
            Some("actions.record")
        );
        assert_eq!(
            state.chord_action("p", true, false, false, false),
            Some("actions.play")
        );
        assert_eq!(
            state.chord_action("F10", true, true, false, false),
            Some("actions.play.step")
        );
        // Wrong modifiers / unmapped / modifier-only -> no match.
        assert_eq!(state.chord_action("r", false, false, false, false), None);
        assert_eq!(state.chord_action("r", true, true, false, false), None);
        assert_eq!(state.chord_action("Shift", false, false, true, false), None);
        assert_eq!(
            state.chord_action("UnmappedKey", true, false, false, false),
            None
        );
        // vk=0 (unassigned) never matches.
        state.settings.record_key = 0;
        assert_eq!(state.chord_action("r", true, false, false, false), None);
    }

    #[test]
    fn chord_action_matches_alias_vk_spelling() {
        // A stored chord can carry the Print spelling (VK 42) of
        // the PrintScreen key — it passes the settings load
        // sanitize untouched and global registration arms the
        // canonical Snapshot code (44), which is also what a
        // PrintScreen press reports. The focused-window fallback
        // compared VKs exactly, so this configured hotkey was
        // dead in the main window whenever global registration
        // had failed, even though Settings shows it bound.
        // Stray modifier bits above the four defined flags are
        // likewise not part of the effective chord.
        let mut state = AppState::new();
        state.settings.record_key = 42; // Print
        state.settings.record_key_mod = HotkeyModifiers(0x4000 | 2); // Ctrl + stray bit
        assert_eq!(
            state.chord_action("\u{f731}", true, false, false, false),
            Some("actions.record")
        );
        // The canonical spelling keeps matching, and a different
        // modifier set still does not.
        state.settings.record_key = 44; // Snapshot / PrintScreen
        state.settings.record_key_mod = HotkeyModifiers::CONTROL;
        assert_eq!(
            state.chord_action("\u{f731}", true, false, false, false),
            Some("actions.record")
        );
        assert_eq!(
            state.chord_action("\u{f731}", false, false, false, false),
            None
        );
    }

    #[test]
    fn chord_action_matches_numpad_vk_spellings() {
        // A stored chord can carry a numpad VK (96-111): it passes
        // the settings load sanitize untouched and global
        // registration arms the numpad key, but the focused-window
        // fallback only sees `event.text`, and a numpad press
        // delivers the same character as its top-row counterpart
        // ('1', '*', '+', ...), which `vk_for_text` maps to the
        // top-row VK. The configured hotkey was therefore dead in
        // the main window whenever global registration had failed,
        // even though Settings shows it bound.
        let mut state = AppState::new();
        state.settings.record_key_mod = HotkeyModifiers::CONTROL;
        for (stored, text) in [
            (96, "0"),  // NumPad0
            (97, "1"),  // NumPad1
            (105, "9"), // NumPad9
            (106, "*"), // Multiply (no Shift: only the numpad sends this)
            (107, "+"), // Add
            (109, "-"), // Subtract
            (110, "."), // Decimal
            (111, "/"), // Divide
        ] {
            state.settings.record_key = stored;
            assert_eq!(
                state.chord_action(text, true, false, false, false),
                Some("actions.record"),
                "stored VK {stored} press {text:?}"
            );
            // A different modifier set still does not match.
            assert_eq!(state.chord_action(text, false, false, false, false), None);
        }
        // A different digit does not match.
        state.settings.record_key = 97; // NumPad1
        assert_eq!(state.chord_action("2", true, false, false, false), None);
        // Exact top-row binding wins over a numpad alias on an
        // earlier action: the two are distinct chords globally, so
        // when both are bound the press must keep firing the
        // exact one it fired before alias matching existed.
        state.settings.pause_play_key = 49; // D1
        state.settings.pause_play_key_mod = HotkeyModifiers::CONTROL;
        assert_eq!(
            state.chord_action("1", true, false, false, false),
            Some("actions.play")
        );
    }

    // ---------- wave-22 regressions: pending-dialog row drift ----------

    /// `replace_command` must resolve a pending INSERT dialog's command
    /// via live `index_of_command` (Arc identity), not the stale
    /// dialog-open index — rows can shift under the modeless dialog
    /// (record merge, collection edits). Here a row is inserted BEFORE
    /// the pending row, so the dialog-open index points at an innocent
    /// command; the replacement must land on the pending Arc's live
    /// position and `finish_insert` must serialize/select the EDITED
    /// command.
    #[test]
    fn replace_command_resolves_pending_insert_live_index() {
        let mut state = state_with_commands(&["DELAY : 1", "DELAY : 2", "DELAY : 3"]);
        // No focus -> the insert appends at index 3.
        assert!(matches!(
            state.insert_command("DelayCommand"),
            MenuOutcome::ShowEditDialog { .. }
        ));
        assert_eq!(state.collection().len(), 4);

        // Shift every row down: the pending command moves 3 -> 4 while
        // the dialog-open index stays 3.
        let shift = mcr::parse_multiline("COMMENT : shift").unwrap().remove(0);
        state.collection_mut().insert_at(0, shift);

        // Pass the STALE dialog-open index — the fix must ignore it for
        // PendingDialog::Insert and use the pending Arc's live index.
        let replacement = mcr::parse_multiline("COMMENT : edited").unwrap().remove(0);
        state.replace_command(3, replacement.clone());

        // Row 3 is still the untouched "DELAY : 3"; row 4 (the pending
        // command's live position) now holds the replacement.
        let row3 = state.collection().get(3).unwrap().lock().unwrap().to_line();
        let row4 = state.collection().get(4).unwrap().lock().unwrap().to_line();
        assert!(!row3.contains("edited"), "row3 = {row3}");
        assert!(row4.contains("edited"), "row4 = {row4}");

        // confirm_dialog -> finish_insert resolves the SYNCED pending
        // command: selects its live index (4) and logs an AddCommands
        // undo entry whose payload is the EDITED command, not the
        // stale pre-edit Arc.
        assert!(matches!(state.confirm_dialog(), MenuOutcome::Handled));
        assert_eq!(state.selection(), &[4]);
        let expected = AppState::serialize_commands(std::slice::from_ref(&replacement));
        let last = state.undo_engine().actions.last().unwrap();
        assert_eq!(last.kind, UndoActionKind::AddCommands);
        assert_eq!(last.commands_str, expected);
        assert!(last.commands_str.contains("edited"));
    }

    /// Replace-merge case: a record `Replace`/`adopt_recording` clears
    /// the collection, so the pending INSERT Arc is gone entirely.
    /// `replace_command` must skip the collection write (the passed
    /// index may name a live, innocent row) but STILL sync
    /// `pending_command`, so confirm resolves the edited command
    /// and can tell its row is gone.
    #[test]
    fn replace_command_with_pending_arc_removed_skips_write_but_syncs() {
        let mut state = state_with_commands(&["DELAY : 1"]);
        assert!(matches!(
            state.insert_command("DelayCommand"),
            MenuOutcome::ShowEditDialog { .. }
        ));
        assert_eq!(state.collection().len(), 2);

        // Simulate a Replace-mode record merge: the whole collection is
        // rebuilt, so the pending INSERT Arc is no longer present.
        let merged = mcr::parse_multiline("DELAY : 9").unwrap();
        state.adopt_recording(
            merged,
            0,
            "DELAY : 9\n".to_string(),
            RecordMergeMode::Replace,
            1,
        );
        assert_eq!(names(&state), vec!["DELAY"]);

        // Index 0 names a LIVE row — a positional write would corrupt
        // it. With the pending Arc absent, replace_command must skip
        // the collection write entirely.
        let replacement = mcr::parse_multiline("COMMENT : edited").unwrap().remove(0);
        state.replace_command(0, replacement.clone());
        assert_eq!(names(&state), vec!["DELAY"]);
        let row0 = state.collection().get(0).unwrap().lock().unwrap().to_line();
        assert!(!row0.contains("edited"), "row0 = {row0}");

        // confirm_dialog still runs finish_insert: the command isn't in
        // the collection so selection is untouched, and no undo
        // entry is logged for a row this document never gained —
        // the recording's entry stays the newest (and only) one.
        state.set_selection(&[0]);
        assert!(matches!(state.confirm_dialog(), MenuOutcome::Handled));
        assert_eq!(state.selection(), &[0]);
        let actions = &state.undo_engine().actions;
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0].kind, UndoActionKind::AddCommands);
        assert_eq!(actions[0].commands_str, "DELAY : 9\n");
    }

    /// Confirming an insert whose row already left the document
    /// (a record-replace merge ran while the dialog was open)
    /// inserts nothing, so it must log no undo entry either: a
    /// phantom `AddCommands` entry made the next Ctrl+Z a no-op
    /// that consumed the recording's undo step, and Ctrl+Y then
    /// resurrected the orphaned insert row into the recorded
    /// document. Undo/redo after the confirm must walk the
    /// recording entry only.
    #[test]
    fn insert_confirm_after_row_left_document_logs_no_phantom_undo() {
        let mut state = state_with_commands(&["DELAY : 1"]);
        assert!(matches!(
            state.insert_command("DelayCommand"),
            MenuOutcome::ShowEditDialog { .. }
        ));
        let merged = mcr::parse_multiline("DELAY : 9").unwrap();
        state.adopt_recording(
            merged,
            0,
            "DELAY : 9\n".to_string(),
            RecordMergeMode::Replace,
            1,
        );
        let replacement = mcr::parse_multiline("COMMENT : edited").unwrap().remove(0);
        state.replace_command(0, replacement);
        assert!(matches!(state.confirm_dialog(), MenuOutcome::Handled));
        assert_eq!(state.collection().to_lines(), "DELAY : 9\n");

        // The only undoable step is the recording itself.
        assert!(state.undo(), "undo removes the recorded row");
        assert_eq!(
            state.collection().to_lines(),
            "",
            "undo must not be consumed by a phantom insert entry"
        );
        assert!(state.redo(), "redo restores the recorded row");
        assert_eq!(
            state.collection().to_lines(),
            "DELAY : 9\n",
            "redo must not resurrect the orphaned insert row"
        );
        assert!(!state.undo_engine().redo_enabled());
    }

    /// Mirror of the pending-INSERT live-index rule for a pending EDIT
    /// dialog: rows can shift under the modeless dialog (record merge
    /// via the global hotkey), so `replace_command` must land on the
    /// edited command's live position — a positional write at the
    /// dialog-open index overwrites an innocent neighbour and leaves
    /// the row the user actually edited unchanged.
    #[test]
    fn replace_command_resolves_pending_edit_live_index() {
        let mut state = state_with_commands(&["DELAY : 1", "DELAY : 2", "DELAY : 3"]);
        state.set_selection(&[1]);
        assert!(matches!(
            state.edit_command(1),
            MenuOutcome::ShowEditDialog { index: 1, .. }
        ));

        // Shift every row down: the edited command moves 1 -> 2 while
        // the dialog-open index stays 1 (now the innocent DELAY : 1).
        let shift = mcr::parse_multiline("COMMENT : shift").unwrap().remove(0);
        state.collection_mut().insert_at(0, shift);

        let replacement = mcr::parse_multiline("COMMENT : edited").unwrap().remove(0);
        state.replace_command(1, replacement);

        assert_eq!(
            state.collection().to_lines(),
            "COMMENT : shift\nDELAY : 1\nCOMMENT : edited\nDELAY : 3\n"
        );
        // Confirm selects the edited row at its live index.
        assert!(matches!(state.confirm_dialog(), MenuOutcome::Handled));
        assert_eq!(state.selection(), &[2]);
        assert_eq!(state.current_index(), Some(2));
    }

    /// Replace-merge case for a pending EDIT dialog: the edited Arc is
    /// gone entirely, so `replace_command` must skip the collection
    /// write (the dialog-open index names a live, innocent recorded
    /// row) and confirm must leave the selection untouched instead of
    /// collapsing it onto that row.
    #[test]
    fn replace_command_with_pending_edit_arc_removed_skips_write() {
        let mut state = state_with_commands(&["DELAY : 1", "DELAY : 2"]);
        state.set_selection(&[1]);
        assert!(matches!(
            state.edit_command(1),
            MenuOutcome::ShowEditDialog { index: 1, .. }
        ));

        let merged = mcr::parse_multiline("DELAY : 8\nDELAY : 9").unwrap();
        state.adopt_recording(
            merged,
            0,
            "DELAY : 8\nDELAY : 9\n".to_string(),
            RecordMergeMode::Replace,
            2,
        );
        state.set_selection(&[0]);
        state.set_current_index(Some(0));

        let replacement = mcr::parse_multiline("COMMENT : edited").unwrap().remove(0);
        state.replace_command(1, replacement);
        assert_eq!(
            state.collection().to_lines(),
            "DELAY : 8\nDELAY : 9\n",
            "recorded rows must survive the orphaned edit OK"
        );

        assert!(matches!(state.confirm_dialog(), MenuOutcome::Handled));
        assert_eq!(state.selection(), &[0]);
        assert_eq!(state.current_index(), Some(0));
        assert!(state.dirty(), "the recording merge stays unsaved");
    }

    // ---------- wave-22 regressions: pending-dialog play guards ----------

    /// While an edit/insert dialog is pending (`ShowDialog` disables
    /// the owner window), every play entry point and `find` must
    /// early-return — no `Play`/`PlayStep` outcome, no
    /// `number_of_playbacks` mutation, no selection change.
    #[test]
    fn play_paths_and_find_noop_while_dialog_pending() {
        let mut state = state_with_commands(&["DELAY : 1", "DELAY : 2"]);
        state.set_selection(&[0]);
        state.settings.number_of_playbacks = 4;
        assert!(matches!(
            state.insert_command("DelayCommand"),
            MenuOutcome::ShowEditDialog { .. }
        ));

        for outcome in [
            state.play_all(),
            state.play_selection(),
            state.play_from_cursor(),
            state.play_to_cursor(),
            state.play_step(),
            state.play_then_record(),
        ] {
            assert!(
                matches!(outcome, MenuOutcome::Handled),
                "expected Handled while dialog pending"
            );
        }
        // play_x_times must not stash/overwrite number_of_playbacks.
        assert!(matches!(state.play_x_times(9), MenuOutcome::Handled));
        assert_eq!(state.settings.number_of_playbacks, 4);
        // find must not touch the selection.
        assert_eq!(state.find("DELAY"), None);
        assert_eq!(state.selection(), &[0]);
        // The pending dialog itself is untouched.
        assert!(state.pending_dialog.is_some());
    }

    // ---------- wave-23 regressions: transport-live + modal coverage ----------

    /// `transport_live` is the synchronous latch `begin_record`/
    /// `play_*` set before the shell tick re-derives it; C# hides +
    /// disables the owner for the WHOLE transport so EVERY play entry
    /// point, EVERY collection mutation and every menu action (except
    /// the programmatic `/sched` exemption) is unreachable. The direct
    /// (non-dispatch) mutators guard themselves for the sub-tick window
    /// where the Slint list is still clickable.
    #[test]
    fn transport_live_blocks_every_play_and_mutation_path() {
        let mut state = state_with_commands(&["DELAY : 1", "DELAY : 2", "DELAY : 3"]);
        state.set_selection(&[0, 1]);
        state.settings.number_of_playbacks = 4;
        state.set_clipboard_text("COMMENT : pasted\n".to_string());
        state.set_transport_live(true);

        // Every play entry point is a silent no-op Handled.
        for outcome in [
            state.play_all(),
            state.play_selection(),
            state.play_from_cursor(),
            state.play_to_cursor(),
            state.play_step(),
            state.play_x_times(9),
            state.play_then_record(),
        ] {
            assert!(matches!(outcome, MenuOutcome::Handled));
        }
        // play_x_times must not stash/overwrite number_of_playbacks.
        assert_eq!(state.settings.number_of_playbacks, 4);

        // Non-dispatch mutators: all no-op, collection untouched.
        state.delete_selected(false);
        assert_eq!(names(&state), vec!["DELAY", "DELAY", "DELAY"]);
        assert!(matches!(state.move_selected(-1), MenuOutcome::Unhandled));
        assert!(matches!(state.paste(), MenuOutcome::Unhandled));
        assert!(matches!(
            state.insert_command("ENDIF"),
            MenuOutcome::Unhandled
        ));
        assert!(matches!(state.edit_command(0), MenuOutcome::Unhandled));
        state.reorder_drag(2, true);
        assert_eq!(names(&state), vec!["DELAY", "DELAY", "DELAY"]);
        // Bulk-edit apply callbacks (prompt opened before transport
        // started) must not mutate rows mid-playback either.
        state.bulk_set_delays(DelayResetMode::All, 99);
        state.bulk_shift_coords(true, 7);
        assert_eq!(
            state.collection().to_lines(),
            "DELAY : 1\nDELAY : 2\nDELAY : 3\n"
        );
        // begin_record can't even raise the overwrite confirm.
        assert!(matches!(
            state.begin_record(RecordMergeMode::Replace),
            MenuOutcome::Handled
        ));
        assert_eq!(names(&state), vec!["DELAY", "DELAY", "DELAY"]);
        assert!(state.pending_dialog.is_none());
        assert_eq!(state.selection(), &[0, 1]);

        // Menu dispatch refuses everything except the `/sched`
        // exemption (`MainForm_Shown` invokes it programmatically).
        assert!(matches!(
            state.menu_action("actions.play"),
            MenuOutcome::Unhandled
        ));
        assert!(matches!(
            state.menu_action("edit.paste"),
            MenuOutcome::Unhandled
        ));
        // tools.schedule still dispatches: dirty -> the specified
        // "Cannot schedule" Notify, not Unhandled.
        assert!(matches!(
            state.menu_action("tools.schedule"),
            MenuOutcome::Notify(_)
        ));
        // Toolbar paths are guarded too.
        assert!(matches!(
            state.toolbar_action("play"),
            MenuOutcome::Unhandled
        ));
        assert!(matches!(
            state.toolbar_menu_action("play.step"),
            MenuOutcome::Unhandled
        ));
    }

    /// `File.Exists` returns false for a directory, so `LoadFile` on
    /// a directory path is a silent no-op -> `FileOutcome::NotFound`
    /// (the `metadata` probe's `is_dir` arm).
    #[test]
    fn open_file_directory_is_not_found() {
        let dir = std::env::temp_dir().join(format!("orr-ef-dir-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let mut state = AppState::new();
        assert!(matches!(
            state.open_file(&dir),
            FileOutcome::NotFound
        ));
        assert!(state.collection().is_empty());
        // import_file shares the same probe.
        let mut state2 = state_with_commands(&["DELAY : 1"]);
        assert!(matches!(
            state2.import_file(&dir),
            FileOutcome::NotFound
        ));
        assert_eq!(names(&state2), vec!["DELAY"]);
        let _ = fs::remove_dir_all(&dir);
    }

    /// `modal_dialogs_reset` is the shell's teardown path (window
    /// close / state drop) — after it, the nested-modal count is zero
    /// and `pending_dialog_blocks` is clear even with two opens.
    #[test]
    fn modal_dialogs_reset_zeroes_count() {
        let mut state = AppState::new();
        assert!(!state.pending_dialog_blocks());
        state.modal_dialog_opened();
        state.modal_dialog_opened();
        assert!(state.pending_dialog_blocks());
        state.modal_dialogs_reset();
        assert!(!state.pending_dialog_blocks());
        // Menu dispatch works again.
        assert!(matches!(
            state.menu_action("file.new"),
            MenuOutcome::Handled
        ));
    }
    #[test]
    fn command_list_ops_keep_selection_dirty_and_undo_invariants() {
        // Deterministic xorshift walk over list ops: selection stays
        // sorted/in-range, dirty tracks saved content, and undo/redo
        // round-trips restore the exact lines.
        let mut seed: u64 = 0x9e3779b97f4a7c15;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for trial in 0..60 {
            let mut state = state_with_commands(&[
                "IF MESSAGE : q",
                "COMMENT : a",
                "DELAY : 10",
                "ELSE",
                "COMMENT : b",
                "ENDIF",
                "REPEAT : 2",
                "DELAY : 20",
                "ENDREPEAT",
                "COMMENT : tail",
                "Mouse : 10 : 20 : Move : 0 : 0 : 0",
            ]);
            let mut history: Vec<String> = Vec::new();
            for step in 0..120 {
                let len = state.collection().len();
                let op = rnd() % 20;
                history.push(format!("t{trial} s{step} op{op} len{len} sel{:?} cur{:?} lines{:?}",
                    state.selection(), state.current_index(), state.collection().to_lines()));
                match op {
                    0 => { // random selection
                        let mut sel = Vec::new();
                        for i in 0..len { if rnd() % 3 == 0 { sel.push(i); } }
                        state.set_selection(&sel);
                        state.selection_anchor = sel.first().copied();
                        state.set_current_index(sel.first().copied());
                    }
                    1 => state.delete_selected(false),
                    2 => {
                        state.cut();
                    }
                    3 => { state.copy(); }
                    4 => { state.paste(); }
                    5 => { let _ = state.move_selected(if rnd() % 2 == 0 { -1 } else { 1 }); }
                    6 => {
                        let row = (rnd() % (len as u64 + 2)) as i32 - 1;
                        state.reorder_drag(row, rnd() % 2 == 0);
                    }
                    7 => { state.undo(); }
                    8 => { state.redo(); }
                    9 => { let _ = state.insert_command(if rnd() % 2 == 0 { "ELSE" } else { "BREAKPOINT" }); }
                    10 => state.select_all(),
                    11 => state.invert_selection(),
                    12 => state.bulk_set_delays(DelayResetMode::All, (rnd() % 50) as i32),
                    13 => state.select_none(),
                    14 => {
                        state.set_clipboard_text("COMMENT : pasted\nDELAY : 7\nENDIF\n");
                        state.paste();
                    }
                    15 => {
                        if len > 0 {
                            let i = (rnd() % len as u64) as usize;
                            state.on_selection_changed(i, rnd() % 2 == 0, rnd() % 2 == 0);
                        }
                    }
                    16 => state.navigate_key((rnd() % 6) as i32, (rnd() % 4) as i32, 5.0, 0),
                    17 => state.space_key((rnd() % 4) as i32),
                    18 => state.bulk_shift_coords(rnd() % 2 == 0, (rnd() % 21) as i32 - 10),
                    _ => {
                        state.on_marquee_started();
                        let a = (rnd() % (len as u64 + 2)) as i32 - 1;
                        let b = (rnd() % (len as u64 + 2)) as i32 - 1;
                        state.on_marquee_changed(a.min(b), a.max(b), rnd() % 2 == 0);
                        if rnd() % 2 == 0 { state.on_marquee_finished(); } else { state.on_marquee_cancelled(); }
                    }
                }
                // Invariants.
                let len = state.collection().len();
                let sel = state.selection();
                assert!(sel.windows(2).all(|w| w[0] < w[1]), "sel sorted dedup {sel:?}\n{}", history.join("\n"));
                assert!(sel.iter().all(|&i| i < len), "sel in range {sel:?} len {len}\n{}", history.join("\n"));
                if let Some(a) = state.selection_anchor {
                    assert!(a < len, "anchor {a} len {len}\n{}", history.join("\n"));
                }
                if let Some(c) = state.current_index() {
                    assert!(c < len, "current {c} len {len}\n{}", history.join("\n"));
                }
                // Dirty tracks saved content (no pending dialog here).
                let expect_dirty = state.saved_text.as_deref()
                    != Some(AppState::serialize_commands(state.collection().commands()).as_str());
                assert_eq!(state.dirty(), expect_dirty, "dirty\n{}", history.join("\n"));
                // Undo then redo must restore the exact lines.
                let before = state.collection().to_lines();
                if state.undo() {
                    assert!(state.redo(), "redo after undo\n{}", history.join("\n"));
                    assert_eq!(state.collection().to_lines(), before,
                        "undo+redo lines\n{}", history.join("\n"));
                }
                // Redo then undo must restore the exact lines.
                let before = state.collection().to_lines();
                if state.redo() {
                    assert!(state.undo(), "undo after redo\n{}", history.join("\n"));
                    assert_eq!(state.collection().to_lines(), before,
                        "redo+undo lines\n{}", history.join("\n"));
                }
            }
            // Undo-all / redo-all roundtrip from the redo tip.
            while state.redo() {}
            let tip = state.collection().to_lines();
            let mut n = 0;
            while state.undo() { n += 1; assert!(n < 500); }
            let mut m = 0;
            while state.redo() { m += 1; assert!(m < 500); }
            assert_eq!(state.collection().to_lines(), tip,
                "undo-all/redo-all trial {trial}\n{}", history.join("\n"));
        }
    }
}
